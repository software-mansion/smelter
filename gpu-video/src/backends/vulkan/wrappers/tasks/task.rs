use std::{
    any::Any,
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use crate::backends::vulkan::wrappers::VideoSession;

use super::{
    AccessSource, DeclaredResource, ExecutionContextShared, Executor, HostRead, HostReadable,
    Input, Outcome, Produced, QueueBinding, Resource, SessionToken, Step, StepBuilder, StepId,
    SubresourceKey, TaskError, TaskId,
};

#[cfg(feature = "wgpu")]
use super::{ExportedImage, ImageLayer, Timeline, WgpuBinding};

pub(crate) type CompletionCallback = Box<dyn FnOnce(Outcome<'_>) + Send>;

pub(crate) struct Task {
    pub(super) id: TaskId,
    pub(super) executor: Arc<Executor>,
    pub(super) context: Arc<ExecutionContextShared>,
    pub(super) steps: Vec<Step>,
    pub(super) unfinished: Option<&'static str>,
    pub(super) sessions: Vec<(Arc<VideoSession>, SessionStatus)>,
    pub(super) host_reads: Vec<HostReadDecl>,
    #[cfg(feature = "wgpu")]
    pub(super) exports: Vec<ExportDecl>,
    #[cfg(feature = "wgpu")]
    pub(super) import: Option<ImportDecl>,
    pub(super) keep_alive: Vec<Box<dyn Any + Send>>,
    pub(super) on_complete: Option<CompletionCallback>,
    pub(super) write_versions: HashMap<SubresourceKey, (StepId, u32)>,
    pub(super) submitted: bool,
    pub(super) next_step: u32,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.context.open.store(false, Ordering::Relaxed);
        if !self.submitted {
            self.poison_unsubmitted_sessions();
        }
        self.release_open_sessions();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionStatus {
    Declared,
    Submitted,
}

pub(crate) struct HostReadDecl {
    pub(super) step: StepId,
    pub(super) version: u32,
    pub(super) resource: DeclaredResource,
}

#[cfg(feature = "wgpu")]
pub(crate) struct ExportDecl {
    pub(super) step: StepId,
    pub(super) image: ImageLayer,
    pub(super) queue: wgpu::Queue,
    pub(super) usage: wgpu::TextureUses,
    pub(super) format: wgpu::TextureFormat,
}

#[cfg(feature = "wgpu")]
pub(crate) struct ImportDecl {
    pub(super) step: StepId,
    pub(super) image: ImageLayer,
    pub(super) texture: wgpu::Texture,
    pub(super) timeline: Arc<Timeline>,
    pub(super) probe: wgpu::Buffer,
    pub(super) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    pub(super) committed: bool,
}

impl Task {
    pub(super) fn new(executor: Arc<Executor>, context: Arc<ExecutionContextShared>) -> Self {
        Self {
            id: TaskId::next(),
            executor,
            context,
            steps: Vec::new(),
            unfinished: None,
            sessions: Vec::new(),
            host_reads: Vec::new(),
            #[cfg(feature = "wgpu")]
            exports: Vec::new(),
            #[cfg(feature = "wgpu")]
            import: None,
            keep_alive: Vec::new(),
            on_complete: None,
            write_versions: Default::default(),
            submitted: false,
            next_step: 0,
        }
    }

    pub(crate) fn step<'g>(
        &'g mut self,
        queue: &QueueBinding,
        label: &'static str,
    ) -> StepBuilder<'g> {
        let id = self.allocate_step_id();

        StepBuilder {
            task: self,
            step: Some(Step {
                id,
                label,
                queue: queue.step_queue(),
                accesses: Vec::new(),
                binds: Vec::new(),
                queries: None,
                session: None,
                after: Vec::new(),
                body: None,
                keep_alive: Vec::new(),
                submitted: false,
                on_abandon: Vec::new(),
            }),
        }
    }

    pub(crate) fn host_read<R: HostReadable>(
        &mut self,
        produced: &Produced<R>,
    ) -> Result<HostRead<R>, TaskError> {
        todo!()
    }

    pub(crate) fn keep_alive<T: Send + 'static>(&mut self, object: T) {
        todo!()
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn export_to_wgpu(
        &mut self,
        image: &Produced<ImageLayer>,
        wgpu_queue: &wgpu::Queue,
        usage: wgpu::TextureUses,
        format: wgpu::TextureFormat,
    ) -> Result<ExportedImage, TaskError> {
        todo!()
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn import_from_wgpu(
        &mut self,
        image: ImageLayer,
        texture: &wgpu::Texture,
        binding: &WgpuBinding,
    ) -> Result<Produced<ImageLayer>, TaskError> {
        todo!()
    }

    pub(crate) fn on_complete(
        &mut self,
        f: impl FnOnce(Outcome<'_>) + Send + 'static,
    ) -> Result<(), TaskError> {
        todo!()
    }

    pub(super) fn allocate_step_id(&mut self) -> StepId {
        let result = StepId(self.next_step);
        self.next_step += 1;
        result
    }

    pub(super) fn register_session(
        &mut self,
        step: StepId,
        session: &Arc<VideoSession>,
    ) -> Result<SessionToken, TaskError> {
        session.claim_for_task(self.id)?;

        if !self.sessions.iter().any(|(s, _)| Arc::ptr_eq(s, session)) {
            self.sessions
                .push((session.clone(), SessionStatus::Declared));
        }

        Ok(SessionToken {
            task: self.id,
            step,
            needs_reset: session.is_poisoned(),
        })
    }

    pub(super) fn bump_write_version(&mut self, keys: &[SubresourceKey], step: StepId) -> u32 {
        let max_val = keys
            .iter()
            .filter_map(|k| self.write_versions.get(k))
            .map(|(_, v)| *v)
            .max()
            .unwrap_or(0);

        let new_val = max_val + 1;

        for key in keys {
            self.write_versions.insert(*key, (step, new_val));
        }

        new_val
    }

    pub(super) fn check_input<R: Resource>(
        &self,
        input: &Input<R>,
    ) -> Result<AccessSource, TaskError> {
        match input {
            Input::Current(current) => {
                let key = current.subresource_key();
                if let Some((_, version)) = self.write_versions.get(&key) {
                    Err(TaskError::UseProducedToken { latest: *version })
                } else {
                    Ok(AccessSource::Current)
                }
            }
            Input::Produced(produced) => {
                if produced.task != self.id {
                    return Err(TaskError::ForeignToken);
                }

                let key = produced.resource.subresource_key();
                let Some((step, version)) = self.write_versions.get(&key) else {
                    return Err(TaskError::UnknownStep);
                };

                if !self.steps.iter().any(|s| s.id == produced.step) {
                    return Err(TaskError::UnknownStep);
                }

                if *version != produced.version {
                    return Err(TaskError::StaleVersion {
                        token: produced.version,
                        latest: *version,
                    });
                }

                Ok(AccessSource::Produced {
                    task: self.id,
                    step: produced.step,
                    version: produced.version,
                })
            }
        }
    }

    pub(super) fn push_step(&mut self, step: Step) -> StepId {
        let id = step.id;
        self.steps.push(step);
        id
    }

    pub(super) fn poison_unsubmitted_sessions(&mut self) {
        todo!()
    }

    pub(super) fn release_open_sessions(&self) {
        todo!()
    }
}
