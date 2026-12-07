use std::{any::Any, sync::Arc, time::Duration};

use ash::vk;

use crate::backends::vulkan::wrappers::{Device, ResultQueryData};

use super::{BufferRange, CommandBufferPool, HostRead, QueryRef, TaskError, TaskId, Timeline};

#[cfg(feature = "wgpu")]
use crate::backends::vulkan::wrappers::Image;

pub(crate) type Outcome<'a> = Result<&'a TaskResults, ExecError>;

#[derive(Clone, Copy, Debug)]
pub(crate) enum ExecError {
    PartialSubmit,
    DeviceLost,
    CallbackPanicked,
}

#[derive(Clone)]
pub(crate) struct Completion {
    pub(super) task: TaskId,
    pub(super) waits: Vec<(Arc<Timeline>, u64)>,
    pub(super) device: Arc<Device>,
}

impl Completion {
    pub(crate) fn is_complete(&self) -> Result<bool, TaskError> {
        for (timeline, waits_for) in self.waits.iter() {
            if timeline.completed() < *waits_for {
                if timeline.refresh()? < *waits_for {
                    return Ok(false);
                }
            }
        }

        Ok(true)
    }

    pub(crate) fn wait(&self, timeout: Duration) -> Result<(), TaskError> {
        if self.waits.is_empty() {
            return Ok(());
        }

        let (semaphores, values): (Vec<_>, Vec<_>) =
            self.waits.iter().map(|(t, v)| (t.raw(), *v)).unzip();

        unsafe {
            self.device
                .wait_semaphores(
                    &vk::SemaphoreWaitInfo::default()
                        .semaphores(&semaphores)
                        .values(&values),
                    u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX),
                )
                .map_err(TaskError::from)
        }
    }
}

pub(crate) struct TaskResults {
    pub(super) task: TaskId,
    pub(super) command_buffers: Vec<(Arc<CommandBufferPool>, vk::CommandBuffer)>,
    pub(super) timelines: Vec<Arc<Timeline>>,
    pub(super) declared: Vec<Box<dyn Any + Send + Sync>>,
    pub(super) keep_alive: Vec<Box<dyn Any + Send>>,
}

impl TaskResults {
    pub(crate) fn read(&self, read: &HostRead<BufferRange>) -> Result<Vec<u8>, TaskError> {
        self.read_at(read, 0, read.produced.resource().size as usize)
    }

    pub(crate) fn read_at(
        &self,
        read: &HostRead<BufferRange>,
        offset: usize,
        len: usize,
    ) -> Result<Vec<u8>, TaskError> {
        self.check_declared_task(read.produced.task)?;

        let range = read.produced.resource();
        if offset + len > range.size as usize {
            return Err(TaskError::BufferRangeOutOfBounds {
                offset: offset as u64,
                range_size: len as u64,
                buffer_size: range.size,
            });
        }

        let data = unsafe {
            range
                .buffer
                .download_data_from_buffer_at(range.offset as usize + offset, len)?
        };

        Ok(data)
    }

    pub(crate) fn query<T: ResultQueryData + Send + Sync + 'static>(
        &self,
        read: &HostRead<QueryRef<T>>,
    ) -> Result<T, TaskError> {
        self.check_declared_task(read.produced.task)?;
        let result = read.produced.resource().query.get_result_blocking()?;
        Ok(result)
    }

    pub(crate) fn query_status(
        &self,
        read: &HostRead<QueryRef<vk::QueryResultStatusKHR>>,
    ) -> Result<(), TaskError> {
        self.check_declared_task(read.produced.task)?;
        read.produced.resource().query.check_results_blocking()?;
        Ok(())
    }

    fn check_declared_task(&self, task: TaskId) -> Result<(), TaskError> {
        if self.task != task {
            return Err(TaskError::UndeclaredHostRead);
        }
        Ok(())
    }
}

// TODO: maybe make each command pool responsible for itself
impl Drop for TaskResults {
    fn drop(&mut self) {
        for (pool, buffer) in self.command_buffers.iter() {
            pool.release(*buffer);
        }
        self.declared.clear();
        self.keep_alive.clear();
        self.timelines.clear();
    }
}

#[cfg(feature = "wgpu")]
pub(crate) struct ExportedImage {
    pub(super) task: TaskId,
    pub(crate) image: Arc<Image>,
    pub(crate) usage: wgpu::TextureUses,
    pub(crate) format: wgpu::TextureFormat,
    pub(super) keep: (Arc<Timeline>, Arc<Image>),
}

#[cfg(feature = "wgpu")]
impl ExportedImage {
    pub(crate) fn into_texture(
        self,
        submitted: &Completion,
        wgpu_device: &wgpu::Device,
        label: &str,
        usage: wgpu::TextureUsages,
    ) -> Result<wgpu::Texture, TaskError> {
        use wgpu::hal::vulkan::{Api as VkApi, TextureMemory, conv::map_vk_image_usage};

        if self.task != submitted.task {
            return Err(TaskError::WrongTask);
        }

        let hal_device = unsafe { wgpu_device.as_hal::<VkApi>().unwrap() };

        let size = wgpu::Extent3d {
            width: self.image.extent.width,
            height: self.image.extent.height,
            depth_or_array_layers: self.image.extent.depth,
        };
        let hal_texture = unsafe {
            hal_device.texture_from_raw(
                self.image.image,
                &wgpu::hal::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.format,
                    usage: map_vk_image_usage(self.image.usage()),
                    memory_flags: wgpu::hal::MemoryFlags::empty(),
                    view_formats: Vec::new(),
                },
                Some(Box::new(|| {
                    drop(self.keep);
                })),
                TextureMemory::External,
            )
        };
        let texture = unsafe {
            wgpu_device.create_texture_from_hal::<VkApi>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.format,
                    usage,
                    view_formats: &[],
                },
                self.usage,
            )
        };

        Ok(texture)
    }
}
