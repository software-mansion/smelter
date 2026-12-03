use std::{
    any::Any,
    sync::{Arc, atomic::AtomicBool},
};

use ash::vk;

use crate::backends::vulkan::wrappers::{
    ResultQuery, ResultQueryData, VideoSession, VideoSessionParameters, tasks::SubresourceKey,
};

use super::{
    BufferRange, CommandBufferPool, ImageLayer, Input, Picture, Produced, QueryRef, Queue,
    QueueBinding, Recorder, Resource, Role, SessionToken, StepId, Task, TaskError, TaskId,
    Timeline, Use, ViewRef,
};

pub(crate) struct StepQueue {
    pub(super) role: Role,
    pub(super) queue: Arc<Queue>,
    pub(super) timeline: Arc<Timeline>,
    pub(super) pool: Arc<CommandBufferPool>,
}

impl QueueBinding {
    pub(super) fn step_queue(&self) -> StepQueue {
        StepQueue {
            role: self.role,
            queue: self.queue.clone(),
            timeline: self.timeline.clone(),
            pool: self.pool.clone(),
        }
    }
}

pub(crate) struct Step {
    pub(super) id: StepId,
    pub(super) label: &'static str,
    pub(super) queue: StepQueue,
    pub(super) accesses: Vec<Access>,
    pub(super) binds: Vec<DeclaredBind>,
    pub(super) queries: Option<DeclaredQuery>,
    pub(super) session: Option<DeclaredSession>,
    pub(super) after: Vec<StepId>,
    pub(super) body: Option<vk::CommandBuffer>,
    pub(super) keep_alive: Vec<Box<dyn Any + Send>>,
    pub(super) on_abandon: Vec<Arc<AtomicBool>>,
    pub(super) submitted: bool,
}

impl Drop for Step {
    fn drop(&mut self) {
        if !self.submitted {
            for flag in &self.on_abandon {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
}

pub(crate) struct DeclaredSession {
    pub(super) session: Arc<VideoSession>,
    pub(super) parameters: Arc<VideoSessionParameters>,
    pub(super) resets: bool,
    pub(super) needs_reset: bool,
}

pub(crate) struct Access {
    pub(super) resource: DeclaredResource,
    pub(super) usage: Use,
    pub(super) direction: Direction,
    pub(super) source: AccessSource,
}

#[derive(Clone)]
pub(crate) enum DeclaredResource {
    Image {
        range: ImageLayer,
        view: Option<ViewRef>,
    },
    Buffer(BufferRange),
    Query {
        pool: vk::QueryPool,
        index: u32,
        owner: Arc<dyn Any + Send + Sync>,
    },
}

impl DeclaredResource {
    pub(super) fn key(&self) -> Option<SubresourceKey> {
        match self {
            DeclaredResource::Image { range, .. } => Some(range.subresource_key()),
            DeclaredResource::Buffer(buffer_range) => Some(buffer_range.subresource_key()),
            DeclaredResource::Query { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Read,
    Write,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccessSource {
    Current,
    Produced {
        task: TaskId,
        step: StepId,
        version: u32,
    },
}

pub(crate) struct DeclaredQuery {
    pub(super) pool: vk::QueryPool,
    pub(super) index: u32,
    pub(super) owner: Arc<dyn Any + Send + Sync>,
}

pub(crate) struct DeclaredBind {
    pub(super) picture: Picture,
    pub(super) slot: u32,
}

#[must_use = "a step that is not finished poisons its task"]
pub(crate) struct StepBuilder<'g> {
    pub(super) task: &'g mut Task,
    pub(super) step: Option<Step>,
}

impl<'g> StepBuilder<'g> {
    pub(crate) fn reads<R: Resource>(
        &mut self,
        input: impl Into<Input<R>>,
        usage: Use,
    ) -> Result<&mut Self, TaskError> {
        self.declare(input.into(), usage, Direction::Read)?;
        Ok(self)
    }

    pub(crate) fn writes<R: Resource>(
        &mut self,
        input: impl Into<Input<R>>,
        usage: Use,
    ) -> Result<Produced<R>, TaskError> {
        let input = input.into();
        let resource = input.resource().clone();
        let source = self.declare(input, usage, Direction::Write)?;
        let id = self.step_mut().id;
        let version = self
            .task
            .bump_write_version(&[resource.subresource_key()], id);

        Ok(Produced {
            task: self.task.id,
            version,
            resource,
            step: id,
        })
    }

    pub(crate) fn binds(&mut self, picture: Picture, slot: u32) -> Result<&mut Self, TaskError> {
        if self.step_ref().body.is_some() {
            return Err(TaskError::BindAfterRecord);
        }

        for existing_bind in &self.step_ref().binds {
            if existing_bind.slot == slot
                && existing_bind.picture.subresource_key() != picture.subresource_key()
            {
                return Err(TaskError::SlotAlreadyBound { slot });
            }

            if existing_bind.picture.subresource_key() == picture.subresource_key() {
                if existing_bind.slot == slot {
                    if existing_bind.picture.view.view != picture.view.view
                        || existing_bind.picture.view.coded_extent != picture.view.coded_extent
                    {
                        return Err(TaskError::ConflictingView);
                    } else {
                        return Ok(self);
                    }
                } else {
                    return Err(TaskError::BindOnePictureToMultipleSlots {
                        first: existing_bind.slot,
                        second: slot,
                    });
                }
            }
        }

        self.step_mut().binds.push(DeclaredBind { picture, slot });
        Ok(self)
    }

    pub(crate) fn query<T: ResultQueryData + Send + Sync + 'static>(
        &mut self,
        query: &Arc<ResultQuery<T>>,
    ) -> Result<Produced<QueryRef<T>>, TaskError> {
        let step = self.step_mut();
        if step.queries.is_some() {
            return Err(TaskError::QueryAlreadySet);
        }

        let (pool, index) = query.pool_and_index();
        step.queries = Some(DeclaredQuery {
            pool,
            index,
            owner: query.clone(),
        });

        let step = step.id;
        let query_ref = QueryRef {
            query: query.clone(),
        };

        let version = self.task.bump_write_version(&[query_ref.key()], step);

        Ok(Produced {
            step,
            task: self.task.id,
            version,
            resource: query_ref,
        })
    }

    pub(crate) fn uses_session(
        &mut self,
        session: &Arc<VideoSession>,
        parameters: &Arc<VideoSessionParameters>,
    ) -> Result<SessionToken, TaskError> {
        if self.step_ref().session.is_some() {
            return Err(TaskError::SessionAlreadySet);
        }

        let session_index = session.queue_family_index;
        let step_index = self.step_ref().queue.queue.family_index;
        if session_index != step_index {
            return Err(TaskError::SessionFamilyMismatch {
                session: session_index,
                step: step_index,
            });
        }

        let token = self.task.register_session(self.step_ref().id, session)?;

        self.step_mut().session = Some(DeclaredSession {
            session: session.clone(),
            parameters: parameters.clone(),
            resets: false,
            needs_reset: token.needs_reset,
        });

        Ok(token)
    }

    pub(crate) fn after(&mut self, step: StepId) -> &mut Self {
        self.step_mut().after.push(step);
        self
    }

    pub(crate) fn keep_alive<T: Send + 'static>(&mut self, object: T) -> &mut Self {
        self.step_mut().keep_alive.push(Box::new(object));
        self
    }

    pub(crate) fn on_abandon(&mut self, flag: Arc<AtomicBool>) -> &mut Self {
        self.step_mut().on_abandon.push(flag);
        self
    }

    pub(crate) fn record(
        &mut self,
        f: impl FnOnce(&mut Recorder<'_>) -> Result<(), TaskError>,
    ) -> Result<&mut Self, TaskError> {
        if self.step_ref().body.is_some() {
            return Err(TaskError::RecordAlreadySet);
        }

        let guard = self.step_ref().queue.pool.recording()?;
        let device = self.task.executor.device().clone();
        let mut recorder = Recorder::new(
            guard.command_buffer(),
            &device,
            self.task.id,
            self.step_mut(),
        );

        f(&mut recorder)?;
        self.step_mut().body = Some(guard.end()?);

        Ok(self)
    }

    pub(crate) fn finish(mut self) -> Result<StepId, TaskError> {
        self.check()?;
        self.merge_declarations()?;
        let step = self.step.take().expect("finished StepBuilder used");
        let id = self.task.push_step(step);
        Ok(id)
    }

    fn step_mut(&mut self) -> &mut Step {
        self.step.as_mut().expect("finished StepBuilder used")
    }

    fn step_ref(&self) -> &Step {
        self.step.as_ref().expect("finished StepBuilder used")
    }

    fn declare<R: Resource>(
        &mut self,
        input: Input<R>,
        usage: Use,
        direction: Direction,
    ) -> Result<AccessSource, TaskError> {
        let source = self.task.check_input(&input)?;
        self.step_mut().accesses.push(Access {
            resource: input.resource().declared(),
            usage,
            direction,
            source,
        });

        Ok(source)
    }

    fn check(&self) -> Result<(), TaskError> {
        self.check_directions()?;
        self.check_queue_flags()?;
        self.check_usage()?;
        self.check_sharing()?;
        self.check_wgpu_state()?;
        self.check_pictures()?;
        self.check_dpb_bound()?;
        Ok(())
    }

    fn check_directions(&self) -> Result<(), TaskError> {
        for access in &self.step_ref().accesses {
            let check = |write, label| {
                if access.usage.access_flags(write) == vk::AccessFlags2::NONE {
                    Err(TaskError::UseDirection {
                        usage: access.usage,
                        direction: label,
                    })
                } else {
                    Ok(())
                }
            };

            match access.direction {
                Direction::Read => {
                    check(false, "read")?;
                }
                Direction::Write => {
                    check(true, "write")?;
                }
                Direction::ReadWrite => {
                    check(false, "read")?;
                    check(true, "write")?;
                }
            }
        }

        Ok(())
    }

    fn check_queue_flags(&self) -> Result<(), TaskError> {
        let step = self.step_ref();
        for access in &step.accesses {
            let accepted = access.usage.accepted_queue_flags();
            let has = step.queue.queue.flags;
            if !has.intersects(accepted) {
                return Err(TaskError::StageNotSupportedOnQueue {
                    usage: access.usage,
                    role: step.queue.role,
                    accepted,
                    has,
                });
            }
        }

        Ok(())
    }

    fn check_usage(&self) -> Result<(), TaskError> {
        for access in &self.step_ref().accesses {
            let state = match &access.resource {
                DeclaredResource::Image { range, .. } => &range.image.state,
                DeclaredResource::Buffer(buffer_range) => &buffer_range.buffer.state,
                DeclaredResource::Query { .. } => continue,
            };

            let has = state.usage;
            let needed = access.usage.required_usage(has);

            if !has.contains(needed) {
                return Err(TaskError::UsageMissing {
                    usage: access.usage,
                    needed,
                    has,
                });
            }
        }

        Ok(())
    }

    fn check_sharing(&self) -> Result<(), TaskError> {
        let family = self.step_ref().queue.queue.family_index;
        for access in &self.step_ref().accesses {
            let (state, index) = match &access.resource {
                DeclaredResource::Image { range, .. } => (&range.image.state, range.layer),
                DeclaredResource::Buffer(buffer_range) => (&buffer_range.buffer.state, 0),
                DeclaredResource::Query { .. } => continue,
            };

            let owned_by_family = state.lock()[index as usize].owned_by_family;
            if !state.sharing.allows_family(family, owned_by_family) {
                return Err(TaskError::FamilyNotShared {
                    family,
                    sharing: state.sharing.clone(),
                });
            }
        }

        Ok(())
    }

    fn check_wgpu_state(&self) -> Result<(), TaskError> {
        for access in &self.step_ref().accesses {
            match &access.resource {
                DeclaredResource::Image { range, .. } => {
                    if range.image.state.lock()[range.layer as usize].exported {
                        return Err(TaskError::ImageExported);
                    }

                    if range.image.state.is_lent_to_wgpu() && access.source == AccessSource::Current
                    {
                        return Err(TaskError::ImageLentToWgpu);
                    }
                }
                _ => continue,
            }
        }

        Ok(())
    }

    fn check_pictures(&self) -> Result<(), TaskError> {
        for access in &self.step_ref().accesses {
            if access.usage.needs_picture()
                && matches!(access.resource, DeclaredResource::Image { view: None, .. })
            {
                return Err(TaskError::UseNeedsPicture {
                    usage: access.usage,
                });
            }
        }

        Ok(())
    }

    fn check_dpb_bound(&self) -> Result<(), TaskError> {
        for access in &self.step_ref().accesses {
            if access.usage.is_dpb() {
                let key = access.resource.key().unwrap();
                if !self
                    .step_ref()
                    .binds
                    .iter()
                    .any(|b| b.picture.subresource_key() == key)
                {
                    return Err(TaskError::DpbAccessNotBound {
                        usage: access.usage,
                    });
                }
            }
        }

        Ok(())
    }

    fn merge_declarations(&mut self) -> Result<(), TaskError> {
        self.merge_accesses()?;
        self.merge_binds()?;
        Ok(())
    }

    fn merge_accesses(&mut self) -> Result<(), TaskError> {
        let step = self.step_mut();
        let mut merged = Vec::new();
        for access in step.accesses.drain(..) {
            let key = match access.resource.key() {
                Some(key) => key,
                None => {
                    merged.push(access);
                    continue;
                }
            };

            let entry = merged.iter_mut().find(|a| a.resource.key() == Some(key));

            let Some(entry) = entry else {
                merged.push(access);
                continue;
            };
            debug_assert_eq!(entry.source, access.source);

            if entry.usage != access.usage {
                return Err(TaskError::ConflictingAccess {
                    first: entry.usage,
                    second: access.usage,
                });
            }

            let direction = if entry.direction == access.direction {
                entry.direction
            } else {
                Direction::ReadWrite
            };

            entry.direction = direction;

            match (access.resource, &mut entry.resource) {
                (
                    DeclaredResource::Image { view, .. },
                    DeclaredResource::Image {
                        view: entry_view, ..
                    },
                ) => {
                    if let Some(view) = &view
                        && let Some(entry_view) = entry_view
                        && (view.view != entry_view.view
                            || view.coded_extent != entry_view.coded_extent)
                    {
                        return Err(TaskError::ConflictingView);
                    }

                    if entry_view.is_none() {
                        *entry_view = view;
                    }
                }
                (DeclaredResource::Buffer(range), DeclaredResource::Buffer(entry_range)) => {
                    let start = range.offset.min(entry_range.offset);
                    let end =
                        (range.offset + range.size).max(entry_range.offset + entry_range.size);
                    entry_range.offset = start;
                    entry_range.size = end - start;
                }
                _ => {}
            }
        }

        step.accesses = merged;
        Ok(())
    }

    fn merge_binds(&mut self) -> Result<(), TaskError> {
        let step = self.step_mut();
        let mut merged: Vec<DeclaredBind> = Vec::new();
        for bind in step.binds.drain(..) {
            let key = bind.picture.subresource_key();

            if let Some(access) = step
                .accesses
                .iter_mut()
                .find(|a| a.resource.key() == Some(key))
            {
                let DeclaredResource::Image { view, .. } = &mut access.resource else {
                    unreachable!();
                };

                match view {
                    Some(view) => {
                        if view.view != bind.picture.view.view
                            || bind.picture.view.coded_extent != view.coded_extent
                        {
                            return Err(TaskError::ConflictingView);
                        }

                        continue;
                    }
                    None => {
                        *view = Some(bind.picture.view);
                        continue;
                    }
                }
            }

            merged.push(bind);
        }

        step.binds = merged;
        Ok(())
    }
}

impl Drop for StepBuilder<'_> {
    fn drop(&mut self) {
        if let Some(step) = self.step.take() {
            self.task.unfinished.get_or_insert(step.label);
        }
    }
}
