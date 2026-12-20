//! Vulkan Video H.265 (HEVC) hardware decoder (`VK_KHR_video_decode_h265`).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use ash::vk;
use rustc_hash::FxHashMap;
use tracing::error;

#[cfg(feature = "wgpu")]
use crate::VideoTexture;
use crate::{
    DecoderEvent, OutputFrame, RawFrameData,
    backends::vulkan::{
        VulkanDevice,
        codec::h265::{
            H265Codec, H265VkParameters,
            parameters::{
                H265DecodeProfileInfo, VkH265PictureParameterSet, VkH265SequenceParameterSet,
                VkH265VideoParameterSet, vk_to_h265_level_idc,
            },
        },
        vulkan_decoder::{
            DecodeSubmissionImageInfo, DecoderCommandBufferPools, DecoderTracker,
            DecoderTrackerWaitState, DownloadFrameSubmission, ImageModifiers,
            InFlightDecodeResources, VulkanDecoderError, copy_image_to_buffer_with,
            session_resources::images::DecodingImages,
        },
        vulkan_device::{DecodingDeviceH265, queues::SubmitSync},
        waiter_thread::{SubmissionTracker, WaiterThreadHandle},
        wrappers::{
            Buffer, CommandBufferPool, CommandBufferPoolStorage, DecodeInputBufferPool,
            OpenCommandBuffer, QueryPool, ResultQuery, ResultQueryPool, SemaphoreWaitValue,
            Tracker, VideoDecodeQueueExt, VideoQueueExt, VideoSession, VideoSessionParameters,
        },
    },
    decoders::{EventProcessorH265, VideoDecoderBackendH265, VideoDecoderError},
    device::{ColorRange, ColorSpace, DecoderParametersH265},
    frame_sorter::{DecodeResult, DecodeResultMetadata, FrameSorter},
    parser::{
        h265::{
            AccessUnitH265, OutputBytestreamFormatH265, ParserH265, ParserOptionsH265,
            nal::{Pps, Sps, Vps},
            reference_manager::{DecodeInformationH265, DecoderInstructionH265},
        },
        reference_manager::ReferenceId,
    },
};

#[cfg(feature = "wgpu")]
use crate::backends::vulkan::vulkan_decoder::copy_image_to_wgpu_texture_with;
#[cfg(feature = "wgpu")]
use crate::backends::vulkan::wrappers::WgpuQueueWaitSemaphore;
#[cfg(feature = "wgpu")]
use crate::decoders::WgpuVideoDecoderBackendH265;

const STD_VIDEO_H265_NO_REFERENCE_PICTURE: u8 = 0xff;

/// Each parameter set is kept next to its parsed form, so that the in-band
/// repetitions many encoders send before every IRAP (or every access unit) can
/// be recognised and do not rebuild `VkVideoSessionParametersKHR`.
struct VideoSessionParametersManagerH265 {
    parameters: Arc<VideoSessionParameters>,
    vps: HashMap<u8, (Vps, VkH265VideoParameterSet)>,
    sps: HashMap<u8, (Sps, VkH265SequenceParameterSet)>,
    pps: HashMap<(u8, u8), ((Pps, u8), VkH265PictureParameterSet)>,
    device: Arc<crate::backends::vulkan::wrappers::Device>,
    session: vk::VideoSessionKHR,
    update_sequence_count: u32,
}

impl VideoSessionParametersManagerH265 {
    fn new(
        vulkan_ctx: &VulkanDevice,
        session: vk::VideoSessionKHR,
    ) -> Result<Self, VulkanDecoderError> {
        Ok(Self {
            parameters: Arc::new(VideoSessionParameters::new::<H265Codec>(
                vulkan_ctx.device.clone(),
                session,
                H265VkParameters {
                    vps: Vec::new(),
                    sps: Vec::new(),
                    pps: Vec::new(),
                },
                None,
                None,
            )?),
            vps: HashMap::new(),
            sps: HashMap::new(),
            pps: HashMap::new(),
            device: vulkan_ctx.device.clone(),
            session,
            update_sequence_count: 0,
        })
    }

    fn parameters(&self) -> vk::VideoSessionParametersKHR {
        self.parameters.parameters
    }

    fn change_session(&mut self, session: vk::VideoSessionKHR) -> Result<(), VulkanDecoderError> {
        if self.session == session {
            return Ok(());
        }
        self.session = session;
        self.update_sequence_count = 0;

        let vps = self.vps.values().map(|(_, v)| v.vps).collect();
        let sps = self.sps.values().map(|(_, s)| s.sps).collect();
        let pps = self.pps.values().map(|(_, p)| p.pps).collect();

        self.parameters = Arc::new(VideoSessionParameters::new::<H265Codec>(
            self.device.clone(),
            session,
            H265VkParameters { vps, sps, pps },
            None,
            None,
        )?);
        Ok(())
    }

    fn put_vps(&mut self, vps: &Vps) -> Result<(), VulkanDecoderError> {
        let key = vps.vps_video_parameter_set_id;
        if self.vps.get(&key).is_some_and(|(known, _)| known == vps) {
            return Ok(());
        }
        let vk = VkH265VideoParameterSet::from_parsed(vps);
        let raw = vk.vps;
        if self.vps.insert(key, (vps.clone(), vk)).is_some() {
            self.recreate_parameters(vec![raw], Vec::new(), Vec::new())
        } else {
            self.add_parameters(&[raw], &[], &[])
        }
    }

    fn put_sps(&mut self, sps: &Sps) -> Result<(), VulkanDecoderError> {
        let key = sps.sps_seq_parameter_set_id;
        if self.sps.get(&key).is_some_and(|(known, _)| known == sps) {
            return Ok(());
        }
        let vk = VkH265SequenceParameterSet::from_parsed(sps);
        let raw = vk.sps;
        if self.sps.insert(key, (sps.clone(), vk)).is_some() {
            self.recreate_parameters(Vec::new(), vec![raw], Vec::new())
        } else {
            self.add_parameters(&[], &[raw], &[])
        }
    }

    fn put_pps(&mut self, pps: &Pps, vps_id: u8) -> Result<(), VulkanDecoderError> {
        let key = (pps.pps_seq_parameter_set_id, pps.pps_pic_parameter_set_id);
        if self
            .pps
            .get(&key)
            .is_some_and(|((known, known_vps), _)| known == pps && *known_vps == vps_id)
        {
            return Ok(());
        }
        let vk = VkH265PictureParameterSet::from_parsed(pps, vps_id);
        let raw = vk.pps;
        if self.pps.insert(key, ((pps.clone(), vps_id), vk)).is_some() {
            self.recreate_parameters(Vec::new(), Vec::new(), vec![raw])
        } else {
            self.add_parameters(&[], &[], &[raw])
        }
    }

    fn add_parameters(
        &mut self,
        vps: &[vk::native::StdVideoH265VideoParameterSet],
        sps: &[vk::native::StdVideoH265SequenceParameterSet],
        pps: &[vk::native::StdVideoH265PictureParameterSet],
    ) -> Result<(), VulkanDecoderError> {
        self.update_sequence_count += 1;
        self.parameters
            .add_h265(vps, sps, pps, self.update_sequence_count)?;
        Ok(())
    }

    fn recreate_parameters(
        &mut self,
        vps: Vec<vk::native::StdVideoH265VideoParameterSet>,
        sps: Vec<vk::native::StdVideoH265SequenceParameterSet>,
        pps: Vec<vk::native::StdVideoH265PictureParameterSet>,
    ) -> Result<(), VulkanDecoderError> {
        self.update_sequence_count = 0;
        self.parameters = Arc::new(VideoSessionParameters::new::<H265Codec>(
            self.device.clone(),
            self.session,
            H265VkParameters { vps, sps, pps },
            Some(&self.parameters),
            None,
        )?);
        Ok(())
    }
}

#[derive(Clone)]
struct SessionParamsH265<'a> {
    max_coded_extent: vk::Extent2D,
    max_dpb_slots: u32,
    max_active_references: u32,
    profile_info: Arc<H265DecodeProfileInfo<'a>>,
    level_idc: u8,
}

impl SessionParamsH265<'_> {
    fn combine(current: Self, next: Self) -> Self {
        Self {
            max_coded_extent: vk::Extent2D {
                width: current
                    .max_coded_extent
                    .width
                    .max(next.max_coded_extent.width),
                height: current
                    .max_coded_extent
                    .height
                    .max(next.max_coded_extent.height),
            },
            max_dpb_slots: current.max_dpb_slots.max(next.max_dpb_slots),
            max_active_references: current
                .max_active_references
                .max(next.max_active_references),
            profile_info: next.profile_info,
            level_idc: current.level_idc.max(next.level_idc),
        }
    }

    fn is_valid(&self, next: &Self) -> bool {
        self.max_coded_extent.width >= next.max_coded_extent.width
            && self.max_coded_extent.height >= next.max_coded_extent.height
            && self.max_dpb_slots >= next.max_dpb_slots
            && self.max_active_references >= next.max_active_references
            && self.profile_info == next.profile_info
    }
}

struct VideoSessionResourcesH265<'a> {
    video_session: Arc<VideoSession>,
    parameters: SessionParamsH265<'a>,
    parameters_manager: VideoSessionParametersManagerH265,
    decoding_images: DecodingImages<'a>,
    sps: FxHashMap<u8, Sps>,
    decode_query_pool: Option<ResultQueryPool<vk::QueryResultStatusKHR>>,
    decode_buffer_pool: DecodeInputBufferPool<'a>,
    parameters_scheduled_for_reset: Option<SessionParamsH265<'a>>,
    image_modifiers: ImageModifiers,
}

fn sps_coded_extent(sps: &Sps) -> vk::Extent2D {
    vk::Extent2D {
        width: sps.pic_width_in_luma_samples,
        height: sps.pic_height_in_luma_samples,
    }
}

fn sps_dpb_limits(sps: &Sps, device: &DecodingDeviceH265) -> (u32, u32) {
    let caps = &device.profile_capabilities.video_capabilities;
    let max_active = sps
        .max_dec_pic_buffering()
        .clamp(1, caps.max_active_reference_pictures.max(1));
    let max_dpb = (max_active + 1).min(caps.max_dpb_slots.max(2));
    (max_dpb, max_active)
}

impl<'a> VideoSessionResourcesH265<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new_from_sps(
        decoding_device: &DecodingDeviceH265,
        decode_buffer: OpenCommandBuffer,
        pending_vps: &FxHashMap<u8, Vps>,
        sps: Sps,
        usage_info: vk::VideoDecodeUsageInfoKHR<'a>,
        tracker: &mut DecoderTracker,
        image_modifiers: ImageModifiers,
        decode_query_pool_size: u32,
    ) -> Result<Self, VulkanDecoderError> {
        let profile_info = Arc::new(H265DecodeProfileInfo::from_sps_decode(&sps, usage_info)?);

        let level_idc = sps.profile_tier_level.general_level_idc;
        let max_level_idc = vk_to_h265_level_idc(
            decoding_device
                .profile_capabilities
                .codec_decode_capabilities
                .max_level_idc,
        )?;
        if level_idc > max_level_idc {
            return Err(VulkanDecoderError::InvalidInputData(format!(
                "H.265 stream has level_idc = {level_idc}, while the GPU can decode at most {max_level_idc}"
            )));
        }

        let max_coded_extent = sps_coded_extent(&sps);
        let (max_dpb_slots, max_active_references) = sps_dpb_limits(&sps, decoding_device);

        let video_session = Arc::new(VideoSession::new(
            &decoding_device.vulkan_device,
            &decoding_device.decode_queues,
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
            VideoSessionParametersManagerH265::new(decoding_device, video_session.session)?;

        for vps in pending_vps.values() {
            parameters_manager.put_vps(vps)?;
        }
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

        let mut sps_map = FxHashMap::default();
        sps_map.insert(sps.sps_seq_parameter_set_id, sps);

        let decode_query_pool = if decoding_device
            .decode_queues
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

        let parameters = SessionParamsH265 {
            max_coded_extent,
            max_dpb_slots,
            max_active_references,
            profile_info,
            level_idc,
        };

        Ok(Self {
            video_session,
            parameters,
            parameters_manager,
            decoding_images,
            sps: sps_map,
            decode_query_pool,
            decode_buffer_pool,
            parameters_scheduled_for_reset: None,
            image_modifiers,
        })
    }

    fn process_vps(&mut self, vps: &Vps) -> Result<(), VulkanDecoderError> {
        self.parameters_manager.put_vps(vps)
    }

    fn process_sps(
        &mut self,
        decoding_device: &DecodingDeviceH265,
        sps: Sps,
        usage_info: vk::VideoDecodeUsageInfoKHR<'a>,
    ) -> Result<(), VulkanDecoderError> {
        if self.sps.get(&sps.sps_seq_parameter_set_id) == Some(&sps) {
            return Ok(());
        }
        let (max_dpb_slots, max_active_references) = sps_dpb_limits(&sps, decoding_device);
        let new_params = SessionParamsH265 {
            max_coded_extent: sps_coded_extent(&sps),
            max_dpb_slots,
            max_active_references,
            profile_info: Arc::new(H265DecodeProfileInfo::from_sps_decode(&sps, usage_info)?),
            level_idc: sps.profile_tier_level.general_level_idc,
        };
        let current = self
            .parameters_scheduled_for_reset
            .take()
            .unwrap_or_else(|| self.parameters.clone());
        self.parameters_scheduled_for_reset = Some(SessionParamsH265::combine(current, new_params));

        self.parameters_manager.put_sps(&sps)?;
        self.sps.insert(sps.sps_seq_parameter_set_id, sps);
        Ok(())
    }

    fn process_pps(&mut self, pps: &Pps) -> Result<(), VulkanDecoderError> {
        let vps_id = self
            .sps
            .get(&pps.pps_seq_parameter_set_id)
            .map(|s| s.sps_video_parameter_set_id)
            .unwrap_or(0);
        self.parameters_manager.put_pps(pps, vps_id)
    }

    fn ensure_session(
        &mut self,
        decoding_device: &DecodingDeviceH265,
        decode_buffer: OpenCommandBuffer,
        tracker: &mut DecoderTracker,
        picture_coded_extent: vk::Extent2D,
    ) -> Result<(), VulkanDecoderError> {
        if let Some(new_params) = self.parameters_scheduled_for_reset.take()
            && !self.parameters.is_valid(&new_params)
        {
            self.recreate_session(new_params, decoding_device, decode_buffer, tracker)?;
        }
        self.decoding_images
            .update_coded_extent(picture_coded_extent)?;
        Ok(())
    }

    fn recreate_session(
        &mut self,
        params: SessionParamsH265<'a>,
        decoding_device: &DecodingDeviceH265,
        decode_buffer: OpenCommandBuffer,
        tracker: &mut DecoderTracker,
    ) -> Result<(), VulkanDecoderError> {
        let max_level_idc = vk_to_h265_level_idc(
            decoding_device
                .profile_capabilities
                .codec_decode_capabilities
                .max_level_idc,
        )?;
        if params.level_idc > max_level_idc {
            return Err(VulkanDecoderError::InvalidInputData(format!(
                "H.265 stream has level_idc = {}, while the GPU can decode at most {max_level_idc}",
                params.level_idc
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
            &decoding_device.decode_queues,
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

    fn new_decoding_images(
        decoding_device: &DecodingDeviceH265,
        profile: &H265DecodeProfileInfo,
        max_coded_extent: vk::Extent2D,
        max_dpb_slots: u32,
        mut decode_buffer: OpenCommandBuffer,
        tracker: &mut DecoderTracker,
        image_modifiers: ImageModifiers,
    ) -> Result<DecodingImages<'a>, VulkanDecoderError> {
        let mut dpb_format = decoding_device.profile_capabilities.dpb_format_properties;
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
            decoding_device.decode_queues.family_index,
            &mut decode_buffer,
            tracker.image_layout_tracker.clone(),
            &profile.profile_info,
            &dpb_format,
            &dst_format,
            max_coded_extent,
            max_dpb_slots,
            image_modifiers.additional_queue_index as u32,
        )?;

        decoding_device.decode_queues.submit(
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
        device: &DecodingDeviceH265,
        profile: vk::VideoProfileInfoKHR,
        query_count: u32,
    ) -> Result<ResultQueryPool<vk::QueryResultStatusKHR>, VulkanDecoderError> {
        let pool = QueryPool::new(
            device.device.clone(),
            vk::QueryType::RESULT_STATUS_ONLY_KHR,
            query_count,
            Some(profile),
            None::<vk::VideoProfileInfoKHR>,
        )?;
        Ok(ResultQueryPool::new(pool, query_count))
    }

    fn free_reference_picture(&mut self, i: usize) {
        self.decoding_images.free_reference_picture(i);
    }
}

pub(crate) struct VulkanDecoderH265Core<'a> {
    video_session_resources: Option<VideoSessionResourcesH265<'a>>,
    pending_vps: FxHashMap<u8, Vps>,
    pub(crate) tracker: DecoderTracker,
    reference_id_to_dpb_slot_index: FxHashMap<ReferenceId, usize>,
    decoding_device: Arc<DecodingDeviceH265>,
    usage_info: vk::VideoDecodeUsageInfoKHR<'a>,
    image_modifiers: ImageModifiers,
    decode_query_pool_size: u32,
    #[cfg(feature = "wgpu")]
    wgpu_wait_semaphore: Option<Arc<WgpuQueueWaitSemaphore>>,
}

impl Drop for VulkanDecoderH265Core<'_> {
    fn drop(&mut self) {
        if let Err(err) = self.tracker.semaphore_tracker.wait(u64::MAX) {
            error!("Failed to wait for H.265 decoder submission: {err}");
        }
    }
}

pub(crate) struct DecodeSubmissionH265<'borrow, 'decoder> {
    pub(crate) decode_result: DecodeResult<DecodeSubmissionImageInfo>,
    pub(crate) pic_output_flag: bool,
    pub(crate) decoder: &'borrow mut VulkanDecoderH265Core<'decoder>,
    pub(crate) result_query: Option<ResultQuery<vk::QueryResultStatusKHR>>,
    pub(crate) in_flight_resources: InFlightDecodeResources,
}

impl DecodeSubmissionH265<'_, '_> {
    fn download_to_buffer(
        self,
    ) -> Result<(DownloadFrameSubmission<Buffer>, SemaphoreWaitValue), VulkanDecoderError> {
        let extent = vk::Extent3D {
            width: self.decode_result.metadata.cropped_width,
            height: self.decode_result.metadata.cropped_height,
            depth: 1,
        };
        let (buffer, wait_value) = copy_image_to_buffer_with(
            &self.decoder.decoding_device.vulkan_device,
            &mut self.decoder.tracker,
            &self.decode_result.frame.image,
            extent,
            self.decode_result.frame.layer,
        )?;
        Ok((
            DownloadFrameSubmission {
                frame: buffer,
                decode_metadata: self.decode_result.metadata,
                result_query: self.result_query,
                _in_flight_resources: self.in_flight_resources,
            },
            wait_value,
        ))
    }

    #[cfg(feature = "wgpu")]
    fn download_to_wgpu_texture(
        self,
        wgpu_device: &wgpu::Device,
        wgpu_queue: &wgpu::Queue,
    ) -> Result<(DownloadFrameSubmission<VideoTexture>, SemaphoreWaitValue), VulkanDecoderError>
    {
        let (texture, wait_value) = copy_image_to_wgpu_texture_with(
            &self.decoder.decoding_device.vulkan_device,
            &mut self.decoder.tracker,
            &mut self.decoder.wgpu_wait_semaphore,
            wgpu_device,
            wgpu_queue,
            &self.decode_result,
        )?;
        Ok((
            DownloadFrameSubmission {
                frame: VideoTexture::from_nv12_texture(texture),
                decode_metadata: self.decode_result.metadata,
                result_query: self.result_query,
                _in_flight_resources: self.in_flight_resources,
            },
            wait_value,
        ))
    }
}

impl<'a> VulkanDecoderH265Core<'a> {
    fn new(
        decoding_device: Arc<DecodingDeviceH265>,
        usage_flags: crate::parameters::DecoderUsage,
        image_modifiers: ImageModifiers,
        decode_query_pool_size: u32,
    ) -> Result<Self, VulkanDecoderError> {
        let command_buffer_pools = DecoderCommandBufferPools {
            transfer: CommandBufferPool::new(
                decoding_device.vulkan_device.clone(),
                decoding_device.vulkan_device.queues.transfer.family_index,
            )?,
            decode: CommandBufferPool::new(
                decoding_device.vulkan_device.clone(),
                decoding_device.decode_queues.family_index,
            )?,
        };

        let tracker = Tracker::new(
            decoding_device.vulkan_device.device.clone(),
            command_buffer_pools,
            Some("h265_decoder"),
        )?;

        let usage_info =
            vk::VideoDecodeUsageInfoKHR::default().video_usage_hints(usage_flags.into());

        Ok(Self {
            video_session_resources: None,
            pending_vps: FxHashMap::default(),
            tracker,
            reference_id_to_dpb_slot_index: FxHashMap::default(),
            decoding_device,
            usage_info,
            image_modifiers,
            decode_query_pool_size,
            #[cfg(feature = "wgpu")]
            wgpu_wait_semaphore: None,
        })
    }

    fn decode<'b>(
        &'b mut self,
        instruction: DecoderInstructionH265,
    ) -> Result<Option<DecodeSubmissionH265<'b, 'a>>, VulkanDecoderError> {
        match instruction {
            DecoderInstructionH265::Vps { vps, .. } => {
                self.pending_vps
                    .insert(vps.vps_video_parameter_set_id, vps.clone());
                if let Some(session) = self.video_session_resources.as_mut() {
                    session.process_vps(&vps)?;
                }
            }
            DecoderInstructionH265::Sps { sps, .. } => {
                match self.video_session_resources.as_mut() {
                    Some(session) => {
                        session.process_sps(&self.decoding_device, sps, self.usage_info)?;
                    }
                    None => {
                        self.video_session_resources =
                            Some(VideoSessionResourcesH265::new_from_sps(
                                &self.decoding_device,
                                self.tracker.command_buffer_pools.decode.begin_buffer()?,
                                &self.pending_vps,
                                sps,
                                self.usage_info,
                                &mut self.tracker,
                                self.image_modifiers,
                                self.decode_query_pool_size,
                            )?);
                    }
                }
            }
            DecoderInstructionH265::Pps { pps, .. } => {
                self.video_session_resources
                    .as_mut()
                    .ok_or(VulkanDecoderError::NoSession)?
                    .process_pps(&pps)?;
            }
            DecoderInstructionH265::Drop { reference_ids } => {
                for reference_id in reference_ids {
                    if let Some(dpb_idx) = self.reference_id_to_dpb_slot_index.remove(&reference_id)
                        && let Some(session) = self.video_session_resources.as_mut()
                    {
                        session.free_reference_picture(dpb_idx);
                    }
                }
            }
            DecoderInstructionH265::Idr {
                decode_info,
                reference_id,
            } => {
                return self.do_decode(&decode_info, reference_id, true).map(Some);
            }
            DecoderInstructionH265::Decode {
                decode_info,
                reference_id,
            } => {
                return self.do_decode(&decode_info, reference_id, false).map(Some);
            }
        }
        Ok(None)
    }

    fn do_decode<'b>(
        &'b mut self,
        decode_info: &DecodeInformationH265,
        reference_id: ReferenceId,
        reset_dpb: bool,
    ) -> Result<DecodeSubmissionH265<'b, 'a>, VulkanDecoderError> {
        let video_session_resources = self
            .video_session_resources
            .as_mut()
            .ok_or(VulkanDecoderError::NoSession)?;

        let sps = video_session_resources
            .sps
            .get(&decode_info.sps_id)
            .ok_or_else(|| {
                VulkanDecoderError::InvalidInputData(format!(
                    "Unknown H.265 SPS id {}",
                    decode_info.sps_id
                ))
            })?;

        let (cropped_width, cropped_height) = sps.pixel_dimensions();
        let coded_extent = sps_coded_extent(sps);
        let color_space = ColorSpace::from(sps);
        let color_range = ColorRange::from(sps);

        if reset_dpb
            || (decode_info.is_irap
                && video_session_resources
                    .parameters_scheduled_for_reset
                    .is_some())
        {
            video_session_resources.ensure_session(
                &self.decoding_device,
                self.tracker.command_buffer_pools.decode.begin_buffer()?,
                &mut self.tracker,
                coded_extent,
            )?;
        }

        // Vulkan Video H.265 expects each slice segment at `slice_segment_offsets[i]`
        // to begin with the 3-byte Annex B start code prefix `0x000001`. The parser
        // emits 4-byte start codes, so the offset skips the leading zero byte, which
        // then reads as a `trailing_zero_8bits` of the previous slice. This lets the
        // access unit be uploaded as-is instead of being copied once more.
        let bitstream = &decode_info.rbsp_bytes;
        let slice_segment_offsets: Vec<u32> = decode_info
            .slice_offsets
            .iter()
            .map(|&start| {
                let skip = usize::from(bitstream[start..].starts_with(&[0, 0, 0, 1]));
                (start + skip) as u32
            })
            .collect();
        if bitstream.is_empty() || slice_segment_offsets.is_empty() {
            return Err(VulkanDecoderError::InvalidInputData(
                "H.265 access unit contains no slice data".into(),
            ));
        }

        let size = (bitstream.len() as u64).next_multiple_of(
            self.decoding_device
                .profile_capabilities
                .video_capabilities
                .min_bitstream_buffer_size_alignment,
        );

        let mut buffer = video_session_resources.decode_buffer_pool.buffer()?;
        buffer.upload_data(
            bitstream,
            size,
            &video_session_resources.parameters.profile_info.profile_info,
        )?;

        if reset_dpb {
            video_session_resources
                .decoding_images
                .reset_all_allocations();
            self.reference_id_to_dpb_slot_index.clear();
        }

        let mut cmd_buffer = self.tracker.command_buffer_pools.decode.begin_buffer()?;

        video_session_resources
            .decoding_images
            .dpb
            .image
            .image_with_view
            .transition_layout(
                &mut cmd_buffer,
                vk::PipelineStageFlags2::VIDEO_DECODE_KHR
                    ..vk::PipelineStageFlags2::VIDEO_DECODE_KHR,
                vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR
                    ..vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR
                        | vk::AccessFlags2::VIDEO_DECODE_READ_KHR,
                vk::ImageLayout::VIDEO_DECODE_DPB_KHR,
                vk::ImageSubresourceRange {
                    base_array_layer: 0,
                    layer_count: vk::REMAINING_ARRAY_LAYERS,
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                },
            )?;

        if let Some(dst) = &video_session_resources.decoding_images.dst_image {
            dst.image_with_view.transition_layout(
                &mut cmd_buffer,
                vk::PipelineStageFlags2::VIDEO_DECODE_KHR
                    ..vk::PipelineStageFlags2::VIDEO_DECODE_KHR,
                vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR
                    ..vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR
                        | vk::AccessFlags2::VIDEO_DECODE_READ_KHR,
                vk::ImageLayout::VIDEO_DECODE_DST_KHR,
                vk::ImageSubresourceRange {
                    base_array_layer: 0,
                    layer_count: vk::REMAINING_ARRAY_LAYERS,
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                },
            )?;
        }

        let memory_barrier = vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::VIDEO_DECODE_KHR)
            .src_access_mask(vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR)
            .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_DECODE_KHR)
            .dst_access_mask(
                vk::AccessFlags2::VIDEO_DECODE_READ_KHR | vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR,
            );

        unsafe {
            self.decoding_device
                .vulkan_device
                .device
                .cmd_pipeline_barrier2(
                    cmd_buffer.buffer(),
                    &vk::DependencyInfo::default().memory_barriers(&[memory_barrier]),
                );
        }

        let result_query = video_session_resources
            .decode_query_pool
            .as_mut()
            .map(|p| p.query());
        if let Some(query) = result_query.as_ref() {
            query.reset(cmd_buffer.buffer());
        }

        let reference_slots = video_session_resources
            .decoding_images
            .reference_slot_info();
        let begin_info = vk::VideoBeginCodingInfoKHR::default()
            .video_session(video_session_resources.video_session.session)
            .video_session_parameters(video_session_resources.parameters_manager.parameters())
            .reference_slots(&reference_slots);

        unsafe {
            self.decoding_device
                .vulkan_device
                .device
                .video_queue_ext
                .cmd_begin_video_coding_khr(cmd_buffer.buffer(), &begin_info);
        }

        if reset_dpb {
            let control_info = vk::VideoCodingControlInfoKHR::default()
                .flags(vk::VideoCodingControlFlagsKHR::RESET);
            unsafe {
                self.decoding_device
                    .vulkan_device
                    .device
                    .video_queue_ext
                    .cmd_control_video_coding_khr(cmd_buffer.buffer(), &control_info);
            }
        }

        let new_reference_slot_index = video_session_resources
            .decoding_images
            .allocate_reference_picture()?;

        let setup_std_ref_info = vk::native::StdVideoDecodeH265ReferenceInfo {
            flags: vk::native::StdVideoDecodeH265ReferenceInfoFlags {
                _bitfield_align_1: [],
                _bitfield_1: vk::native::StdVideoDecodeH265ReferenceInfoFlags::new_bitfield_1(
                    0,
                    (!decode_info.is_reference).into(),
                ),
                __bindgen_padding_0: [0; 3],
            },
            PicOrderCntVal: decode_info.pic_order_cnt,
        };
        let mut setup_dpb_slot_info =
            vk::VideoDecodeH265DpbSlotInfoKHR::default().std_reference_info(&setup_std_ref_info);

        let setup_resource_info = video_session_resources
            .decoding_images
            .video_resource_info(new_reference_slot_index)
            .ok_or(VulkanDecoderError::NonExistentReferenceRequested)?;

        let setup_reference_slot = vk::VideoReferenceSlotInfoKHR::default()
            .picture_resource(setup_resource_info)
            .slot_index(new_reference_slot_index as i32)
            .push_next(&mut setup_dpb_slot_info);

        // Prepare active DPB reference slots for all 5 HEVC RPS lists.
        let reference_slots = video_session_resources
            .decoding_images
            .reference_slot_info();

        let references_std_ref_info: Vec<vk::native::StdVideoDecodeH265ReferenceInfo> = decode_info
            .active_references
            .iter()
            .map(|r| vk::native::StdVideoDecodeH265ReferenceInfo {
                flags: vk::native::StdVideoDecodeH265ReferenceInfoFlags {
                    _bitfield_align_1: [],
                    _bitfield_1: vk::native::StdVideoDecodeH265ReferenceInfoFlags::new_bitfield_1(
                        r.is_long_term.into(),
                        r.unused_for_reference.into(),
                    ),
                    __bindgen_padding_0: [0; 3],
                },
                PicOrderCntVal: r.pic_order_cnt,
            })
            .collect();

        let mut references_dpb_slot_info: Vec<vk::VideoDecodeH265DpbSlotInfoKHR<'_>> =
            references_std_ref_info
                .iter()
                .map(|info| vk::VideoDecodeH265DpbSlotInfoKHR::default().std_reference_info(info))
                .collect();

        let mut pic_reference_slots: Vec<vk::VideoReferenceSlotInfoKHR<'_>> = Vec::new();
        for (ref_info, dpb_slot_info) in decode_info
            .active_references
            .iter()
            .zip(references_dpb_slot_info.iter_mut())
        {
            let dpb_idx = *self
                .reference_id_to_dpb_slot_index
                .get(&ref_info.reference_id)
                .ok_or(VulkanDecoderError::NonExistentReferenceRequested)?;
            let slot = *reference_slots
                .get(dpb_idx)
                .ok_or(VulkanDecoderError::NonExistentReferenceRequested)?;
            if slot.slot_index < 0 || slot.p_picture_resource.is_null() {
                return Err(VulkanDecoderError::NonExistentReferenceRequested);
            }
            let slot = slot.push_next(dpb_slot_info);
            if pic_reference_slots
                .iter()
                .all(|r| r.slot_index != slot.slot_index)
            {
                pic_reference_slots.push(slot);
            }
        }

        let fill_rps = |ids: &[ReferenceId]| -> Result<[u8; 8], VulkanDecoderError> {
            let mut out = [STD_VIDEO_H265_NO_REFERENCE_PICTURE; 8];
            for (slot, ref_id) in out.iter_mut().zip(ids.iter()) {
                let dpb_idx = *self
                    .reference_id_to_dpb_slot_index
                    .get(ref_id)
                    .ok_or(VulkanDecoderError::NonExistentReferenceRequested)?;
                *slot = dpb_idx as u8;
            }
            Ok(out)
        };

        let ref_pic_set_st_curr_before = fill_rps(&decode_info.ref_pic_set_st_curr_before)?;
        let ref_pic_set_st_curr_after = fill_rps(&decode_info.ref_pic_set_st_curr_after)?;
        let ref_pic_set_lt_curr = fill_rps(&decode_info.ref_pic_set_lt_curr)?;

        let std_picture_info = vk::native::StdVideoDecodeH265PictureInfo {
            flags: vk::native::StdVideoDecodeH265PictureInfoFlags {
                _bitfield_align_1: [],
                _bitfield_1: vk::native::StdVideoDecodeH265PictureInfoFlags::new_bitfield_1(
                    decode_info.is_irap.into(),
                    decode_info.is_idr.into(),
                    decode_info.is_reference.into(),
                    decode_info.short_term_ref_pic_set_sps_flag.into(),
                ),
                __bindgen_padding_0: [0; 3],
            },
            sps_video_parameter_set_id: decode_info.vps_id,
            pps_seq_parameter_set_id: decode_info.sps_id,
            pps_pic_parameter_set_id: decode_info.pps_id,
            NumDeltaPocsOfRefRpsIdx: decode_info.num_delta_pocs_of_ref_rps_idx,
            PicOrderCntVal: decode_info.pic_order_cnt,
            NumBitsForSTRefPicSetInSlice: decode_info.num_bits_for_st_ref_pic_set_in_slice,
            reserved: 0,
            RefPicSetStCurrBefore: ref_pic_set_st_curr_before,
            RefPicSetStCurrAfter: ref_pic_set_st_curr_after,
            RefPicSetLtCurr: ref_pic_set_lt_curr,
        };

        let mut decode_h265_picture_info = vk::VideoDecodeH265PictureInfoKHR::default()
            .std_picture_info(&std_picture_info)
            .slice_segment_offsets(&slice_segment_offsets);

        let dst_picture_resource_info = video_session_resources
            .decoding_images
            .target_picture_resource_info(new_reference_slot_index)
            .ok_or(VulkanDecoderError::NonExistentReferenceRequested)?;

        let (target_image, target_layer) = video_session_resources
            .decoding_images
            .target_info(new_reference_slot_index);

        let vk_decode_info = vk::VideoDecodeInfoKHR::default()
            .src_buffer(*buffer.buffer)
            .src_buffer_offset(0)
            .src_buffer_range(size)
            .dst_picture_resource(dst_picture_resource_info)
            .setup_reference_slot(&setup_reference_slot)
            .reference_slots(&pic_reference_slots)
            .push_next(&mut decode_h265_picture_info);

        if let Some(query) = result_query.as_ref() {
            query.begin_query(cmd_buffer.buffer());
        }

        unsafe {
            self.decoding_device
                .vulkan_device
                .device
                .video_decode_queue_ext
                .cmd_decode_video_khr(cmd_buffer.buffer(), &vk_decode_info);
        }

        if let Some(query) = result_query.as_ref() {
            query.end_query(cmd_buffer.buffer());
        }

        unsafe {
            self.decoding_device
                .vulkan_device
                .device
                .video_queue_ext
                .cmd_end_video_coding_khr(
                    cmd_buffer.buffer(),
                    &vk::VideoEndCodingInfoKHR::default(),
                );
        }

        self.decoding_device.decode_queues.submit(
            cmd_buffer.end()?,
            &mut self.tracker.semaphore_tracker,
            SubmitSync::WaitOnPrevious {
                wait_stages: vk::PipelineStageFlags2::ALL_COMMANDS,
                additional_wait: None,
            },
            vk::PipelineStageFlags2::ALL_COMMANDS,
            DecoderTrackerWaitState::Decode,
        )?;

        self.reference_id_to_dpb_slot_index
            .insert(reference_id, new_reference_slot_index);

        let in_flight_resources = InFlightDecodeResources::new(
            video_session_resources.video_session.clone(),
            video_session_resources
                .parameters_manager
                .parameters
                .clone(),
            video_session_resources
                .decoding_images
                .dpb_image_with_view(),
            video_session_resources
                .decoding_images
                .dst_image_with_view(),
            buffer,
        );

        Ok(DecodeSubmissionH265 {
            decode_result: DecodeResult {
                frame: DecodeSubmissionImageInfo {
                    image: target_image,
                    layer: target_layer as u32,
                },
                metadata: DecodeResultMetadata {
                    pic_order_cnt: decode_info.pic_order_cnt,
                    max_num_reorder_frames: decode_info.max_num_reorder_frames,
                    is_idr: reset_dpb,
                    pts: decode_info.pts,
                    color_space,
                    color_range,
                    cropped_width,
                    cropped_height,
                },
            },
            pic_output_flag: decode_info.pic_output_flag,
            result_query,
            in_flight_resources,
            decoder: self,
        })
    }
}

pub(crate) struct VulkanDecoderH265 {
    decoder: VulkanDecoderH265Core<'static>,
    event_processor: EventProcessorH265,
}

impl VulkanDecoderH265 {
    fn new(
        decoding_device: Arc<DecodingDeviceH265>,
        parameters: DecoderParametersH265,
        image_modifiers: ImageModifiers,
    ) -> Result<Self, VulkanDecoderError> {
        let decoder = VulkanDecoderH265Core::new(
            decoding_device,
            parameters.usage_flags,
            image_modifiers,
            parameters.max_in_flight_submissions.max(1),
        )?;

        Ok(Self {
            decoder,
            event_processor: EventProcessorH265::new(
                ParserH265::new(ParserOptionsH265 {
                    input_format: parameters.bytestream_format,
                    output_format: OutputBytestreamFormatH265::AnnexB,
                }),
                parameters.corrupted_state_handling,
            ),
        })
    }
}

struct BytesOutputH265 {
    frame_sorter: FrameSorter<RawFrameData>,
    on_frame_callback: Box<dyn FnMut(OutputFrame<RawFrameData>) + Send>,
}

impl BytesOutputH265 {
    fn send_frame(&mut self, frame: DecodeResult<RawFrameData>) {
        let frames = self.frame_sorter.put(frame);
        for frame in frames {
            (self.on_frame_callback)(frame);
        }
    }
}

pub(crate) struct VulkanBytesDecoderH265 {
    decoder: VulkanDecoderH265,
    submission_tracker: SubmissionTracker,
    output: Arc<Mutex<BytesOutputH265>>,
}

impl VulkanBytesDecoderH265 {
    pub(crate) fn new(
        decoding_device: Arc<DecodingDeviceH265>,
        parameters: DecoderParametersH265,
        on_frame_callback: Box<dyn FnMut(OutputFrame<RawFrameData>) + Send>,
        waiter_thread: Arc<WaiterThreadHandle>,
    ) -> Result<Self, VulkanDecoderError> {
        let transfer_queue_idx = decoding_device.queues.transfer.family_index;
        let decoder = VulkanDecoderH265::new(
            decoding_device,
            parameters,
            ImageModifiers {
                additional_queue_index: transfer_queue_idx,
                create_flags: Default::default(),
                usage_flags: Default::default(),
            },
        )?;
        let submission_tracker = SubmissionTracker::new(
            decoder.decoder.tracker.semaphore_tracker.semaphore.clone(),
            waiter_thread,
            parameters.max_in_flight_submissions as usize,
        );

        Ok(Self {
            decoder,
            submission_tracker,
            output: Arc::new(Mutex::new(BytesOutputH265 {
                frame_sorter: FrameSorter::default(),
                on_frame_callback,
            })),
        })
    }

    fn download_frame(
        frame: DownloadFrameSubmission<Buffer>,
    ) -> Result<DecodeResult<RawFrameData>, VulkanDecoderError> {
        frame.check_decode_results()?;
        unsafe { frame.output_to_bytes() }
    }
}

impl VideoDecoderBackendH265 for VulkanBytesDecoderH265 {
    fn process_event_bytes(
        &mut self,
        event: DecoderEvent<'_, AccessUnitH265>,
    ) -> Result<(), VideoDecoderError> {
        let flush = matches!(event, DecoderEvent::Flush);
        let instructions = self.decoder.event_processor.process_event(event)?;

        for instruction in instructions {
            self.submission_tracker
                .wait_if_full(Duration::MAX)
                .map_err(VulkanDecoderError::from)?;

            let Some(submission) = self.decoder.decoder.decode(instruction)? else {
                continue;
            };
            let emit_output = submission.pic_output_flag;
            let (frame, semaphore_wait_value) = submission.download_to_buffer()?;

            let command_buffer_pools = self.decoder.decoder.tracker.command_buffer_pools.clone();
            let decode_failed = self.decoder.event_processor.decode_failed_flag();
            let output = self.output.clone();

            self.submission_tracker
                .submit(Duration::MAX, semaphore_wait_value, move || {
                    command_buffer_pools.mark_submitted_as_free(semaphore_wait_value);
                    let Ok(mut output) = output.lock() else {
                        return;
                    };
                    let frame = match VulkanBytesDecoderH265::download_frame(frame) {
                        Ok(frame) => frame,
                        Err(err) => {
                            tracing::debug!("H.265 frame decoding failed: {err}");
                            decode_failed.store(true, Ordering::Relaxed);
                            return;
                        }
                    };
                    if emit_output {
                        output.send_frame(frame);
                    }
                })
                .map_err(VulkanDecoderError::from)?;
        }

        if flush {
            self.submission_tracker
                .wait_for_all(Duration::MAX)
                .map_err(VulkanDecoderError::from)?;

            let mut output = self.output.lock().unwrap();
            let frames = output.frame_sorter.flush();
            for frame in frames {
                (output.on_frame_callback)(frame);
            }
        }

        Ok(())
    }
}

#[cfg(feature = "wgpu")]
pub(crate) struct VulkanWgpuTexturesDecoderH265 {
    decoder: VulkanDecoderH265,
    submission_tracker: SubmissionTracker,
    output: Arc<Mutex<WgpuOutputH265>>,
    wgpu_device: wgpu::Device,
    wgpu_queue: wgpu::Queue,
}

#[cfg(feature = "wgpu")]
struct WgpuOutputH265 {
    frame_sorter: FrameSorter<VideoTexture>,
    on_frame_callback: Box<dyn FnMut(OutputFrame<VideoTexture>) + Send>,
}

#[cfg(feature = "wgpu")]
impl VulkanWgpuTexturesDecoderH265 {
    pub(crate) fn new(
        decoding_device: Arc<DecodingDeviceH265>,
        parameters: DecoderParametersH265,
        wgpu_device: wgpu::Device,
        wgpu_queue: wgpu::Queue,
        on_frame_callback: Box<dyn FnMut(OutputFrame<VideoTexture>) + Send>,
        waiter_thread: Arc<WaiterThreadHandle>,
    ) -> Result<Self, VulkanDecoderError> {
        let transfer_queue_idx = decoding_device.queues.transfer.family_index;
        let decoder = VulkanDecoderH265::new(
            decoding_device,
            parameters,
            ImageModifiers {
                additional_queue_index: transfer_queue_idx,
                create_flags: Default::default(),
                usage_flags: Default::default(),
            },
        )?;
        let submission_tracker = SubmissionTracker::new(
            decoder.decoder.tracker.semaphore_tracker.semaphore.clone(),
            waiter_thread,
            parameters.max_in_flight_submissions as usize,
        );

        Ok(Self {
            decoder,
            submission_tracker,
            output: Arc::new(Mutex::new(WgpuOutputH265 {
                frame_sorter: FrameSorter::default(),
                on_frame_callback,
            })),
            wgpu_device,
            wgpu_queue,
        })
    }
}

#[cfg(feature = "wgpu")]
impl WgpuVideoDecoderBackendH265 for VulkanWgpuTexturesDecoderH265 {
    fn process_event_textures(
        &mut self,
        event: DecoderEvent<'_, AccessUnitH265>,
    ) -> Result<(), VideoDecoderError> {
        let flush = matches!(event, DecoderEvent::Flush);
        let instructions = self.decoder.event_processor.process_event(event)?;

        for instruction in instructions {
            self.submission_tracker
                .wait_if_full(Duration::MAX)
                .map_err(VulkanDecoderError::from)?;

            let Some(submission) = self.decoder.decoder.decode(instruction)? else {
                continue;
            };
            let emit_output = submission.pic_output_flag;
            let (frame, semaphore_wait_value) =
                submission.download_to_wgpu_texture(&self.wgpu_device, &self.wgpu_queue)?;

            let command_buffer_pools = self.decoder.decoder.tracker.command_buffer_pools.clone();
            let decode_failed = self.decoder.event_processor.decode_failed_flag();
            let output = self.output.clone();

            self.submission_tracker
                .submit(Duration::MAX, semaphore_wait_value, move || {
                    command_buffer_pools.mark_submitted_as_free(semaphore_wait_value);
                    let Ok(mut output) = output.lock() else {
                        return;
                    };
                    if let Err(err) = frame.check_decode_results() {
                        tracing::debug!("H.265 frame decoding failed: {err}");
                        decode_failed.store(true, Ordering::Relaxed);
                        return;
                    }
                    if emit_output {
                        let decode_result = DecodeResult {
                            frame: frame.frame,
                            metadata: frame.decode_metadata,
                        };
                        let frames = output.frame_sorter.put(decode_result);
                        for f in frames {
                            (output.on_frame_callback)(f);
                        }
                    }
                })
                .map_err(VulkanDecoderError::from)?;
        }

        if flush {
            self.submission_tracker
                .wait_for_all(Duration::MAX)
                .map_err(VulkanDecoderError::from)?;

            let mut output = self.output.lock().unwrap();
            let frames = output.frame_sorter.flush();
            for frame in frames {
                (output.on_frame_callback)(frame);
            }
        }

        Ok(())
    }
}
