use std::sync::{Arc, Mutex, PoisonError};

use ash::vk;

use crate::backends::vulkan::wrappers::Device;

use super::TaskError;

pub(crate) struct CommandBufferPool(Mutex<CommandBufferPoolInner>);

struct CommandBufferPoolInner {
    command_pool: vk::CommandPool,
    free: Vec<vk::CommandBuffer>,
    device: Arc<Device>,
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

    pub(super) fn release(&self, command_buffer: vk::CommandBuffer) {
        let mut pool = self.lock();
        pool.free.push(command_buffer);
    }

    pub(super) fn begin_buffer(self: &Arc<Self>) -> Result<OpenCommandBuffer, TaskError> {
        let (command_buffer, device) = {
            let mut pool = self.lock();
            let buffer = match pool.free.pop() {
                Some(buffer) => buffer,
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
            unsafe { pool.device.begin_command_buffer(buffer, &begin_info)? };

            (buffer, pool.device.clone())
        };

        Ok(OpenCommandBuffer {
            pool: self.clone(),
            command_buffer,
            finished: false,
            device,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CommandBufferPoolInner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for CommandBufferPool {
    fn drop(&mut self) {
        let pool = self.lock();
        unsafe { pool.device.destroy_command_pool(pool.command_pool, None) };
    }
}

pub(crate) struct OpenCommandBuffer {
    pool: Arc<CommandBufferPool>,
    command_buffer: vk::CommandBuffer,
    finished: bool,
    device: Arc<Device>,
}

impl OpenCommandBuffer {
    pub(super) fn command_buffer(&self) -> vk::CommandBuffer {
        self.command_buffer
    }

    pub(super) fn end(mut self) -> Result<RecordedCommandBuffer, TaskError> {
        unsafe { self.device.end_command_buffer(self.command_buffer)? };
        self.finished = true;
        Ok(RecordedCommandBuffer {
            pool: self.pool.clone(),
            command_buffer: self.command_buffer,
        })
    }
}

impl Drop for OpenCommandBuffer {
    fn drop(&mut self) {
        if self.finished {
            return;
        }

        let result = unsafe {
            self.device
                .reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
        };
        if let Err(err) = result {
            tracing::error!("Failed to reset the command buffer: {err:?}");
        }

        self.pool.release(self.command_buffer);
    }
}

pub(crate) struct RecordedCommandBuffer {
    pool: Arc<CommandBufferPool>,
    command_buffer: vk::CommandBuffer,
}

impl RecordedCommandBuffer {
    pub(super) fn command_buffer(&self) -> vk::CommandBuffer {
        self.command_buffer
    }
}

impl Drop for RecordedCommandBuffer {
    fn drop(&mut self) {
        self.pool.release(self.command_buffer);
    }
}
