use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::Duration,
};

use crate::backends::vulkan::wrappers::tasks::{
    HostReadDecl, RecordedCommandBuffer, Step, StepId, TaskId, TaskResults, Timeline,
    derive::{
        self, DerivedStep, LockedStates, TaskResources, commit, derive_step, dry_run,
        record_epilogue, record_prologue,
    },
    waiter::Request,
};

use super::{Completion, ExecError, Executor, Task, TaskError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ExecutionContextId(pub(super) u64);

pub(crate) struct ExecutionContext {
    pub(super) executor: Arc<Executor>,
    pub(super) shared: Arc<ExecutionContextShared>,
    pub(super) max_in_flight: usize,
    pub(super) in_flight: VecDeque<Receiver<Result<(), ExecError>>>,
}

pub(crate) struct ExecutionContextShared {
    pub(super) id: ExecutionContextId,
    pub(super) open: AtomicBool,
    pub(super) poisoned: Mutex<Option<ExecError>>,
}

impl ExecutionContextShared {
    pub(super) fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = ExecutionContextId(NEXT_ID.fetch_add(1, Ordering::Relaxed));

        Self {
            id,
            open: AtomicBool::new(false),
            poisoned: Mutex::new(None),
        }
    }

    pub(super) fn poison(&self, error: ExecError) {
        let mut poison = self.poisoned.lock().unwrap_or_else(PoisonError::into_inner);
        if poison.is_none() {
            *poison = Some(error);
        }
    }

    pub(super) fn check_poison(&self) -> Result<(), TaskError> {
        let poison = self.poisoned.lock().unwrap_or_else(PoisonError::into_inner);
        match *poison {
            Some(err) => Err(err.into()),
            None => Ok(()),
        }
    }
}

impl ExecutionContext {
    pub(super) fn new(executor: Arc<Executor>, max_in_flight: usize) -> Self {
        Self {
            executor,
            shared: Arc::new(ExecutionContextShared::new()),
            max_in_flight,
            in_flight: VecDeque::new(),
        }
    }

    pub(crate) fn open_task(&mut self) -> Result<Task, TaskError> {
        self.shared.check_poison()?;
        if self.shared.open.load(Ordering::Relaxed) {
            return Err(TaskError::TaskAlreadyOpen);
        }
        self.wait_for_slot(Duration::MAX)?;
        self.shared.open.store(true, Ordering::Relaxed);

        Ok(Task::new(self.executor.clone(), self.shared.clone()))
    }

    pub(crate) fn submit(&mut self, mut task: Task) -> Result<Completion, TaskError> {
        if self.shared.id != task.context.id {
            return Err(TaskError::WrongExecutionContext);
        }
        if let Some(label) = task.unfinished {
            return Err(TaskError::UnfinishedStep(label));
        }
        if !task.host_reads.is_empty() && task.on_complete.is_none() {
            return Err(TaskError::HostReadNeverConsumed);
        }

        #[cfg(feature = "wgpu")]
        if let Some(import) = task.import.as_mut() {
            super::wgpu_interop::run_import(import)?;
        }

        let on_complete = task.on_complete.take();
        let resources = TaskResources::collect(&task);
        let mut locked = resources.lock();
        dry_run(&task, &locked)?;

        let mut outcome = Ok(());
        let mut ctx = SubmitContext::new(task.id);
        let mut submitted = 0;
        for step in task.steps.iter_mut() {
            let wait_for = match self.submit_step(&mut ctx, &task.host_reads, step, &locked) {
                Ok(value) => value,
                Err(err) => {
                    outcome = Err(err);
                    break;
                }
            };
            commit(step, wait_for, &mut locked);
            submitted += 1;
        }
        drop(locked);

        for step in task.steps.drain(..submitted) {
            ctx.results.keep_alive.push(Box::new(step));
        }
        task.submitted = outcome.is_ok();
        ctx.results.keep_alive.append(&mut task.keep_alive);

        let waits = ctx.waits.values().cloned().collect::<Vec<_>>();
        if !waits.is_empty() {
            let (completion_sender, completion_receiver) = std::sync::mpsc::channel();
            self.executor.register(Request {
                waits: waits.clone(),
                context: self.shared.id,
                results: ctx.results,
                on_complete,
                outcome: outcome
                    .as_ref()
                    .map_err(|_| ExecError::PartialSubmit)
                    .copied(),
                sender: completion_sender,
            });

            self.in_flight.push_back(completion_receiver);
            if self.max_in_flight == 0 {
                self.wait_for_oldest(Duration::MAX)?;
            }
        }

        outcome?;

        #[cfg(feature = "wgpu")]
        for export in std::mem::take(&mut task.exports) {
            let Some((timeline, value)) = ctx.waits.get(&export.step) else {
                continue;
            };
            super::wgpu_interop::stage_export(
                export,
                timeline,
                *value,
                task.executor.shared_state(),
            );
        }

        Ok(Completion {
            task: task.id,
            waits,
            device: self.executor.device().clone(),
        })
    }

    fn submit_step(
        &self,
        ctx: &mut SubmitContext,
        host_reads: &[HostReadDecl],
        step: &mut Step,
        locked: &LockedStates<'_>,
    ) -> Result<u64, TaskError> {
        let device = self.executor.device();
        let derived = derive_step(step, host_reads, locked);

        let prologue_buffer = step.queue.pool.begin_buffer()?;
        record_prologue(device, prologue_buffer.command_buffer(), step, &derived)?;
        let prologue_buffer = prologue_buffer.end()?;

        let epilogue_buffer = if !derived.host_read_barriers.is_empty() {
            let epilogue_buffer = step.queue.pool.begin_buffer()?;
            record_epilogue(device, epilogue_buffer.command_buffer(), &derived)?;
            Some(epilogue_buffer.end()?)
        } else {
            None
        };

        let wait_for = derive::submit_step(
            device,
            step,
            &derived,
            prologue_buffer.command_buffer(),
            epilogue_buffer
                .as_ref()
                .map(RecordedCommandBuffer::command_buffer),
        )?;
        step.submitted = true;

        ctx.add_step(step, &derived, wait_for, prologue_buffer, epilogue_buffer);

        Ok(wait_for)
    }

    pub(crate) fn wait_idle(&mut self, timeout: Duration) -> Result<(), TaskError> {
        if self.executor.on_waiter_thread() {
            return Err(TaskError::CalledOnWaiterThread);
        }
        while !self.in_flight.is_empty() {
            self.wait_for_oldest(timeout)?;
            self.shared.check_poison()?;
        }
        Ok(())
    }

    fn wait_for_slot(&mut self, timeout: Duration) -> Result<(), TaskError> {
        if self.executor.on_waiter_thread() {
            return Err(TaskError::CalledOnWaiterThread);
        }
        while self.in_flight.len() >= self.max_in_flight.max(1) {
            self.wait_for_oldest(timeout)?;
            self.shared.check_poison()?;
        }
        Ok(())
    }

    fn wait_for_oldest(&mut self, timeout: Duration) -> Result<(), TaskError> {
        let Some(task) = self.in_flight.front() else {
            return Ok(());
        };
        match task.recv_timeout(timeout) {
            Ok(outcome) => {
                if let Err(ExecError::CallbackPanicked) = outcome {
                    self.shared.poison(ExecError::CallbackPanicked);
                }
                self.in_flight.pop_front();
                Ok(())
            }
            Err(RecvTimeoutError::Timeout) => Err(TaskError::WaitTimeout),
            Err(RecvTimeoutError::Disconnected) => {
                self.in_flight.pop_front();
                Err(TaskError::WaiterThreadDied)
            }
        }
    }
}

struct SubmitContext {
    waits: HashMap<StepId, (Arc<Timeline>, u64)>,
    results: TaskResults,
}

impl SubmitContext {
    fn new(id: TaskId) -> Self {
        Self {
            waits: HashMap::new(),
            results: TaskResults {
                task: id,
                command_buffers: Vec::new(),
                timelines: Vec::new(),
                keep_alive: Vec::new(),
            },
        }
    }

    fn add_step(
        &mut self,
        step: &mut Step,
        derived: &DerivedStep,
        value: u64,
        prologue: RecordedCommandBuffer,
        epilogue: Option<RecordedCommandBuffer>,
    ) {
        let timeline = &step.queue.timeline;
        self.waits.insert(step.id, (timeline.clone(), value));

        let timelines = &mut self.results.timelines;
        timelines.push(timeline.clone());
        timelines.extend(derived.waits.iter().map(|(t, _)| t.clone()));

        let buffers = &mut self.results.command_buffers;
        buffers.push(prologue);
        buffers.extend(step.body.take());
        buffers.extend(epilogue);
    }
}
