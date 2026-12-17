use std::{
    collections::HashMap,
    sync::{Arc, MutexGuard},
};

use ash::vk;

use crate::backends::vulkan::wrappers::{Buffer, Device, Image, tasks::DeclaredResource};

use super::{
    Access, AccessRecord, HostReadDecl, Step, SubresourceKey, SubresourceState, Task, TaskError,
    Timeline,
};

pub(super) struct TaskResources {
    images: Vec<Arc<Image>>,
    buffers: Vec<Arc<Buffer>>,
}

impl TaskResources {
    pub(super) fn collect(task: &Task) -> Self {
        let mut images = Vec::new();
        let mut buffers = Vec::new();
        for step in task.steps.iter() {
            for access in step.accesses.iter() {
                match &access.resource {
                    DeclaredResource::Image { range, .. } => images.push(range.image.clone()),
                    DeclaredResource::Buffer(buffer_range) => {
                        buffers.push(buffer_range.buffer.clone())
                    }
                    DeclaredResource::Query { .. } => {}
                }
            }
            for picture in step.binds.iter() {
                images.push(picture.layer.image.clone());
            }
        }

        images.sort_by_key(|img| img.image);
        images.dedup_by_key(|img| img.image);
        buffers.sort_by_key(|buf| buf.buffer);
        buffers.dedup_by_key(|buf| buf.buffer);

        Self { images, buffers }
    }

    pub(super) fn lock(&self) -> LockedStates<'_> {
        let images = self
            .images
            .iter()
            .map(|img| (img.image, img.state().lock()))
            .collect();
        let buffers = self
            .buffers
            .iter()
            .map(|buf| (buf.buffer, buf.state().lock()))
            .collect();

        LockedStates { images, buffers }
    }
}

pub(super) struct LockedStates<'a> {
    images: HashMap<vk::Image, MutexGuard<'a, Box<[SubresourceState]>>>,
    buffers: HashMap<vk::Buffer, MutexGuard<'a, Box<[SubresourceState]>>>,
}

impl LockedStates<'_> {
    pub(super) fn state(&self, key: SubresourceKey) -> Option<&SubresourceState> {
        match key {
            SubresourceKey::ImageLayer { image, layer } => {
                self.images.get(&image)?.get(layer as usize)
            }
            SubresourceKey::Buffer(buffer) => self.buffers.get(&buffer)?.first(),
            SubresourceKey::Query { .. } => None,
        }
    }

    pub(super) fn state_mut(&mut self, key: SubresourceKey) -> Option<&mut SubresourceState> {
        match key {
            SubresourceKey::ImageLayer { image, layer } => {
                self.images.get_mut(&image)?.get_mut(layer as usize)
            }
            SubresourceKey::Buffer(buffer) => self.buffers.get_mut(&buffer)?.first_mut(),
            SubresourceKey::Query { .. } => None,
        }
    }
}

struct Snapshot {
    states: HashMap<SubresourceKey, SubresourceState>,
}

impl Snapshot {
    fn capture(task: &Task, locked: &LockedStates<'_>) -> Self {
        let mut states = HashMap::new();
        for step in task.steps.iter() {
            for access in step.accesses.iter() {
                let Some(key) = access.resource.key() else {
                    continue;
                };
                if states.contains_key(&key) {
                    continue;
                }
                let Some(state) = locked.state(key) else {
                    continue;
                };
                states.insert(key, state.clone());
            }
        }

        Self { states }
    }

    fn apply_commit(&mut self, step: &Step, value: u64) {
        todo!()
    }
}

// TODO: change the name
pub(super) struct DerivedStep {
    pub(super) image_barriers: Vec<vk::ImageMemoryBarrier2<'static>>,
    pub(super) host_read_barriers: Vec<vk::BufferMemoryBarrier2<'static>>,
    pub(super) waits: Vec<(Arc<Timeline>, u64)>,
}

pub(super) fn dry_run(task: &Task, locked: &LockedStates<'_>) -> Result<(), TaskError> {
    let snapshot = Snapshot::capture(task, locked);
    todo!()
}

fn check_ownership(
    state: &SubresourceState,
    access: &Access,
    family: u32,
) -> Result<(), TaskError> {
    todo!()
}

fn check_initialized(state: &SubresourceState, access: &Access) -> Result<(), TaskError> {
    todo!()
}

fn check_host_reads(task: &Task) -> Result<(), TaskError> {
    todo!()
}

pub(super) fn derive_step(
    step: &Step,
    host_reads: &[HostReadDecl],
    locked: &LockedStates<'_>,
) -> DerivedStep {
    todo!()
}

fn needs(state: &SubresourceState, access: &Access) -> Vec<AccessRecord> {
    todo!()
}

fn barrier_masks(
    needs: &[AccessRecord],
    timeline: &Arc<Timeline>,
) -> (vk::PipelineStageFlags2, vk::AccessFlags2) {
    todo!()
}

fn merge_layer_runs(
    barriers: Vec<vk::ImageMemoryBarrier2<'static>>,
) -> Vec<vk::ImageMemoryBarrier2<'static>> {
    todo!()
}

fn merge_waits(waits: Vec<(Arc<Timeline>, u64)>) -> Vec<(Arc<Timeline>, u64)> {
    todo!()
}

pub(super) fn record_prologue(
    device: &Device,
    command_buffer: vk::CommandBuffer,
    step: &Step,
    derived: &DerivedStep,
) -> Result<(), TaskError> {
    todo!()
}

pub(super) fn record_epilogue(
    device: &Device,
    command_buffer: vk::CommandBuffer,
    derived: &DerivedStep,
) -> Result<(), TaskError> {
    todo!()
}

pub(super) fn submit_step(
    device: &Device,
    step: &Step,
    derived: &DerivedStep,
    prologue: vk::CommandBuffer,
    epilogue: Option<vk::CommandBuffer>,
) -> Result<u64, TaskError> {
    todo!()
}

pub(super) fn commit(step: &Step, value: u64, locked: &mut LockedStates<'_>) {
    todo!()
}
