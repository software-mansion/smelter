use std::{
    collections::HashMap,
    sync::{Arc, MutexGuard},
};

use ash::vk;

use crate::backends::vulkan::wrappers::{Device, tasks::DeclaredResource};

use super::{
    Access, AccessRecord, HostReadDecl, Step, SubresourceKey, SubresourceState, Task, TaskError,
    Timeline,
};

pub(super) struct Snapshot<'a> {
    locks: Vec<MutexGuard<'a, Box<[SubresourceState]>>>,
    pub(super) states: HashMap<SubresourceKey, SubresourceState>,
}

impl<'a> Snapshot<'a> {
    pub(super) fn capture(task: &'a Task) -> Self {
        let mut images = Vec::new();
        let mut buffers = Vec::new();
        for step in task.steps.iter() {
            for access in step.accesses.iter() {
                match &access.resource {
                    DeclaredResource::Image { range, .. } => images.push(&range.image),
                    DeclaredResource::Buffer(buffer_range) => buffers.push(buffer_range),
                    DeclaredResource::Query { .. } => {}
                }
            }
        }

        images.sort_by(|img1, img2| img1.image.cmp(&img2.image));
        images.dedup_by_key(|img| img.image);
        buffers.sort_by(|buf1, buf2| buf1.buffer.buffer.cmp(&buf2.buffer.buffer));
        buffers.dedup_by_key(|buf| buf.buffer.buffer);

        let image_guards = images
            .iter()
            .map(|img| (img.key(), img.state().lock()))
            .collect::<HashMap<_, _>>();
        let buffer_guards = buffers
            .iter()
            .map(|buf| (buf.key(), buf.buffer.state().lock()))
            .collect::<HashMap<_, _>>();

        let mut states = HashMap::new();
        for step in task.steps.iter() {
            for access in step.accesses.iter() {
                let Some(key) = access.resource.key() else {
                    continue;
                };
                if states.contains_key(&key) {
                    continue;
                }

                let state = match &access.resource {
                    DeclaredResource::Image { range, .. } => {
                        image_guards[&range.image.key()][range.layer as usize].clone()
                    }
                    DeclaredResource::Buffer(buffer_range) => {
                        buffer_guards[&buffer_range.key()][0].clone()
                    }
                    DeclaredResource::Query { .. } => continue,
                };
                states.insert(key, state);
            }
        }

        let locks = image_guards
            .into_values()
            .chain(buffer_guards.into_values())
            .collect();
        Self { locks, states }
    }

    pub(super) fn apply_commit(&mut self, step: &Step, value: u64) {
        todo!()
    }
}

// TODO: change the name
pub(super) struct DerivedStep {
    pub(super) image_barriers: Vec<vk::ImageMemoryBarrier2<'static>>,
    pub(super) host_read_barriers: Vec<vk::BufferMemoryBarrier2<'static>>,
    pub(super) waits: Vec<(Arc<Timeline>, u64)>,
}

pub(super) fn dry_run(task: &Task) -> Result<(), TaskError> {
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

pub(super) fn derive_step(step: &Step, host_reads: &[HostReadDecl]) -> DerivedStep {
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

pub(super) fn commit(step: &Step, value: u64) {
    todo!()
}
