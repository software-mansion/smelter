use ash::vk;

use crate::backends::vulkan::wrappers::{
    Device, VideoDecodeQueueExt, VideoEncodeQueueExt, VideoQueueExt,
    tasks::{Access, Direction, Resource, SubresourceKey, Use},
};

use super::{BufferRange, ImageLayer, Picture, SessionToken, Step, TaskError, TaskId};

pub(crate) struct Recorder<'a> {
    pub(super) command_buffer: vk::CommandBuffer,
    pub(super) device: &'a Device,
    pub(super) task: TaskId,
    pub(super) step: &'a mut Step,
}

pub(crate) struct BeginCoding<'a> {
    pub(crate) order: Option<&'a [u32]>,
    pub(crate) p_next: Option<&'a mut dyn vk::ExtendsVideoBeginCodingInfoKHR>,
    pub(crate) reset: Option<vk::VideoCodingControlInfoKHR<'a>>,
}

pub(crate) struct CodingScope<'r, 'a> {
    recorder: &'r mut Recorder<'a>,
}

impl<'a> Recorder<'a> {
    pub(super) fn new(
        command_buffer: vk::CommandBuffer,
        device: &'a Device,
        task: TaskId,
        step: &'a mut Step,
    ) -> Self {
        Self {
            command_buffer,
            device,
            task,
            step,
        }
    }

    pub(crate) fn command_buffer(&self) -> vk::CommandBuffer {
        self.command_buffer
    }

    pub(crate) fn device(&self) -> &Device {
        self.device
    }

    fn find_access(&self, key: SubresourceKey) -> Result<&Access, TaskError> {
        let access = self
            .step
            .accesses
            .iter()
            .find(|a| a.resource.key().is_some_and(|k| k == key));

        access.ok_or(TaskError::UndeclaredInStep)
    }

    pub(crate) fn layout_of(&self, range: &ImageLayer) -> Result<vk::ImageLayout, TaskError> {
        let access = self.find_access(range.key())?;
        Ok(access.usage.layout().unwrap())
    }

    pub(crate) fn view(&self, picture: &Picture) -> Result<vk::ImageView, TaskError> {
        let access = self.find_access(picture.layer.key())?;
        if access.usage.is_dpb() {
            return Err(TaskError::DpbUseNeedsSlot {
                usage: access.usage,
            });
        }

        Ok(picture.view.view)
    }

    pub(crate) fn buffer(&self, range: &BufferRange) -> Result<vk::Buffer, TaskError> {
        self.find_access(range.key())?;

        Ok(range.buffer.buffer)
    }

    pub(crate) fn coding<T>(
        &mut self,
        session: SessionToken,
        begin: BeginCoding<'_>,
        body: impl FnOnce(&mut CodingScope<'_, 'a>) -> Result<T, TaskError>,
    ) -> Result<T, TaskError> {
        self.check_session_token(&session)?;

        if let Some(reset) = &begin.reset {
            if !reset.flags.contains(vk::VideoCodingControlFlagsKHR::RESET) {
                return Err(TaskError::ControlWithoutReset { flags: reset.flags });
            }
        } else if session.needs_reset() {
            return Err(TaskError::SessionNotReset);
        }

        let slots = self.picture_resource_infos(begin.order)?;
        let reference_slots = self.reference_slots(&slots);

        let session = self
            .step
            .session
            .as_ref()
            .expect("SessionToken proves step has a session");
        let mut info = vk::VideoBeginCodingInfoKHR::default()
            .video_session(session.session.session)
            .video_session_parameters(session.parameters.parameters)
            .reference_slots(&reference_slots);

        if let Some(next) = begin.p_next {
            info = info.push_next(next);
        }

        unsafe {
            self.device()
                .video_queue_ext
                .cmd_begin_video_coding_khr(self.command_buffer, &info)
        };

        if let Some(reset) = &begin.reset {
            unsafe {
                self.device()
                    .video_queue_ext
                    .cmd_control_video_coding_khr(self.command_buffer, reset)
            };

            self.step.session.as_mut().unwrap().resets = true;
        }

        let result = body(&mut CodingScope { recorder: self });

        unsafe {
            self.device().video_queue_ext.cmd_end_video_coding_khr(
                self.command_buffer,
                &vk::VideoEndCodingInfoKHR::default(),
            );
        }

        result
    }

    fn check_session_token(&self, session: &SessionToken) -> Result<(), TaskError> {
        if session.task != self.task || session.step != self.step.id {
            return Err(TaskError::ForeignSessionToken);
        }

        Ok(())
    }

    fn reference_slots<'b>(
        &self,
        pictures: &'b [(i32, vk::VideoPictureResourceInfoKHR<'b>)],
    ) -> Vec<vk::VideoReferenceSlotInfoKHR<'b>> {
        pictures
            .iter()
            .map(|(slot, resource_info)| {
                vk::VideoReferenceSlotInfoKHR::default()
                    .slot_index(*slot)
                    .picture_resource(resource_info)
            })
            .collect()
    }

    fn picture_resource_infos(
        &self,
        order: Option<&[u32]>,
    ) -> Result<Vec<(i32, vk::VideoPictureResourceInfoKHR<'static>)>, TaskError> {
        let mut result = Vec::with_capacity(self.step.binds.len());
        for bind in &self.step.binds {
            let slot_index = if bind.active { bind.slot as i32 } else { -1 };

            let picture_resource_info = bind.picture.picture_resource();

            result.push((bind.slot, slot_index, picture_resource_info));
        }

        if let Some(order) = order {
            for (i, e) in order.iter().enumerate() {
                if (&order[i + 1..]).contains(e) {
                    return Err(TaskError::OrderSlotDuplicate { slot: *e });
                }
            }
            let mut sorted_result = Vec::with_capacity(order.len());
            for &slot in order {
                let Some(bind) = result.iter().find(|(a, _, _)| *a == slot) else {
                    return Err(TaskError::OrderSlotNotBound { slot });
                };

                sorted_result.push(*bind);
            }

            for (slot, _, _) in &result {
                if !order.contains(slot) {
                    return Err(TaskError::OrderSlotMissing { slot: *slot });
                }
            }

            result = sorted_result;
        } else {
            result.sort_unstable_by_key(|(i, _, _)| *i)
        }

        Ok(result.into_iter().map(|(_, i, e)| (i, e)).collect())
    }
}

impl CodingScope<'_, '_> {
    pub(crate) fn command_buffer(&self) -> vk::CommandBuffer {
        self.recorder.command_buffer()
    }

    pub(crate) fn device(&self) -> &Device {
        self.recorder.device()
    }

    pub(crate) fn reference(
        &self,
        picture: &Picture,
    ) -> Result<vk::VideoPictureResourceInfoKHR<'static>, TaskError> {
        self.dpb_picture(picture, Direction::Read)
    }

    pub(crate) fn setup(
        &self,
        picture: &Picture,
    ) -> Result<vk::VideoPictureResourceInfoKHR<'static>, TaskError> {
        self.dpb_picture(picture, Direction::Write)
    }

    fn dpb_picture(
        &self,
        picture: &Picture,
        direction: Direction,
    ) -> Result<vk::VideoPictureResourceInfoKHR<'static>, TaskError> {
        let key = picture.subresource_key();
        for access in &self.recorder.step.accesses {
            let suitable = access.usage.is_dpb() && access.direction == direction;

            if access.resource.key() == Some(key) && suitable {
                return Ok(picture.picture_resource());
            }
        }

        Err(TaskError::UndeclaredInStep)
    }

    pub(crate) fn picture_resource(
        &self,
        picture: &Picture,
    ) -> Result<vk::VideoPictureResourceInfoKHR<'static>, TaskError> {
        let key = picture.subresource_key();
        for access in &self.recorder.step.accesses {
            let suitable_for_decode = matches!(access.usage,  Use::DecodeDpbOutput | Use::DecodeDst)
                && access.direction == Direction::Write;
            let suitable_for_encode =
                access.usage == Use::EncodeSrc && access.direction == Direction::Read;

            if access.resource.key() == Some(key) && (suitable_for_decode || suitable_for_encode) {
                return Ok(picture.picture_resource());
            }
        }

        Err(TaskError::UndeclaredInStep)
    }

    pub(crate) fn decode(&mut self, info: &vk::VideoDecodeInfoKHR<'_>) -> Result<(), TaskError> {
        unsafe {
            self.device()
                .video_decode_queue_ext
                .cmd_decode_video_khr(self.command_buffer(), info);
        }
        Ok(())
    }

    pub(crate) fn encode(&mut self, info: &vk::VideoEncodeInfoKHR<'_>) -> Result<(), TaskError> {
        unsafe {
            self.device()
                .video_encode_queue_ext
                .cmd_encode_video_khr(self.command_buffer(), info);
        }

        Ok(())
    }
}
