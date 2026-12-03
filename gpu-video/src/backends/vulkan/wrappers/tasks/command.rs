use std::sync::{Arc, Mutex, PoisonError};

use ash::vk;

use crate::backends::vulkan::wrappers::Device;

use super::TaskError;

// TODO: isn't here a second command buffer pool somewhere
pub(crate) struct CommandBufferPool(Mutex<CommandBufferPoolInner>);

struct CommandBufferPoolInner {
    command_pool: vk::CommandPool,
    free: Vec<vk::CommandBuffer>,
    device: Arc<Device>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReleasedState {
    Executable,
    Invalid,
}

impl CommandBufferPool {
    pub(crate) fn new(device: Arc<Device>, family_index: u32) -> Result<Self, TaskError> {
        let create_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let command_pool = unsafe { device.create_command_pool(&create_info, None)? };

        Ok(Self(Mutex::new(CommandBufferPoolInner {
            command_pool,
            free: Vec::new(),
            device,
        })))
    }

    pub(crate) fn begin(&self) -> Result<vk::CommandBuffer, TaskError> {
        let mut pool = self.lock();
        let cmd = match pool.free.pop() {
            Some(cmd) => cmd,
            None => {
                let alloc_info = vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool.command_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1);
                unsafe { pool.device.allocate_command_buffers(&alloc_info)?[0] }
            }
        };

        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        unsafe { pool.device.begin_command_buffer(cmd, &begin_info)? };

        Ok(cmd)
    }

    pub(crate) fn release(&self, command_buffer: vk::CommandBuffer, state: ReleasedState) {
        let mut pool = self.lock();
        pool.free.push(command_buffer);
    }

    pub(super) fn recording(self: &Arc<Self>) -> Result<RecordingGuard, TaskError> {
        todo!()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CommandBufferPoolInner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for CommandBufferPool {
    fn drop(&mut self) {
        todo!()
    }
}

pub(crate) struct RecordingGuard {
    pool: Arc<CommandBufferPool>,
    command_buffer: vk::CommandBuffer,
    finished: bool,
}

impl RecordingGuard {
    pub(super) fn command_buffer(&self) -> vk::CommandBuffer {
        todo!()
    }

    pub(super) fn end(self) -> Result<vk::CommandBuffer, TaskError> {
        todo!()
    }
}

impl Drop for RecordingGuard {
    fn drop(&mut self) {
        todo!()
    }
}
