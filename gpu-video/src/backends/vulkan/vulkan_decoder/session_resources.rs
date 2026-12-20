use std::{collections::HashMap, sync::Arc};

use ash::vk;
use h264_reader::nal::{
    pps::PicParameterSet,
    sps::{Profile, SeqParameterSet},
};
use images::DecodingImages;
use parameters::{SessionParams, VideoSessionParametersManager};
use rustc_hash::FxHashMap;

use crate::backends::vulkan::{
    codec::h264::parameters::{
        H264DecodeProfileInfo, SeqParameterSetExt as _, h264_level_idc_to_max_dpb_mbs,
        vk_to_h264_level_idc,
    },
    vulkan_decoder::{DecoderTracker, DecoderTrackerWaitState, ImageModifiers, VulkanDecoderError},
    vulkan_device::{DecodingDevice, queues::SubmitSync},
    wrappers::{
        DecodeInputBufferPool, OpenCommandBuffer, QueryPool, ResultQueryPool, VideoSession,
    },
};

pub(super) mod images;
mod parameters;

pub(super) struct VideoSessionResources<'a> {
    pub(crate) video_session: Arc<VideoSession>,
    pub(crate) parameters: SessionParams<'a>,
    pub(crate) parameters_manager: VideoSessionParametersManager,
    pub(crate) decoding_images: DecodingImages<'a>,
    pub(crate) sps: FxHashMap<u8, SeqParameterSet>,
    pub(crate) pps: FxHashMap<(u8, u8), PicParameterSet>,
    pub(crate) decode_query_pool: Option<ResultQueryPool<vk::QueryResultStatusKHR>>,
    pub(crate) decode_buffer_pool: DecodeInputBufferPool<'a>,
    parameters_scheduled_for_reset: Option<SessionParams<'a>>,
    image_modifiers: ImageModifiers,
}

fn calculate_max_num_reorder_frames(sps: &SeqParameterSet) -> Result<u64, VulkanDecoderError> {
    let fallback_max_num_reorder_frames = if [44u8, 86, 100, 110, 122, 244]
        .contains(&sps.profile_idc.into())
        && sps.constraint_flags.flag3()
    {
        0
    } else if let Profile::Baseline = sps.profile() {
        0
    } else {
        h264_level_idc_to_max_dpb_mbs(sps.level_idc)?
            / ((sps.pic_width_in_mbs_minus1 as u64 + 1)
                * (sps.pic_height_in_map_units_minus1 as u64 + 1))
    };

    let max_num_reorder_frames = sps
        .vui_parameters
        .as_ref()
        .and_then(|v| v.bitstream_restrictions.as_ref())
        .map(|b| b.max_num_reorder_frames as u64)
        .unwrap_or(fallback_max_num_reorder_frames)
        .min(16);

    Ok(max_num_reorder_frames)
}

impl<'a> VideoSessionResources<'a> {
    pub(crate) fn new_from_sps(
        decoding_device: &DecodingDevice,
        decode_buffer: OpenCommandBuffer,
        sps: SeqParameterSet,
        usage_info: vk::VideoDecodeUsageInfoKHR<'a>,
        tracker: &mut DecoderTracker,
        image_modifiers: ImageModifiers,
        decode_query_pool_size: u32,
    ) -> Result<Self, VulkanDecoderError> {
        let profile_info = Arc::new(H264DecodeProfileInfo::from_sps_decode(&sps, usage_info)?);

        let level_idc = sps.level_idc;
        let max_level_idc = vk_to_h264_level_idc(
            decoding_device
                .profile_capabilities
                .codec_decode_capabilities
                .max_level_idc,
        )?;

        if level_idc > max_level_idc {
            return Err(VulkanDecoderError::InvalidInputData(format!(
                "stream has level_idc = {level_idc}, while the GPU can decode at most {max_level_idc}"
            )));
        }

        let max_coded_extent = sps.coded_size();
        // +1 for current frame
        let max_dpb_slots = sps.max_num_ref_frames + 1;
        let max_active_references = sps.max_num_ref_frames;
        let max_num_reorder_frames = calculate_max_num_reorder_frames(&sps)?;

        let video_session = Arc::new(VideoSession::new(
            &decoding_device.vulkan_device,
            &decoding_device.h264_decode_queues,
            &profile_info.profile_info.profile_info,
            max_coded_extent,
            max_dpb_slots,
            max_active_references,
            vk::VideoSessionCreateFlagsKHR::empty(),
            &decoding_device
                .profile_capabilities
                .video_capabilities
                .std_header_version,
        )?);

        let mut parameters_manager =
            VideoSessionParametersManager::new(decoding_device, video_session.session)?;

        parameters_manager.put_sps(&sps)?;

        let decoding_images = Self::new_decoding_images(
            decoding_device,
            &profile_info,
            max_coded_extent,
            max_dpb_slots,
            decode_buffer,
            tracker,
            image_modifiers,
        )?;

        let sps = HashMap::from_iter([(sps.id().id(), sps)]);
        let decode_query_pool = if decoding_device
            .h264_decode_queues
            .supports_result_status_queries()
        {
            Some(Self::new_query_pool(
                decoding_device,
                profile_info.profile_info.profile_info,
                decode_query_pool_size,
            )?)
        } else {
            None
        };

        let decode_buffer_pool = DecodeInputBufferPool::new(
            decoding_device.allocator.clone(),
            profile_info.profile_info.clone(),
        );

        let parameters = SessionParams {
            max_coded_extent,
            max_dpb_slots,
            max_active_references,
            max_num_reorder_frames,
            profile_info,
            level_idc,
        };

        Ok(VideoSessionResources {
            parameters,
            video_session,
            parameters_manager,
            decoding_images,
            sps,
            pps: FxHashMap::default(),
            decode_query_pool,
            decode_buffer_pool,
            parameters_scheduled_for_reset: None,
            image_modifiers,
        })
    }

    pub(crate) fn process_sps(
        &mut self,
        sps: SeqParameterSet,
        usage_info: vk::VideoDecodeUsageInfoKHR<'a>,
    ) -> Result<(), VulkanDecoderError> {
        let new_session_params = SessionParams {
            max_coded_extent: sps.coded_size(),
            max_dpb_slots: sps.max_num_ref_frames + 1, // +1 for current frame
            max_active_references: sps.max_num_ref_frames,
            max_num_reorder_frames: calculate_max_num_reorder_frames(&sps)?,
            profile_info: Arc::new(H264DecodeProfileInfo::from_sps_decode(&sps, usage_info)?),
            level_idc: sps.level_idc,
        };
        let current_session_params = self
            .parameters_scheduled_for_reset
            .take()
            .unwrap_or_else(|| self.parameters.clone());

        self.parameters_scheduled_for_reset = Some(SessionParams::combine(
            current_session_params,
            new_session_params,
        ));

        self.parameters_manager.put_sps(&sps)?;
        self.sps.insert(sps.id().id(), sps);

        Ok(())
    }

    pub(crate) fn process_pps(&mut self, pps: PicParameterSet) -> Result<(), VulkanDecoderError> {
        self.parameters_manager.put_pps(&pps)?;
        self.pps.insert(
            (pps.seq_parameter_set_id.id(), pps.pic_parameter_set_id.id()),
            pps,
        );
        Ok(())
    }

    pub(crate) fn ensure_session(
        &mut self,
        decoding_device: &DecodingDevice,
        decode_buffer: OpenCommandBuffer,
        tracker: &mut DecoderTracker,
        picture_coded_extent: vk::Extent2D,
    ) -> Result<(), VulkanDecoderError> {
        if let Some(new_params) = self.parameters_scheduled_for_reset.take() {
            if self.parameters.is_valid(&new_params) {
                // no need to change the session
                self.parameters.max_num_reorder_frames = new_params.max_num_reorder_frames;
            } else {
                self.recreate_session(new_params, decoding_device, decode_buffer, tracker)?;
            }
        };

        // The active SPS can have coded_extent smaller than max_coded_extent
        self.decoding_images
            .update_coded_extent(picture_coded_extent)?;

        Ok(())
    }

    fn recreate_session(
        &mut self,
        params: SessionParams<'a>,
        decoding_device: &DecodingDevice,
        decode_buffer: OpenCommandBuffer,
        tracker: &mut DecoderTracker,
    ) -> Result<(), VulkanDecoderError> {
        let max_level_idc = vk_to_h264_level_idc(
            decoding_device
                .profile_capabilities
                .codec_decode_capabilities
                .max_level_idc,
        )?;

        if params.level_idc > max_level_idc {
            return Err(VulkanDecoderError::InvalidInputData(format!(
                "stream has level_idc = {}, while the GPU can decode at most {}",
                params.level_idc, max_level_idc
            )));
        }

        if self.parameters.profile_info != params.profile_info {
            self.decode_query_pool = match self.decode_query_pool.as_ref() {
                Some(pool) => Some(Self::new_query_pool(
                    decoding_device,
                    params.profile_info.profile_info.profile_info,
                    pool.query_count(),
                )?),
                None => None,
            };
            self.decode_buffer_pool = DecodeInputBufferPool::new(
                decoding_device.allocator.clone(),
                params.profile_info.profile_info.clone(),
            );
        }

        self.video_session = Arc::new(VideoSession::new(
            &decoding_device.vulkan_device,
            &decoding_device.h264_decode_queues,
            &params.profile_info.profile_info.profile_info,
            params.max_coded_extent,
            params.max_dpb_slots,
            params.max_active_references,
            vk::VideoSessionCreateFlagsKHR::empty(),
            &decoding_device
                .profile_capabilities
                .video_capabilities
                .std_header_version,
        )?);

        self.parameters_manager
            .change_session(self.video_session.session)?;

        self.decoding_images = Self::new_decoding_images(
            decoding_device,
            &params.profile_info,
            self.video_session.max_coded_extent,
            self.video_session.max_dpb_slots,
            decode_buffer,
            tracker,
            self.image_modifiers,
        )?;

        self.parameters = params;

        Ok(())
    }

    /// Creates a new buffer of reference images used for decoding.
    ///
    /// If you're replacing existing decoding images, make sure the old references won't be used,
    /// e.g. do it right before decoding IDR. Otherwise it may result in error because the decoder
    /// could try to use references which no longer exist if there's a non IDR frame after SPS.
    fn new_decoding_images(
        decoding_device: &DecodingDevice,
        profile: &H264DecodeProfileInfo,
        max_coded_extent: vk::Extent2D,
        max_dpb_slots: u32,
        mut decode_buffer: OpenCommandBuffer,
        tracker: &mut DecoderTracker,
        image_modifiers: ImageModifiers,
    ) -> Result<DecodingImages<'a>, VulkanDecoderError> {
        let mut dpb_format = decoding_device.profile_capabilities.dpb_format_properties;
        // image modifiers are only applied to the output picture, which is the dst_image if it
        // exists, dpb otherwise
        if decoding_device
            .profile_capabilities
            .dst_format_properties
            .is_none()
        {
            dpb_format.image_create_flags |= image_modifiers.create_flags;
            dpb_format.image_usage_flags |= image_modifiers.usage_flags;
        }
        let dst_format = decoding_device
            .profile_capabilities
            .dst_format_properties
            .map(|p| {
                p.image_create_flags(p.image_create_flags | image_modifiers.create_flags)
                    .image_usage_flags(p.image_usage_flags | image_modifiers.usage_flags)
            });

        let decoding_images = DecodingImages::new(
            decoding_device,
            decoding_device.h264_decode_queues.family_index,
            &mut decode_buffer,
            tracker.image_layout_tracker.clone(),
            &profile.profile_info,
            &dpb_format,
            &dst_format,
            max_coded_extent,
            max_dpb_slots,
            image_modifiers.additional_queue_index as u32,
        )?;

        decoding_device.h264_decode_queues.submit(
            decode_buffer.end()?,
            &mut tracker.semaphore_tracker,
            SubmitSync::WaitOnPrevious {
                wait_stages: vk::PipelineStageFlags2::ALL_COMMANDS,
                additional_wait: None,
            },
            vk::PipelineStageFlags2::ALL_COMMANDS,
            DecoderTrackerWaitState::NewDecodingImagesLayoutTransition,
        )?;

        Ok(decoding_images)
    }

    fn new_query_pool(
        device: &DecodingDevice,
        profile: vk::VideoProfileInfoKHR,
        query_count: u32,
    ) -> Result<ResultQueryPool<vk::QueryResultStatusKHR>, VulkanDecoderError> {
        let pool = QueryPool::new(
            device.device.clone(),
            vk::QueryType::RESULT_STATUS_ONLY_KHR,
            query_count,
            Some(profile),
            None::<vk::VideoProfileInfoKHR>, // ugh.....
        )?;

        Ok(ResultQueryPool::new(pool, query_count))
    }

    pub(crate) fn free_reference_picture(&mut self, i: usize) {
        self.decoding_images.free_reference_picture(i);
    }
}
