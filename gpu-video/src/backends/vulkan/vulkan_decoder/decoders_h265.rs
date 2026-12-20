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

struct VideoSessionParametersManagerH265 {
    parameters: Arc<VideoSessionParameters>,
    vps: HashMap<u8, VkH265VideoParameterSet>,
    sps: HashMap<u8, VkH265SequenceParameterSet>,
    pps: HashMap<(u8, u8), VkH265PictureParameterSet>,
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

        let vps = self.vps.values().map(|v| v.vps).collect();
        let sps = self.sps.values().map(|s| s.sps).collect();
        let pps = self.pps.values().map(|p| p.pps).collect();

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
        match self.vps.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                e.insert(VkH265VideoParameterSet::from_parsed(vps));
                self.recreate_parameters(vec![self.vps[&key].vps], Vec::new(), Vec::new())
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(VkH265VideoParameterSet::from_parsed(vps));
                self.add_parameters(&[self.vps[&key].vps], &[], &[])
            }
        }
    }

    fn put_sps(&mut self, sps: &Sps) -> Result<(), VulkanDecoderError> {
        let key = sps.sps_seq_parameter_set_id;
        match self.sps.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                e.insert(VkH265SequenceParameterSet::from_parsed(sps));
                self.recreate_parameters(Vec::new(), vec![self.sps[&key].sps], Vec::new())
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(VkH265SequenceParameterSet::from_parsed(sps));
                self.add_parameters(&[], &[self.sps[&key].sps], &[])
            }
        }
    }

    fn put_pps(&mut self, pps: &Pps, vps_id: u8) -> Result<(), VulkanDecoderError> {
        let key = (pps.pps_seq_parameter_set_id, pps.pps_pic_parameter_set_id);
        match self.pps.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                e.insert(VkH265PictureParameterSet::from_parsed(pps, vps_id));
                self.recreate_parameters(Vec::new(), Vec::new(), vec![self.pps[&key].pps])
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(VkH265PictureParameterSet::from_parsed(pps, vps_id));
                self.add_parameters(&[], &[], &[self.pps[&key].pps])
            }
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
        // to begin with the 3-byte Annex B start code prefix `0x000001`.
        let mut bitstream = Vec::with_capacity(decode_info.rbsp_bytes.len());
        let mut slice_segment_offsets: Vec<u32> =
            Vec::with_capacity(decode_info.slice_offsets.len());
        for (idx, &start) in decode_info.slice_offsets.iter().enumerate() {
            let end = decode_info
                .slice_offsets
                .get(idx + 1)
                .copied()
                .unwrap_or(decode_info.rbsp_bytes.len());
            let mut slice = &decode_info.rbsp_bytes[start..end];
            if slice.starts_with(&[0, 0, 0, 1]) {
                slice = &slice[1..];
            }
            slice_segment_offsets.push(bitstream.len() as u32);
            bitstream.extend_from_slice(slice);
        }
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
            &bitstream,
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

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU32,
        path::PathBuf,
        process::{Command, Stdio},
        sync::{Arc, Mutex},
    };

    use crate::{
        DecoderEvent, EncodedInputChunk, EncodedOutputChunk, InputFrame, OutputFrame, RawFrameData,
        RawFrameRef, VideoDevice, VideoInstance,
        device::{
            DecoderParametersH265, EncoderOutputParameters, EncoderParametersH265, VideoParameters,
        },
        instance::VideoInstanceDescriptor,
        parameters::{EncoderPreset, ProfileH265, RateControl},
        parser::h265::InputBytestreamFormatH265,
    };

    fn create_h265_device(enable_validations: bool) -> Option<VideoDevice> {
        let instance = VideoInstance::new(&VideoInstanceDescriptor {
            enable_validations,
            ..Default::default()
        })
        .ok()?;
        let adapter = instance
            .iter_adapters()
            .ok()?
            .find(|a| a.info().decode_capabilities.h265.is_some())?;
        adapter.create_device(&Default::default()).ok()
    }

    fn make_nv12_frame(width: u32, height: u32, frame_idx: u32) -> Vec<u8> {
        let y_size = (width * height) as usize;
        let uv_size = y_size / 2;
        let mut buf = vec![0u8; y_size + uv_size];

        for y in 0..height {
            for x in 0..width {
                let val = ((x + y + frame_idx * 17) % 219 + 16) as u8;
                buf[(y * width + x) as usize] = val;
            }
        }
        for y in 0..(height / 2) {
            for x in 0..(width / 2) {
                let u = ((x * 2 + frame_idx * 11) % 200 + 28) as u8;
                let v = ((y * 2 + frame_idx * 7) % 200 + 28) as u8;
                let idx = y_size + (y * width + x * 2) as usize;
                buf[idx] = u;
                buf[idx + 1] = v;
            }
        }
        buf
    }

    fn nv12_psnr(a: &[u8], b: &[u8]) -> f64 {
        assert_eq!(a.len(), b.len());
        let mse: f64 = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| {
                let d = x as f64 - y as f64;
                d * d
            })
            .sum::<f64>()
            / a.len() as f64;
        if mse == 0.0 {
            f64::INFINITY
        } else {
            10.0 * (255.0_f64 * 255.0 / mse).log10()
        }
    }

    fn find_ffmpeg() -> Option<PathBuf> {
        if Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(PathBuf::from("ffmpeg"));
        }
        // Check WinGet install directory on Windows if PATH wasn't refreshed.
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let pkgs = PathBuf::from(local_app_data).join("Microsoft\\WinGet\\Packages");
            if let Ok(entries) = std::fs::read_dir(pkgs) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().contains("FFmpeg") {
                        for sub in std::fs::read_dir(entry.path())
                            .into_iter()
                            .flatten()
                            .flatten()
                        {
                            let candidate = sub.path().join("bin\\ffmpeg.exe");
                            if candidate.is_file() {
                                return Some(candidate);
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Encodes a synthetic testsrc2 sequence with libx265 using the provided x265 params
    /// and also decodes it with FFmpeg software HEVC decoder to obtain reference NV12 frames.
    fn generate_x265_and_reference(
        ffmpeg: &PathBuf,
        width: u32,
        height: u32,
        num_frames: usize,
        extra_encode_args: &[&str],
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        let tmp_dir = std::env::temp_dir().join(format!(
            "gpu_video_h265_test_{}_{}",
            std::process::id(),
            extra_encode_args
                .join("_")
                .replace([':', '=', '-', ' '], "_")
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let h265_path = tmp_dir.join("stream.h265");
        let nv12_path = tmp_dir.join("ref.nv12");

        let mut enc_cmd = Command::new(ffmpeg);
        enc_cmd
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size={width}x{height}:rate=30"),
                "-frames:v",
                &num_frames.to_string(),
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
            ])
            .args(extra_encode_args)
            .args(["-f", "hevc"])
            .arg(&h265_path);
        let enc_out = enc_cmd.output().expect("failed to run ffmpeg encode");
        assert!(
            enc_out.status.success(),
            "ffmpeg encode failed: {}",
            String::from_utf8_lossy(&enc_out.stderr)
        );

        let dec_out = Command::new(ffmpeg)
            .args(["-y", "-i"])
            .arg(&h265_path)
            .args(["-f", "rawvideo", "-pix_fmt", "nv12"])
            .arg(&nv12_path)
            .output()
            .expect("failed to run ffmpeg decode");
        assert!(
            dec_out.status.success(),
            "ffmpeg decode failed: {}",
            String::from_utf8_lossy(&dec_out.stderr)
        );

        let bitstream = std::fs::read(&h265_path).unwrap();
        let raw_nv12 = std::fs::read(&nv12_path).unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);

        let frame_bytes = (width * height * 3 / 2) as usize;
        assert_eq!(raw_nv12.len(), frame_bytes * num_frames);
        let ref_frames: Vec<Vec<u8>> = raw_nv12
            .chunks_exact(frame_bytes)
            .map(|c| c.to_vec())
            .collect();

        (bitstream, ref_frames)
    }

    fn annex_b_to_hvcc(bitstream: &[u8]) -> Vec<u8> {
        let mut nalus: Vec<&[u8]> = Vec::new();
        let mut i = 0;
        while i < bitstream.len() {
            let sc_len = if i + 4 <= bitstream.len() && bitstream[i..i + 4] == [0, 0, 0, 1] {
                4
            } else if i + 3 <= bitstream.len() && bitstream[i..i + 3] == [0, 0, 1] {
                3
            } else {
                i += 1;
                continue;
            };
            let start = i + sc_len;
            let mut end = start;
            while end < bitstream.len() {
                if (end + 4 <= bitstream.len() && bitstream[end..end + 4] == [0, 0, 0, 1])
                    || (end + 3 <= bitstream.len() && bitstream[end..end + 3] == [0, 0, 1])
                {
                    break;
                }
                end += 1;
            }
            if end > start {
                nalus.push(&bitstream[start..end]);
            }
            i = end;
        }

        let mut out = Vec::with_capacity(bitstream.len());
        for nalu in nalus {
            out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
            out.extend_from_slice(nalu);
        }
        out
    }

    fn decode_bitstream_on_gpu(
        device: &VideoDevice,
        bitstream: &[u8],
        format: InputBytestreamFormatH265,
    ) -> Vec<OutputFrame<RawFrameData>> {
        let frames: Arc<Mutex<Vec<OutputFrame<RawFrameData>>>> = Arc::new(Mutex::new(Vec::new()));
        let frames_cb = frames.clone();
        let mut decoder = device
            .create_bytes_decoder_h265(
                DecoderParametersH265 {
                    bytestream_format: format,
                    ..Default::default()
                },
                Box::new(move |frame| {
                    frames_cb.lock().unwrap().push(frame);
                }),
            )
            .expect("create_bytes_decoder_h265 failed");

        for chunk in bitstream.chunks(4096) {
            decoder
                .decode(EncodedInputChunk {
                    data: chunk,
                    pts: None,
                })
                .expect("decode chunk failed");
        }
        decoder.flush().expect("flush failed");
        drop(decoder);

        std::mem::take(&mut *frames.lock().unwrap())
    }

    fn assert_frames_match_reference(
        label: &str,
        decoded: &[OutputFrame<RawFrameData>],
        reference: &[Vec<u8>],
        width: u32,
        height: u32,
    ) {
        assert_eq!(
            decoded.len(),
            reference.len(),
            "{label}: decoded frame count mismatch"
        );
        for (idx, (dec, ref_frame)) in decoded.iter().zip(reference.iter()).enumerate() {
            assert_eq!(dec.data.width, width, "{label}: frame {idx} width mismatch");
            assert_eq!(
                dec.data.height, height,
                "{label}: frame {idx} height mismatch"
            );
            let max_diff = dec
                .data
                .frame
                .iter()
                .zip(ref_frame.iter())
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            let psnr = nv12_psnr(&dec.data.frame, ref_frame);
            assert!(
                max_diff <= 1,
                "{label}: frame {idx} pixel mismatch! max_diff={max_diff}, psnr={psnr:.2} dB"
            );
        }
    }

    #[test]
    fn gpu_h265_encode_decode_roundtrip_and_dynamic_resolution() {
        let Some(device) = create_h265_device(false) else {
            eprintln!("Skipping: no Vulkan H.265 decode device available");
            return;
        };
        if device.encode_capabilities().h265.is_none() {
            eprintln!("Skipping encode roundtrip: no H.265 encoder available");
            return;
        }

        let encode_seq = |width: u32, height: u32, count: u32, pts_base: u64| {
            let encoded = Arc::new(Mutex::new(Vec::<(Vec<u8>, Option<u64>)>::new()));
            let enc_cb = encoded.clone();
            let mut encoder = device
                .create_bytes_encoder_h265(
                    EncoderParametersH265 {
                        input_parameters: VideoParameters {
                            width: NonZeroU32::new(width).unwrap(),
                            height: NonZeroU32::new(height).unwrap(),
                            target_framerate: 30.into(),
                        },
                        output_parameters: EncoderOutputParameters {
                            idr_period: NonZeroU32::new(10),
                            rate_control: RateControl::Disabled,
                            max_references: None,
                            profile: ProfileH265::Main,
                            preset: EncoderPreset::LowLatency,
                            usage_flags: None,
                            inline_stream_params: Some(true),
                            color_space: None,
                            color_range: None,
                        },
                        max_in_flight_submissions: None,
                    },
                    Box::new(move |chunk: EncodedOutputChunk<Vec<u8>>| {
                        enc_cb.lock().unwrap().push((chunk.data, chunk.pts));
                    }),
                )
                .expect("create_bytes_encoder_h265 failed");

            let mut orig_frames = Vec::new();
            for i in 0..count {
                let raw = make_nv12_frame(width, height, i);
                encoder
                    .encode(
                        &InputFrame {
                            data: RawFrameRef {
                                frame: &raw,
                                width,
                                height,
                            },
                            pts: Some(pts_base + i as u64),
                        },
                        i == 0,
                    )
                    .expect("encode failed");
                orig_frames.push(raw);
            }
            encoder.flush().expect("encoder flush failed");
            drop(encoder);
            let chunks = std::mem::take(&mut *encoded.lock().unwrap());
            (chunks, orig_frames)
        };

        let (chunks_a, orig_a) = encode_seq(640, 360, 12, 100);
        let (chunks_b, orig_b) = encode_seq(320, 240, 6, 200);

        let decoded = Arc::new(Mutex::new(Vec::<OutputFrame<RawFrameData>>::new()));
        let dec_cb = decoded.clone();
        let mut decoder = device
            .create_bytes_decoder_h265(
                DecoderParametersH265::default(),
                Box::new(move |f| dec_cb.lock().unwrap().push(f)),
            )
            .expect("create_bytes_decoder_h265 failed");

        for (data, pts) in &chunks_a {
            decoder
                .decode(EncodedInputChunk { data, pts: *pts })
                .expect("decode seq A failed");
            decoder
                .process_event(DecoderEvent::SignalFrameEnd)
                .expect("SignalFrameEnd failed");
        }

        // Simulate data loss followed by dynamic resolution change (IDR)
        decoder
            .process_event(DecoderEvent::SignalDataLoss)
            .expect("SignalDataLoss failed");

        for (data, pts) in &chunks_b {
            decoder
                .decode(EncodedInputChunk { data, pts: *pts })
                .expect("decode seq B failed");
            decoder
                .process_event(DecoderEvent::SignalFrameEnd)
                .expect("SignalFrameEnd failed");
        }
        decoder.flush().expect("decoder flush failed");
        drop(decoder);

        let out = std::mem::take(&mut *decoded.lock().unwrap());
        assert_eq!(out.len(), orig_a.len() + orig_b.len());

        for (i, (dec, orig)) in out[..orig_a.len()].iter().zip(orig_a.iter()).enumerate() {
            assert_eq!((dec.data.width, dec.data.height), (640, 360));
            assert_eq!(dec.metadata.pts, Some(100 + i as u64));
            let psnr = nv12_psnr(&dec.data.frame, orig);
            assert!(psnr > 28.0, "seq A frame {i} PSNR too low: {psnr:.2} dB");
        }
        for (i, (dec, orig)) in out[orig_a.len()..].iter().zip(orig_b.iter()).enumerate() {
            assert_eq!((dec.data.width, dec.data.height), (320, 240));
            assert_eq!(dec.metadata.pts, Some(200 + i as u64));
            let psnr = nv12_psnr(&dec.data.frame, orig);
            assert!(psnr > 28.0, "seq B frame {i} PSNR too low: {psnr:.2} dB");
        }
    }

    #[test]
    fn gpu_h265_decode_bframes_scaling_lists_multislice_cra_and_hvcc() {
        let Some(device) = create_h265_device(false) else {
            eprintln!("Skipping: no Vulkan H.265 decode device available");
            return;
        };
        let Some(ffmpeg) = find_ffmpeg() else {
            eprintln!("Skipping: ffmpeg executable not found");
            return;
        };

        // 1. Hierarchical B-frames (B-pyramid, 4 refs, 20 frames)
        let (bs_bframes, ref_bframes) = generate_x265_and_reference(
            &ffmpeg,
            320,
            240,
            20,
            &[
                "-x265-params",
                "bframes=3:b-pyramid=1:ref=4:open-gop=0:keyint=12",
            ],
        );
        let dec_bframes =
            decode_bitstream_on_gpu(&device, &bs_bframes, InputBytestreamFormatH265::AnnexB);
        assert_frames_match_reference("b-pyramid", &dec_bframes, &ref_bframes, 320, 240);

        // 2. Same B-pyramid stream packaged as HVCC (4-byte length-prefixed)
        let hvcc_bframes = annex_b_to_hvcc(&bs_bframes);
        let dec_hvcc = decode_bitstream_on_gpu(
            &device,
            &hvcc_bframes,
            InputBytestreamFormatH265::Hvcc {
                prefix_length: crate::parameters::AvccPrefixLength::Bytes4,
            },
        );
        assert_frames_match_reference("hvcc-b-pyramid", &dec_hvcc, &ref_bframes, 320, 240);

        // 3. Explicit scaling lists enabled (SPS scaling_list_data)
        let (bs_scaling, ref_scaling) = generate_x265_and_reference(
            &ffmpeg,
            320,
            240,
            12,
            &[
                "-x265-params",
                "scaling-list=default:bframes=2:ref=3:open-gop=0",
            ],
        );
        let dec_scaling =
            decode_bitstream_on_gpu(&device, &bs_scaling, InputBytestreamFormatH265::AnnexB);
        assert_frames_match_reference("scaling-list", &dec_scaling, &ref_scaling, 320, 240);

        // 4. Multiple slices per picture (4 slices)
        let (bs_slices, ref_slices) = generate_x265_and_reference(
            &ffmpeg,
            320,
            240,
            12,
            &["-x265-params", "slices=4:bframes=2:ref=3:open-gop=0"],
        );
        let dec_slices =
            decode_bitstream_on_gpu(&device, &bs_slices, InputBytestreamFormatH265::AnnexB);
        assert_frames_match_reference("multi-slice", &dec_slices, &ref_slices, 320, 240);

        // 5. Open-GOP CRA + RASL pictures across GOP boundaries
        let (bs_cra, ref_cra) = generate_x265_and_reference(
            &ffmpeg,
            320,
            240,
            20,
            &[
                "-x265-params",
                "open-gop=1:keyint=8:min-keyint=8:bframes=3:ref=3",
            ],
        );
        let dec_cra = decode_bitstream_on_gpu(&device, &bs_cra, InputBytestreamFormatH265::AnnexB);
        assert_frames_match_reference("open-gop-cra", &dec_cra, &ref_cra, 320, 240);

        // 6. Mid-stream join at Open-GOP CRA: skip GOP 0, prepend VPS/SPS/PPS + CRA onwards.
        // RASL leading pictures referencing GOP 0 must be skipped (NoRaslOutputFlag == 1),
        // and all trailing pictures from the CRA onwards must match reference pixels.
        let mut parser = crate::parser::h265::ParserH265::default();
        let mut aus = parser.parse(&bs_cra, None).unwrap();
        aus.extend(parser.flush().unwrap());
        let mut param_bytes = Vec::new();
        let mut cra_idx = None;
        for (i, au) in aus.iter().enumerate() {
            for nalu in &au.0 {
                match &nalu.parsed {
                    crate::parser::h265::ParsedNaluH265::Vps(_)
                    | crate::parser::h265::ParsedNaluH265::Sps(_)
                    | crate::parser::h265::ParsedNaluH265::Pps(_) => {
                        if i == 0 {
                            param_bytes.extend_from_slice(&nalu.raw_bytes);
                        }
                    }
                    crate::parser::h265::ParsedNaluH265::Slice(sh)
                        if i > 0
                            && sh.nal_header.nal_unit_type
                                == crate::parser::h265::NalUnitType::CraNut
                            && cra_idx.is_none() =>
                    {
                        cra_idx = Some(i);
                    }
                    _ => {}
                }
            }
        }
        if let Some(start_au) = cra_idx {
            let mut midstream = param_bytes;
            for au in &aus[start_au..] {
                for nalu in &au.0 {
                    midstream.extend_from_slice(&nalu.raw_bytes);
                }
            }
            let dec_mid =
                decode_bitstream_on_gpu(&device, &midstream, InputBytestreamFormatH265::AnnexB);
            assert!(
                !dec_mid.is_empty() && dec_mid.len() < ref_cra.len(),
                "expected midstream CRA join to skip GOP 0 + RASL frames, got {}",
                dec_mid.len()
            );
            let tail_start = ref_cra.len() - dec_mid.len();
            assert_frames_match_reference(
                "open-gop-midstream-cra",
                &dec_mid,
                &ref_cra[tail_start..],
                320,
                240,
            );
        }

        // 7. Re-run B-pyramid with Vulkan validation layers enabled (if installed).
        if let Some(val_device) = create_h265_device(true) {
            let dec_val = decode_bitstream_on_gpu(
                &val_device,
                &bs_bframes,
                InputBytestreamFormatH265::AnnexB,
            );
            assert_frames_match_reference("vulkan-validated", &dec_val, &ref_bframes, 320, 240);
        }
    }

    #[cfg(feature = "wgpu")]
    #[test]
    fn gpu_h265_decode_wgpu_textures() {
        use crate::{VideoAdapterExt, VideoDeviceExt};

        let Some(ffmpeg) = find_ffmpeg() else {
            eprintln!("Skipping: ffmpeg executable not found");
            return;
        };

        let wgpu_instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Some(wgpu_adapter) =
            pollster::block_on(wgpu_instance.enumerate_adapters(Default::default()))
                .into_iter()
                .find(|a| {
                    a.video_adapter_info()
                        .is_some_and(|info| info.decode_capabilities.h265.is_some())
                })
        else {
            return;
        };
        let (wgpu_device, wgpu_queue) = wgpu_adapter
            .request_device_with_video_support(&Default::default())
            .expect("request_device_with_video_support failed");

        let (bs, _ref_frames) = generate_x265_and_reference(
            &ffmpeg,
            320,
            240,
            10,
            &["-x265-params", "bframes=2:b-pyramid=1:open-gop=0"],
        );

        let count = Arc::new(Mutex::new(0usize));
        let count_cb = count.clone();
        let mut decoder = wgpu_device
            .video()
            .expect("wgpu_device.video() failed")
            .create_wgpu_textures_decoder_h265(
                &wgpu_queue,
                DecoderParametersH265::default(),
                move |frame| {
                    assert_eq!(frame.data.width(), 320);
                    assert_eq!(frame.data.height(), 240);
                    *count_cb.lock().unwrap() += 1;
                },
            )
            .expect("create_wgpu_textures_decoder_h265 failed");

        decoder
            .decode(EncodedInputChunk {
                data: &bs,
                pts: None,
            })
            .expect("wgpu decode failed");
        decoder.flush().expect("wgpu flush failed");

        assert_eq!(*count.lock().unwrap(), 10);
    }

    #[test]
    fn gpu_h265_break_odd_crop_full_range_bt709_and_1080p() {
        let Some(device) = create_h265_device(false) else {
            return;
        };
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };

        // 1. 1920x1080 (non-multiple-of-16 height -> coded 1920x1088 with conformance crop!)
        //    + BT.709 + Full range!
        let (bs_1080p, ref_1080p) = generate_x265_and_reference(
            &ffmpeg,
            1920,
            1080,
            6,
            &[
                "-x265-params",
                "bframes=2:b-pyramid=1:open-gop=0:range=full:colorprim=bt709:transfer=bt709:colormatrix=bt709",
            ],
        );
        let dec_1080p =
            decode_bitstream_on_gpu(&device, &bs_1080p, InputBytestreamFormatH265::AnnexB);
        assert_frames_match_reference("1080p-crop-bt709-full", &dec_1080p, &ref_1080p, 1920, 1080);
        assert_eq!(
            dec_1080p[0].metadata.color_space,
            crate::device::ColorSpace::BT709
        );
        assert_eq!(
            dec_1080p[0].metadata.color_range,
            crate::device::ColorRange::Full
        );

        // 2. 330x186 (neither width nor height divisible by 16!)
        let (bs_odd, ref_odd) = generate_x265_and_reference(
            &ffmpeg,
            330,
            186,
            10,
            &["-x265-params", "bframes=3:b-pyramid=1:open-gop=0"],
        );
        let dec_odd = decode_bitstream_on_gpu(&device, &bs_odd, InputBytestreamFormatH265::AnnexB);
        assert_frames_match_reference("330x186-odd-crop", &dec_odd, &ref_odd, 330, 186);
    }

    #[test]
    fn gpu_h265_break_1byte_chunks_deep_bpyramid_ctu16_and_custom_scaling_list() {
        let Some(device) = create_h265_device(false) else {
            return;
        };
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };

        // 1. Deep B-pyramid (bframes=6, ref=6, ctu=16, deblock=-2,-2, sao=0, amp=1)
        //    fed 1 BYTE AT A TIME into the decoder!
        let (bs_deep, ref_deep) = generate_x265_and_reference(
            &ffmpeg,
            320,
            240,
            24,
            &[
                "-x265-params",
                "ctu=16:rc-lookahead=15:bframes=6:b-pyramid=1:ref=6:deblock=-2,-2:no-sao=1:amp=1:no-strong-intra-smoothing=1:open-gop=0",
            ],
        );

        let frames: Arc<Mutex<Vec<OutputFrame<RawFrameData>>>> = Arc::new(Mutex::new(Vec::new()));
        let frames_cb = frames.clone();
        let mut decoder = device
            .create_bytes_decoder_h265(
                DecoderParametersH265::default(),
                Box::new(move |f| frames_cb.lock().unwrap().push(f)),
            )
            .expect("create decoder");
        for byte in bs_deep.chunks(1) {
            decoder
                .decode(EncodedInputChunk {
                    data: byte,
                    pts: None,
                })
                .expect("1-byte chunk decode failed");
        }
        decoder.flush().expect("flush failed");
        drop(decoder);
        let dec_deep = std::mem::take(&mut *frames.lock().unwrap());
        assert_frames_match_reference("1byte-deep-bpyramid-ctu16", &dec_deep, &ref_deep, 320, 240);

        // 2. Truly CUSTOM (non-default!) scaling list matrices with non-trivial values & DC coefs!
        let sl_filename = format!("gpu_video_custom_scaling_{}.txt", std::process::id());
        let sl_path = std::env::temp_dir().join(&sl_filename);
        let m4_intra = "10,12,14,18,12,14,18,22,14,18,22,28,18,22,28,36";
        let m4_inter = "14,16,18,22,16,18,22,26,18,22,26,32,22,26,32,42";
        let m8_intra = "10,11,12,13,14,16,18,20,11,12,13,14,16,18,20,22,12,13,14,16,18,20,22,25,13,14,16,18,20,22,25,28,14,16,18,20,22,25,28,32,16,18,20,22,25,28,32,36,18,20,22,25,28,32,36,42,20,22,25,28,32,36,42,48";
        let m8_inter = "12,13,14,15,16,18,20,22,13,14,15,16,18,20,22,24,14,15,16,18,20,22,24,27,15,16,18,20,22,24,27,30,16,18,20,22,24,27,30,34,18,20,22,24,27,30,34,38,20,22,24,27,30,34,38,44,22,24,27,30,34,38,44,50";
        let sl_content = format!(
            "INTRA4X4_LUMA\n{m4_intra}\n\
             INTRA4X4_CHROMAU\n{m4_intra}\n\
             INTRA4X4_CHROMAV\n{m4_intra}\n\
             INTER4X4_LUMA\n{m4_inter}\n\
             INTER4X4_CHROMAU\n{m4_inter}\n\
             INTER4X4_CHROMAV\n{m4_inter}\n\
             INTRA8X8_LUMA\n{m8_intra}\n\
             INTRA8X8_CHROMAU\n{m8_intra}\n\
             INTRA8X8_CHROMAV\n{m8_intra}\n\
             INTER8X8_LUMA\n{m8_inter}\n\
             INTER8X8_CHROMAU\n{m8_inter}\n\
             INTER8X8_CHROMAV\n{m8_inter}\n\
             INTRA16X16_LUMA\n{m8_intra}\nINTRA16X16_LUMA_DC\n19\n\
             INTRA16X16_CHROMAU\n{m8_intra}\nINTRA16X16_CHROMAU_DC\n17\n\
             INTRA16X16_CHROMAV\n{m8_intra}\nINTRA16X16_CHROMAV_DC\n17\n\
             INTER16X16_LUMA\n{m8_inter}\nINTER16X16_LUMA_DC\n21\n\
             INTER16X16_CHROMAU\n{m8_inter}\nINTER16X16_CHROMAU_DC\n18\n\
             INTER16X16_CHROMAV\n{m8_inter}\nINTER16X16_CHROMAV_DC\n18\n\
             INTRA32X32_LUMA\n{m8_intra}\nINTRA32X32_LUMA_DC\n23\n\
             INTRA32X32_CHROMAU\n{m8_intra}\nINTRA32X32_CHROMAU_DC\n20\n\
             INTRA32X32_CHROMAV\n{m8_intra}\nINTRA32X32_CHROMAV_DC\n20\n\
             INTER32X32_LUMA\n{m8_inter}\nINTER32X32_LUMA_DC\n25\n\
             INTER32X32_CHROMAU\n{m8_inter}\nINTER32X32_CHROMAU_DC\n22\n\
             INTER32X32_CHROMAV\n{m8_inter}\nINTER32X32_CHROMAV_DC\n22\n"
        );
        std::fs::write(&sl_path, sl_content).unwrap();
        // Escape ':' in Windows drive paths for libx265's colon-delimited option parser.
        let escaped_sl = sl_path
            .to_string_lossy()
            .replace('\\', "/")
            .replace(':', "\\:");
        let x265_arg = format!("scaling-list={escaped_sl}:bframes=2:ref=3:open-gop=0");
        let (bs_custom_sl, ref_custom_sl) =
            generate_x265_and_reference(&ffmpeg, 320, 240, 12, &["-x265-params", &x265_arg]);
        let _ = std::fs::remove_file(&sl_path);
        let dec_custom_sl =
            decode_bitstream_on_gpu(&device, &bs_custom_sl, InputBytestreamFormatH265::AnnexB);
        assert_frames_match_reference(
            "custom-scaling-lists",
            &dec_custom_sl,
            &ref_custom_sl,
            320,
            240,
        );
    }

    #[test]
    fn gpu_h265_break_rapid_resolution_dpb_escalation_and_packet_loss() {
        let Some(device) = create_h265_device(false) else {
            return;
        };
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };

        // Escalate resolution AND DPB slots across 4 back-to-back streams in ONE decoder:
        // 320x240 (ref=1, bf=0) -> 1280x720 (ref=3, bf=2) -> 330x186 (ref=2, bf=1) -> 640x360 (ref=6, bf=5)!
        let (bs1, ref1) = generate_x265_and_reference(
            &ffmpeg,
            320,
            240,
            6,
            &["-x265-params", "bframes=0:ref=1:open-gop=0"],
        );
        let (bs2, ref2) = generate_x265_and_reference(
            &ffmpeg,
            1280,
            720,
            6,
            &["-x265-params", "bframes=2:b-pyramid=1:ref=3:open-gop=0"],
        );
        let (bs3, ref3) = generate_x265_and_reference(
            &ffmpeg,
            330,
            186,
            6,
            &["-x265-params", "bframes=1:ref=2:open-gop=0"],
        );
        let (bs4, ref4) = generate_x265_and_reference(
            &ffmpeg,
            640,
            360,
            12,
            &[
                "-x265-params",
                "rc-lookahead=15:bframes=5:b-pyramid=1:ref=6:open-gop=0",
            ],
        );

        let frames: Arc<Mutex<Vec<OutputFrame<RawFrameData>>>> = Arc::new(Mutex::new(Vec::new()));
        let frames_cb = frames.clone();
        let mut decoder = device
            .create_bytes_decoder_h265(
                DecoderParametersH265::default(),
                Box::new(move |f| frames_cb.lock().unwrap().push(f)),
            )
            .expect("create decoder");

        for bs in [&bs1, &bs2, &bs3, &bs4] {
            decoder
                .decode(EncodedInputChunk {
                    data: bs,
                    pts: None,
                })
                .expect("multi-stream decode failed");
            decoder.flush().expect("flush failed");
        }
        drop(decoder);
        let all = std::mem::take(&mut *frames.lock().unwrap());
        let expected_total = ref1.len() + ref2.len() + ref3.len() + ref4.len();
        assert_eq!(all.len(), expected_total);
        let mut off = 0;
        assert_frames_match_reference("esc-1", &all[off..off + ref1.len()], &ref1, 320, 240);
        off += ref1.len();
        assert_frames_match_reference("esc-2", &all[off..off + ref2.len()], &ref2, 1280, 720);
        off += ref2.len();
        assert_frames_match_reference("esc-3", &all[off..off + ref3.len()], &ref3, 330, 186);
        off += ref3.len();
        assert_frames_match_reference("esc-4", &all[off..off + ref4.len()], &ref4, 640, 360);

        // Packet-loss & garbage recovery test (Strict mode):
        // Feed garbage bytes + mid-GOP P-frames (without IDR), verify no panic,
        // then SignalDataLoss + clean stream -> must recover pixel-accurately!
        let mut parser = crate::parser::h265::ParserH265::default();
        let mut aus = parser.parse(&bs4, None).unwrap();
        aus.extend(parser.flush().unwrap());
        let mut no_idr = Vec::new();
        for nalu in &aus[0].0 {
            if !matches!(nalu.parsed, crate::parser::h265::ParsedNaluH265::Slice(_)) {
                no_idr.extend_from_slice(&nalu.raw_bytes);
            }
        }
        for au in &aus[1..4] {
            for nalu in &au.0 {
                no_idr.extend_from_slice(&nalu.raw_bytes);
            }
        }

        let rec_frames: Arc<Mutex<Vec<OutputFrame<RawFrameData>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let rec_cb = rec_frames.clone();
        let mut strict_dec = device
            .create_bytes_decoder_h265(
                DecoderParametersH265 {
                    corrupted_state_handling: crate::device::CorruptedStateHandling::Strict,
                    ..Default::default()
                },
                Box::new(move |f| rec_cb.lock().unwrap().push(f)),
            )
            .expect("create strict decoder");

        // Starting on non-IDR in Strict mode must error cleanly (no panic).
        let err = strict_dec.decode(EncodedInputChunk {
            data: &no_idr,
            pts: None,
        });
        assert!(err.is_err(), "Strict mode must reject starting on non-IDR");

        // Garbage bytes must not panic.
        let _ = strict_dec.decode(EncodedInputChunk {
            data: &[0, 0, 0, 1, 0x02, 0x01, 0xff, 0xfe, 0xaa, 0x55],
            pts: None,
        });

        // SignalDataLoss + clean stream must recover pixel-accurately!
        strict_dec
            .process_event(DecoderEvent::SignalDataLoss)
            .expect("SignalDataLoss");
        strict_dec
            .decode(EncodedInputChunk {
                data: &bs4,
                pts: None,
            })
            .expect("recovery decode failed");
        strict_dec.flush().expect("recovery flush failed");
        drop(strict_dec);

        let recovered = std::mem::take(&mut *rec_frames.lock().unwrap());
        assert_frames_match_reference("strict-recovery", &recovered, &ref4, 640, 360);

        // Tolerant mode: drop 2 frames mid-GOP, verify no crash/hang, then recover at next IDR!
        let mut broken_stream = Vec::new();
        for (idx, au) in aus.iter().enumerate() {
            if idx == 2 || idx == 3 {
                continue; // Drop frames mid-GOP!
            }
            for nalu in &au.0 {
                broken_stream.extend_from_slice(&nalu.raw_bytes);
            }
        }
        let tol_frames: Arc<Mutex<Vec<OutputFrame<RawFrameData>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let tol_cb = tol_frames.clone();
        let mut tol_dec = device
            .create_bytes_decoder_h265(
                DecoderParametersH265 {
                    corrupted_state_handling: crate::device::CorruptedStateHandling::Tolerant,
                    ..Default::default()
                },
                Box::new(move |f| tol_cb.lock().unwrap().push(f)),
            )
            .expect("create tolerant decoder");
        tol_dec
            .decode(EncodedInputChunk {
                data: &broken_stream,
                pts: None,
            })
            .expect("tolerant decode of dropped frames must not fail");
        tol_dec.flush().expect("tolerant flush 1");
        tol_frames.lock().unwrap().clear();

        // Next clean IDR stream must decode pixel-accurately!
        tol_dec
            .decode(EncodedInputChunk {
                data: &bs1,
                pts: None,
            })
            .expect("tolerant post-loss IDR decode");
        tol_dec.flush().expect("tolerant flush 2");
        drop(tol_dec);
        let tol_recovered = std::mem::take(&mut *tol_frames.lock().unwrap());
        assert_frames_match_reference("tolerant-recovery", &tol_recovered, &ref1, 320, 240);
    }
}
