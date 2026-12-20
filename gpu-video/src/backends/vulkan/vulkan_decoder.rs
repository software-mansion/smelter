use ash::vk;
use tracing::error;

use std::sync::Arc;

use h264_reader::nal::{pps::PicParameterSet, sps::SeqParameterSet};
use rustc_hash::FxHashMap;
use session_resources::VideoSessionResources;

use crate::{
    ParserErrorH264, ParserErrorH265, RawFrameData, ReferenceManagementError, VideoBackendError,
    backends::vulkan::{
        VulkanCommonError, VulkanDevice,
        codec::h264::parameters::SeqParameterSetExt,
        vulkan_device::{DecodingDevice, queues::SubmitSync},
        wrappers::*,
    },
    decoders::VideoDecoderError,
    device::{ColorRange, ColorSpace},
    frame_sorter::{DecodeResult, DecodeResultMetadata},
    parameters::DecoderUsage,
    parser::{
        decoder_instructions::DecoderInstruction,
        reference_manager::{DecodeInformation, ReferenceId},
    },
};

pub mod decoders_h264;
pub mod decoders_h265;
mod session_resources;

pub struct VulkanDecoder<'a> {
    video_session_resources: Option<VideoSessionResources<'a>>,
    pub(crate) tracker: DecoderTracker,
    reference_id_to_dpb_slot_index: FxHashMap<ReferenceId, usize>,
    decoding_device: Arc<DecodingDevice>,
    usage_info: vk::VideoDecodeUsageInfoKHR<'a>,
    image_modifiers: ImageModifiers,
    decode_query_pool_size: u32,
    #[cfg(feature = "wgpu")]
    wgpu_wait_semaphore: Option<Arc<WgpuQueueWaitSemaphore>>,
}

impl<'a> Drop for VulkanDecoder<'a> {
    fn drop(&mut self) {
        if let Err(err) = self.tracker.semaphore_tracker.wait(u64::MAX) {
            error!("Failed to wait for decoder submission: {err}");
        }
    }
}

impl VulkanDecoder<'_> {
    pub(crate) fn new(
        decoding_device: Arc<DecodingDevice>,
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
                decoding_device.h264_decode_queues.family_index,
            )?,
        };

        let tracker = Tracker::new(
            decoding_device.vulkan_device.device.clone(),
            command_buffer_pools,
            Some("decoder"),
        )?;

        let usage_info =
            vk::VideoDecodeUsageInfoKHR::default().video_usage_hints(usage_flags.into());

        Ok(Self {
            decoding_device,
            video_session_resources: None,
            tracker,
            reference_id_to_dpb_slot_index: Default::default(),
            usage_info,
            image_modifiers,
            decode_query_pool_size,
            #[cfg(feature = "wgpu")]
            wgpu_wait_semaphore: None,
        })
    }
}

impl<'a> VulkanDecoder<'a> {
    pub(crate) fn decode<'b>(
        &'b mut self,
        instruction: DecoderInstruction,
    ) -> Result<Option<DecodeSubmission<'b, 'a>>, VulkanDecoderError> {
        match instruction {
            DecoderInstruction::Decode {
                decode_info,
                reference_id,
            } => {
                return self
                    .process_reference_frame(&decode_info, reference_id)
                    .map(Option::Some);
            }

            DecoderInstruction::Idr {
                decode_info,
                reference_id,
            } => {
                return self
                    .process_idr(&decode_info, reference_id)
                    .map(Option::Some);
            }

            DecoderInstruction::Drop { reference_ids } => {
                for reference_id in reference_ids {
                    match self.reference_id_to_dpb_slot_index.remove(&reference_id) {
                        Some(dpb_idx) => self
                            .video_session_resources
                            .as_mut()
                            .map(|s| s.free_reference_picture(dpb_idx)),
                        None => return Err(VulkanDecoderError::NonExistentReferenceRequested),
                    };
                }
            }

            DecoderInstruction::Sps { sps, .. } => self.process_sps(sps)?,

            DecoderInstruction::Pps { pps, .. } => self.process_pps(pps)?,
        }

        Ok(None)
    }

    fn process_sps(&mut self, sps: SeqParameterSet) -> Result<(), VulkanDecoderError> {
        match self.video_session_resources.as_mut() {
            Some(session) => session.process_sps(sps, self.usage_info)?,
            None => {
                self.video_session_resources = Some(VideoSessionResources::new_from_sps(
                    &self.decoding_device,
                    self.tracker.command_buffer_pools.decode.begin_buffer()?,
                    sps,
                    self.usage_info,
                    &mut self.tracker,
                    self.image_modifiers,
                    self.decode_query_pool_size,
                )?)
            }
        }

        Ok(())
    }

    fn process_pps(&mut self, pps: PicParameterSet) -> Result<(), VulkanDecoderError> {
        self.video_session_resources
            .as_mut()
            .ok_or(VulkanDecoderError::NoSession)?
            .process_pps(pps)?;

        Ok(())
    }

    fn process_idr<'b>(
        &'b mut self,
        decode_information: &DecodeInformation,
        reference_id: ReferenceId,
    ) -> Result<DecodeSubmission<'b, 'a>, VulkanDecoderError> {
        self.do_decode(decode_information, reference_id, true, true)
    }

    fn process_reference_frame<'b>(
        &'b mut self,
        decode_information: &DecodeInformation,
        reference_id: ReferenceId,
    ) -> Result<DecodeSubmission<'b, 'a>, VulkanDecoderError> {
        self.do_decode(decode_information, reference_id, false, true)
    }

    fn do_decode<'b>(
        &'b mut self,
        decode_information: &'_ DecodeInformation,
        reference_id: ReferenceId,
        is_idr: bool,
        is_reference: bool,
    ) -> Result<DecodeSubmission<'b, 'a>, VulkanDecoderError> {
        let video_session_resources = self
            .video_session_resources
            .as_mut()
            .ok_or(VulkanDecoderError::NoSession)?;

        let sps = video_session_resources
            .sps
            .get(&decode_information.sps_id)
            .ok_or(VulkanDecoderError::InvalidInputData(format!(
                "Unknown SPS id {}",
                decode_information.sps_id
            )))?;

        let cropped_extent = sps.size()?;
        let color_space = ColorSpace::from(sps);
        let color_range = ColorRange::from(sps);

        if is_idr {
            video_session_resources.ensure_session(
                &self.decoding_device,
                self.tracker.command_buffer_pools.decode.begin_buffer()?,
                &mut self.tracker,
                sps.coded_size(),
            )?;
        }

        // upload data to a buffer
        let size = (decode_information.rbsp_bytes.len() as u64).next_multiple_of(
            self.decoding_device
                .profile_capabilities
                .video_capabilities
                .min_bitstream_buffer_size_alignment,
        );

        let mut buffer = video_session_resources.decode_buffer_pool.buffer()?;
        buffer.upload_data(
            &decode_information.rbsp_bytes,
            size,
            &video_session_resources.parameters.profile_info.profile_info,
        )?;

        // decode
        // IDR - remove all reference picures
        if is_idr {
            video_session_resources
                .decoding_images
                .reset_all_allocations();

            self.reference_id_to_dpb_slot_index = Default::default();
        }

        // begin video coding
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
                )
        };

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
                .cmd_begin_video_coding_khr(cmd_buffer.buffer(), &begin_info)
        };

        // IDR - issue the reset command to the video session
        if is_idr {
            let control_info = vk::VideoCodingControlInfoKHR::default()
                .flags(vk::VideoCodingControlFlagsKHR::RESET);

            unsafe {
                self.decoding_device
                    .vulkan_device
                    .device
                    .video_queue_ext
                    .cmd_control_video_coding_khr(cmd_buffer.buffer(), &control_info)
            };
        }

        // allocate a new reference picture and fill out the forms to get it set up
        let new_reference_slot_index = video_session_resources
            .decoding_images
            .allocate_reference_picture()?;

        let new_reference_slot_std_reference_info = decode_information.picture_info.into();
        let mut new_reference_slot_dpb_slot_info = vk::VideoDecodeH264DpbSlotInfoKHR::default()
            .std_reference_info(&new_reference_slot_std_reference_info);

        let new_reference_slot_video_picture_resource_info = video_session_resources
            .decoding_images
            .video_resource_info(new_reference_slot_index)
            .unwrap();

        let setup_reference_slot = vk::VideoReferenceSlotInfoKHR::default()
            .picture_resource(new_reference_slot_video_picture_resource_info)
            .slot_index(new_reference_slot_index as i32)
            .push_next(&mut new_reference_slot_dpb_slot_info);

        // prepare the reference list
        let reference_slots = video_session_resources
            .decoding_images
            .reference_slot_info();

        let references_std_ref_info = Self::prepare_references_std_ref_info(decode_information);

        let mut references_dpb_slot_info =
            Self::prepare_references_dpb_slot_info(&references_std_ref_info);

        let pic_reference_slots = Self::prepare_reference_list_slot_info(
            &self.reference_id_to_dpb_slot_index,
            &reference_slots,
            &mut references_dpb_slot_info,
            decode_information,
        )?;

        // prepare the decode target picture
        let std_picture_info = vk::native::StdVideoDecodeH264PictureInfo {
            flags: vk::native::StdVideoDecodeH264PictureInfoFlags {
                _bitfield_align_1: [],
                __bindgen_padding_0: [0; 3],
                _bitfield_1: vk::native::StdVideoDecodeH264PictureInfoFlags::new_bitfield_1(
                    matches!(
                        decode_information.header.field_pic,
                        h264_reader::nal::slice::FieldPic::Field(..)
                    )
                    .into(),
                    is_idr.into(),
                    is_idr.into(),
                    0,
                    is_reference.into(),
                    0,
                ),
            },
            PicOrderCnt: decode_information.picture_info.PicOrderCnt_for_decoding,
            seq_parameter_set_id: decode_information.sps_id,
            pic_parameter_set_id: decode_information.pps_id,
            frame_num: decode_information.header.frame_num,
            idr_pic_id: decode_information
                .header
                .idr_pic_id
                .map(|a| a as u16)
                .unwrap_or(0),
            reserved1: 0,
            reserved2: 0,
        };

        let slice_offsets = decode_information
            .slice_indices
            .iter()
            .map(|&x| x as u32)
            .collect::<Vec<_>>();

        let mut decode_h264_picture_info = vk::VideoDecodeH264PictureInfoKHR::default()
            .std_picture_info(&std_picture_info)
            .slice_offsets(&slice_offsets);

        let dst_picture_resource_info = &video_session_resources
            .decoding_images
            .target_picture_resource_info(new_reference_slot_index)
            .unwrap();

        // these 3 variables are for copying the result later
        let (target_image, target_layer) = video_session_resources
            .decoding_images
            .target_info(new_reference_slot_index);

        // fill out the final struct and issue the command
        let decode_info = vk::VideoDecodeInfoKHR::default()
            .src_buffer(*buffer.buffer)
            .src_buffer_offset(0)
            .src_buffer_range(size)
            .dst_picture_resource(*dst_picture_resource_info)
            .setup_reference_slot(&setup_reference_slot)
            .reference_slots(&pic_reference_slots)
            .push_next(&mut decode_h264_picture_info);

        if let Some(query) = result_query.as_ref() {
            query.begin_query(cmd_buffer.buffer());
        }

        unsafe {
            self.decoding_device
                .vulkan_device
                .device
                .video_decode_queue_ext
                .cmd_decode_video_khr(cmd_buffer.buffer(), &decode_info)
        };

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
                )
        };

        self.decoding_device.h264_decode_queues.submit(
            cmd_buffer.end()?,
            &mut self.tracker.semaphore_tracker,
            SubmitSync::WaitOnPrevious {
                wait_stages: vk::PipelineStageFlags2::ALL_COMMANDS,
                additional_wait: None,
            },
            vk::PipelineStageFlags2::ALL_COMMANDS,
            DecoderTrackerWaitState::Decode,
        )?;

        // after the decode save the new reference picture
        self.reference_id_to_dpb_slot_index
            .insert(reference_id, new_reference_slot_index);

        let in_flight_resources = InFlightDecodeResources {
            _video_session: video_session_resources.video_session.clone(),
            _video_session_params: video_session_resources
                .parameters_manager
                .parameters
                .clone(),
            _dpb_image_with_view: video_session_resources
                .decoding_images
                .dpb_image_with_view(),
            _dst_image_with_view: video_session_resources
                .decoding_images
                .dst_image_with_view(),
            input_buffer: Some(buffer),
        };

        Ok(DecodeSubmission {
            decode_result: DecodeResult {
                frame: DecodeSubmissionImageInfo {
                    image: target_image,
                    layer: target_layer as u32,
                },
                metadata: DecodeResultMetadata {
                    pic_order_cnt: decode_information.picture_info.PicOrderCnt_for_decoding[0],
                    max_num_reorder_frames: decode_information.max_num_reorder_frames,
                    is_idr,
                    pts: decode_information.pts,
                    color_space,
                    color_range,
                    cropped_width: cropped_extent.width,
                    cropped_height: cropped_extent.height,
                },
            },
            result_query,
            in_flight_resources,
            decoder: self,
        })
    }

    #[cfg(feature = "wgpu")]
    fn output_to_wgpu_texture(
        &mut self,
        wgpu_device: &wgpu::Device,
        wgpu_queue: &wgpu::Queue,
        decode_output: &DecodeResult<DecodeSubmissionImageInfo>,
    ) -> Result<(wgpu::Texture, SemaphoreWaitValue), VulkanDecoderError> {
        copy_image_to_wgpu_texture_with(
            &self.decoding_device.vulkan_device,
            &mut self.tracker,
            &mut self.wgpu_wait_semaphore,
            wgpu_device,
            wgpu_queue,
            decode_output,
        )
    }

    fn output_to_buffer(
        &mut self,
        decode_output: &DecodeResult<DecodeSubmissionImageInfo>,
    ) -> Result<(Buffer, SemaphoreWaitValue), VulkanDecoderError> {
        let extent = vk::Extent3D {
            width: decode_output.metadata.cropped_width,
            height: decode_output.metadata.cropped_height,
            depth: 1,
        };
        self.copy_image_to_buffer(
            &decode_output.frame.image,
            extent,
            decode_output.frame.layer,
        )
    }

    fn prepare_references_std_ref_info(
        decode_information: &DecodeInformation,
    ) -> Vec<vk::native::StdVideoDecodeH264ReferenceInfo> {
        decode_information
            .reference_pictures
            .iter()
            .map(|&ref_info| ref_info.into())
            .collect::<Vec<_>>()
    }

    fn prepare_references_dpb_slot_info(
        references_std_ref_info: &[vk::native::StdVideoDecodeH264ReferenceInfo],
    ) -> Vec<vk::VideoDecodeH264DpbSlotInfoKHR<'_>> {
        references_std_ref_info
            .iter()
            .map(|info| vk::VideoDecodeH264DpbSlotInfoKHR::default().std_reference_info(info))
            .collect::<Vec<_>>()
    }

    fn prepare_reference_list_slot_info<'b>(
        reference_id_to_dpb_slot_index: &FxHashMap<ReferenceId, usize>,
        reference_slots: &'b [vk::VideoReferenceSlotInfoKHR<'b>],
        references_dpb_slot_info: &'b mut [vk::VideoDecodeH264DpbSlotInfoKHR<'b>],
        decode_information: &'b DecodeInformation,
    ) -> Result<Vec<vk::VideoReferenceSlotInfoKHR<'b>>, VulkanDecoderError> {
        let mut pic_reference_slots: Vec<vk::VideoReferenceSlotInfoKHR<'b>> = Vec::new();
        for (ref_info, dpb_slot_info) in decode_information
            .reference_pictures
            .iter()
            .zip(references_dpb_slot_info.iter_mut())
        {
            let i = *reference_id_to_dpb_slot_index
                .get(&ref_info.id)
                .ok_or(VulkanDecoderError::NonExistentReferenceRequested)?;

            let reference = *reference_slots
                .get(i)
                .ok_or(VulkanDecoderError::NonExistentReferenceRequested)?;

            if reference.slot_index < 0 || reference.p_picture_resource.is_null() {
                return Err(VulkanDecoderError::NonExistentReferenceRequested);
            }

            let reference = reference.push_next(dpb_slot_info);

            if pic_reference_slots
                .iter()
                .all(|r| r.slot_index != reference.slot_index)
            {
                pic_reference_slots.push(reference);
            }
        }

        Ok(pic_reference_slots)
    }

    fn copy_image_to_buffer(
        &mut self,
        image: &Image,
        dimensions: vk::Extent3D,
        layer: u32,
    ) -> Result<(Buffer, SemaphoreWaitValue), VulkanDecoderError> {
        copy_image_to_buffer_with(
            &self.decoding_device.vulkan_device,
            &mut self.tracker,
            image,
            dimensions,
            layer,
        )
    }
}

pub(super) fn copy_image_to_buffer_with(
    vulkan_device: &VulkanDevice,
    tracker: &mut DecoderTracker,
    image: &Image,
    dimensions: vk::Extent3D,
    layer: u32,
) -> Result<(Buffer, SemaphoreWaitValue), VulkanDecoderError> {
    let mut cmd_buffer = tracker.command_buffer_pools.transfer.begin_buffer()?;

    image.transition_layout_single_layer(
        &mut cmd_buffer,
        vk::PipelineStageFlags2::NONE..vk::PipelineStageFlags2::COPY,
        vk::AccessFlags2::NONE..vk::AccessFlags2::TRANSFER_READ,
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        layer,
    )?;

    let y_plane_size = dimensions.width as u64 * dimensions.height as u64;

    let dst_buffer = Buffer::new_transfer(
        vulkan_device.allocator.clone(),
        y_plane_size * 3 / 2,
        TransferDirection::GpuToMem,
    )?;

    let copy_info = [
        vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                mip_level: 0,
                layer_count: 1,
                base_array_layer: layer,
                aspect_mask: vk::ImageAspectFlags::PLANE_0,
            })
            .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
            .image_extent(vk::Extent3D {
                width: dimensions.width,
                height: dimensions.height,
                depth: 1,
            })
            .buffer_offset(0)
            .buffer_row_length(0)
            .buffer_image_height(0),
        vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                mip_level: 0,
                layer_count: 1,
                base_array_layer: layer,
                aspect_mask: vk::ImageAspectFlags::PLANE_1,
            })
            .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
            .image_extent(vk::Extent3D {
                width: dimensions.width / 2,
                height: dimensions.height / 2,
                depth: 1,
            })
            .buffer_offset(y_plane_size)
            .buffer_row_length(0)
            .buffer_image_height(0),
    ];

    unsafe {
        vulkan_device.device.cmd_copy_image_to_buffer(
            cmd_buffer.buffer(),
            **image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            *dst_buffer,
            &copy_info,
        )
    };

    let wait_value = vulkan_device.queues.transfer.submit(
        cmd_buffer.end()?,
        &mut tracker.semaphore_tracker,
        SubmitSync::WaitOnPrevious {
            wait_stages: vk::PipelineStageFlags2::ALL_COMMANDS,
            additional_wait: None,
        },
        vk::PipelineStageFlags2::ALL_COMMANDS,
        DecoderTrackerWaitState::DownloadImageToBuffer,
    )?;

    Ok((dst_buffer, wait_value))
}

#[cfg(feature = "wgpu")]
pub(super) fn copy_image_to_wgpu_texture_with(
    vulkan_device: &VulkanDevice,
    tracker: &mut DecoderTracker,
    wgpu_wait_semaphore: &mut Option<Arc<WgpuQueueWaitSemaphore>>,
    wgpu_device: &wgpu::Device,
    wgpu_queue: &wgpu::Queue,
    decode_output: &DecodeResult<DecodeSubmissionImageInfo>,
) -> Result<(wgpu::Texture, SemaphoreWaitValue), VulkanDecoderError> {
    use wgpu::hal::vulkan::Api as VkApi;

    let hal_device = unsafe { wgpu_device.as_hal::<VkApi>().unwrap() };

    let copy_extent = vk::Extent3D {
        width: decode_output.metadata.cropped_width,
        height: decode_output.metadata.cropped_height,
        depth: 1,
    };

    let queue_indices = [
        vulkan_device.queues.transfer.family_index as u32,
        vulkan_device.queues.wgpu.family_index as u32,
    ];

    let create_info = vk::ImageCreateInfo::default()
        .flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
        .extent(copy_extent)
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(
            vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_DST
                | vk::ImageUsageFlags::TRANSFER_SRC,
        )
        .sharing_mode(vk::SharingMode::CONCURRENT)
        .queue_family_indices(&queue_indices)
        .initial_layout(vk::ImageLayout::UNDEFINED);

    let image = Image::new(
        vulkan_device.allocator.clone(),
        &create_info,
        tracker.image_layout_tracker.clone(),
        false,
    )?;

    let mut cmd_buffer = tracker.command_buffer_pools.transfer.begin_buffer()?;

    decode_output.frame.image.transition_layout_single_layer(
        &mut cmd_buffer,
        vk::PipelineStageFlags2::NONE..vk::PipelineStageFlags2::COPY,
        vk::AccessFlags2::NONE..vk::AccessFlags2::TRANSFER_READ,
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        decode_output.frame.layer,
    )?;

    image.transition_layout_single_layer(
        &mut cmd_buffer,
        vk::PipelineStageFlags2::NONE..vk::PipelineStageFlags2::COPY,
        vk::AccessFlags2::NONE..vk::AccessFlags2::TRANSFER_WRITE,
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        0,
    )?;

    let copy_info = [
        vk::ImageCopy::default()
            .src_subresource(vk::ImageSubresourceLayers {
                base_array_layer: decode_output.frame.layer,
                mip_level: 0,
                layer_count: 1,
                aspect_mask: vk::ImageAspectFlags::PLANE_0,
            })
            .src_offset(vk::Offset3D::default())
            .dst_subresource(vk::ImageSubresourceLayers {
                base_array_layer: 0,
                mip_level: 0,
                layer_count: 1,
                aspect_mask: vk::ImageAspectFlags::PLANE_0,
            })
            .dst_offset(vk::Offset3D::default())
            .extent(copy_extent),
        vk::ImageCopy::default()
            .src_subresource(vk::ImageSubresourceLayers {
                base_array_layer: decode_output.frame.layer,
                mip_level: 0,
                layer_count: 1,
                aspect_mask: vk::ImageAspectFlags::PLANE_1,
            })
            .src_offset(vk::Offset3D::default())
            .dst_subresource(vk::ImageSubresourceLayers {
                base_array_layer: 0,
                mip_level: 0,
                layer_count: 1,
                aspect_mask: vk::ImageAspectFlags::PLANE_1,
            })
            .dst_offset(vk::Offset3D::default())
            .extent(vk::Extent3D {
                width: copy_extent.width / 2,
                height: copy_extent.height / 2,
                ..copy_extent
            }),
    ];

    unsafe {
        vulkan_device.device.cmd_copy_image(
            cmd_buffer.buffer(),
            decode_output.frame.image.image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            *image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &copy_info,
        );
    }

    let semaphore_wait_value = vulkan_device.queues.transfer.submit(
        cmd_buffer.end()?,
        &mut tracker.semaphore_tracker,
        SubmitSync::WaitOnPrevious {
            wait_stages: vk::PipelineStageFlags2::ALL_COMMANDS,
            additional_wait: None,
        },
        vk::PipelineStageFlags2::ALL_COMMANDS,
        DecoderTrackerWaitState::DownloadImageToBuffer,
    )?;

    let wait_semaphore = wgpu_wait_semaphore
        .get_or_insert_with(|| {
            Arc::new(WgpuQueueWaitSemaphore::new(
                tracker.semaphore_tracker.semaphore.clone(),
                wgpu_queue.clone(),
            ))
        })
        .clone();
    wait_semaphore.add_wait(semaphore_wait_value, vk::PipelineStageFlags::ALL_COMMANDS);

    let image = Arc::new(image);
    let image_clone = image.clone();

    let hal_texture = unsafe {
        hal_device.texture_from_raw(
            **image,
            &wgpu::hal::TextureDescriptor {
                label: Some("vulkan video output texture"),
                usage: wgpu::TextureUses::RESOURCE
                    | wgpu::TextureUses::COPY_DST
                    | wgpu::TextureUses::COPY_SRC,
                memory_flags: wgpu::hal::MemoryFlags::empty(),
                size: wgpu::Extent3d {
                    width: copy_extent.width,
                    height: copy_extent.height,
                    depth_or_array_layers: copy_extent.depth,
                },
                dimension: wgpu::TextureDimension::D2,
                sample_count: 1,
                view_formats: Vec::new(),
                format: wgpu::TextureFormat::NV12,
                mip_level_count: 1,
            },
            Some(Box::new(move || {
                drop(wait_semaphore);
                drop(image_clone);
            })),
            wgpu::hal::vulkan::TextureMemory::External,
        )
    };

    let wgpu_texture = unsafe {
        wgpu_device.create_texture_from_hal::<VkApi>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("vulkan video output texture"),
                usage: wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                size: wgpu::Extent3d {
                    width: copy_extent.width,
                    height: copy_extent.height,
                    depth_or_array_layers: copy_extent.depth,
                },
                dimension: wgpu::TextureDimension::D2,
                sample_count: 1,
                view_formats: &[],
                format: wgpu::TextureFormat::NV12,
                mip_level_count: 1,
            },
            wgpu::TextureUses::COPY_DST,
        )
    };

    Ok((wgpu_texture, semaphore_wait_value))
}

#[derive(Debug, thiserror::Error)]
pub enum VulkanDecoderError {
    #[error("Vulkan error: {0}")]
    VkError(#[from] vk::Result),

    #[error("The device does not support vulkan decoding")]
    VulkanDecoderUnsupported,

    #[error(
        "A NALU requiring a session received before a session was created (probably before receiving first SPS)"
    )]
    NoSession,

    #[error(
        "A picture which is not in the decoded pictures buffer was requested as a reference picture"
    )]
    NonExistentReferenceRequested,

    #[error("Invalid input data for the decoder: {0}.")]
    InvalidInputData(String),

    #[error("Monochrome video is not supported")]
    MonochromeChromaFormatUnsupported,

    #[error("H264 parser error: {0}")]
    ParserError(#[from] ParserErrorH264),

    #[error("H265 parser error: {0}")]
    ParserErrorH265(#[from] ParserErrorH265),

    #[error("Reference management error: {0}")]
    ReferenceManagementError(#[from] ReferenceManagementError),

    #[error(transparent)]
    VulkanCommonError(#[from] VulkanCommonError),
}

impl From<VulkanDecoderError> for VideoDecoderError {
    fn from(err: VulkanDecoderError) -> Self {
        match err {
            VulkanDecoderError::VulkanDecoderUnsupported => VideoDecoderError::DecoderUnsupported,
            VulkanDecoderError::InvalidInputData(err_msg) => {
                VideoDecoderError::InvalidInputData(err_msg)
            }
            VulkanDecoderError::ParserError(err) => VideoDecoderError::ParserError(err),
            VulkanDecoderError::ParserErrorH265(err) => VideoDecoderError::ParserErrorH265(err),
            VulkanDecoderError::ReferenceManagementError(err) => {
                VideoDecoderError::ReferenceManagementError(err)
            }
            VulkanDecoderError::VkError(_)
            | VulkanDecoderError::NoSession
            | VulkanDecoderError::NonExistentReferenceRequested
            | VulkanDecoderError::MonochromeChromaFormatUnsupported
            | VulkanDecoderError::VulkanCommonError(_) => Self::BackendError(VideoBackendError {
                message: err.to_string(),
                source: Box::new(err),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ImageModifiers {
    pub(crate) create_flags: vk::ImageCreateFlags,
    pub(crate) usage_flags: vk::ImageUsageFlags,
    pub(crate) additional_queue_index: usize,
}

pub(crate) enum DecoderTrackerWaitState {
    NewDecodingImagesLayoutTransition,
    Decode,
    DownloadImageToBuffer,
    #[cfg_attr(not(feature = "transcoder"), allow(dead_code))]
    ExternalProcessing,
}

pub(crate) struct DecoderTrackerKind {}

impl TrackerKind for DecoderTrackerKind {
    type WaitState = DecoderTrackerWaitState;

    type CommandBufferPools = DecoderCommandBufferPools;
}

#[derive(Clone)]
pub(crate) struct DecoderCommandBufferPools {
    pub(super) decode: CommandBufferPool,
    pub(super) transfer: CommandBufferPool,
}

impl CommandBufferPoolStorage for DecoderCommandBufferPools {
    fn mark_submitted_as_free(&self, last_waited_for: SemaphoreWaitValue) {
        self.decode.mark_submitted_as_free(last_waited_for);
        self.transfer.mark_submitted_as_free(last_waited_for);
    }
}

pub(crate) type DecoderTracker = Tracker<DecoderTrackerKind>;

pub(crate) struct DecodeSubmissionImageInfo {
    pub(crate) image: Arc<Image>,
    pub(crate) layer: u32,
}

/// Vulkan resources that must be kept alive while a decode submission is in flight.
pub(crate) struct InFlightDecodeResources {
    _video_session: Arc<VideoSession>,
    _video_session_params: Arc<VideoSessionParameters>,
    _dpb_image_with_view: Arc<ImageWithView>,
    _dst_image_with_view: Option<Arc<ImageWithView>>,
    input_buffer: Option<DecodeInputBuffer>,
}

impl InFlightDecodeResources {
    pub(crate) fn new(
        video_session: Arc<VideoSession>,
        video_session_params: Arc<VideoSessionParameters>,
        dpb_image_with_view: Arc<ImageWithView>,
        dst_image_with_view: Option<Arc<ImageWithView>>,
        input_buffer: DecodeInputBuffer,
    ) -> Self {
        Self {
            _video_session: video_session,
            _video_session_params: video_session_params,
            _dpb_image_with_view: dpb_image_with_view,
            _dst_image_with_view: dst_image_with_view,
            input_buffer: Some(input_buffer),
        }
    }
}

impl Drop for InFlightDecodeResources {
    fn drop(&mut self) {
        let Some(input_buffer) = self.input_buffer.take() else {
            return;
        };
        input_buffer.release_to_pool();
    }
}

pub(crate) struct DecodeSubmission<'borrow, 'decoder> {
    pub(crate) decode_result: DecodeResult<DecodeSubmissionImageInfo>,
    pub(crate) decoder: &'borrow mut VulkanDecoder<'decoder>,
    pub(crate) result_query: Option<ResultQuery<vk::QueryResultStatusKHR>>,
    pub(crate) in_flight_resources: InFlightDecodeResources,
}

impl DecodeSubmission<'_, '_> {
    pub(crate) fn download_to_buffer(
        self,
    ) -> Result<(DownloadFrameSubmission<Buffer>, SemaphoreWaitValue), VulkanDecoderError> {
        let (buffer, wait_value) = self.decoder.output_to_buffer(&self.decode_result)?;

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
    pub(crate) fn download_to_wgpu_texture(
        self,
        wgpu_device: &wgpu::Device,
        wgpu_queue: &wgpu::Queue,
    ) -> Result<
        (
            DownloadFrameSubmission<crate::VideoTexture>,
            SemaphoreWaitValue,
        ),
        VulkanDecoderError,
    > {
        let (texture, wait_value) =
            self.decoder
                .output_to_wgpu_texture(wgpu_device, wgpu_queue, &self.decode_result)?;

        Ok((
            DownloadFrameSubmission {
                frame: crate::VideoTexture::from_nv12_texture(texture),
                decode_metadata: self.decode_result.metadata,
                result_query: self.result_query,
                _in_flight_resources: self.in_flight_resources,
            },
            wait_value,
        ))
    }
}

pub(crate) struct DownloadFrameSubmission<T> {
    pub(crate) frame: T,
    pub(crate) decode_metadata: DecodeResultMetadata,
    pub(crate) result_query: Option<ResultQuery<vk::QueryResultStatusKHR>>,
    pub(crate) _in_flight_resources: InFlightDecodeResources,
}

impl DownloadFrameSubmission<Buffer> {
    /// ## Safety
    /// the submission must finish before this method can be called
    pub(crate) unsafe fn output_to_bytes(
        mut self,
    ) -> Result<DecodeResult<RawFrameData>, VulkanDecoderError> {
        let metadata = self.decode_metadata;
        let width = metadata.cropped_width;
        let height = metadata.cropped_height;

        let data = unsafe {
            self.frame
                .download_data_from_buffer(width as usize * height as usize * 3 / 2)?
        };

        Ok(DecodeResult {
            frame: RawFrameData {
                frame: data,
                width,
                height,
            },
            metadata,
        })
    }
}

impl<T> DownloadFrameSubmission<T> {
    pub(crate) fn check_decode_results(&self) -> Result<(), VulkanDecoderError> {
        let Some(query) = &self.result_query else {
            return Ok(());
        };
        Ok(query.check_results_blocking()?)
    }
}

impl From<DecoderUsage> for vk::VideoDecodeUsageFlagsKHR {
    fn from(usage: DecoderUsage) -> Self {
        match usage {
            DecoderUsage::Default => Self::DEFAULT,
            DecoderUsage::Transcoding => Self::TRANSCODING,
            DecoderUsage::Offline => Self::OFFLINE,
            DecoderUsage::Streaming => Self::STREAMING,
        }
    }
}
