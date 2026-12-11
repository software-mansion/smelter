use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::Duration,
};

use crate::backends::vulkan::wrappers::tasks::{DeclaredResource, wgpu_interop};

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
        self.wait_for_slot()?;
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
            wgpu_interop::run_import(import)?;
        }

        let mut images = Vec::new();
        let mut buffers = Vec::new();
        for step in task.steps.iter() {
            for access in step.accesses.iter() {
                match access.resource {
                    DeclaredResource::Image { range, .. } => images.push(range.image),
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

        Ok()
    }

    pub(crate) fn wait_idle(&mut self, timeout: Duration) -> Result<(), TaskError> {
        if self.executor.on_waiter_thread() {
            return Err(TaskError::CalledOnWaiterThread);
        }
        while self.in_flight.len() > 0 {
            self.wait_for_oldest(timeout)?;
            self.shared.check_poison()?;
        }
        Ok(())
    }

    fn wait_for_slot(&mut self) -> Result<(), TaskError> {
        if self.executor.on_waiter_thread() {
            return Err(TaskError::CalledOnWaiterThread);
        }
        while self.in_flight.len() >= self.max_in_flight.max(1) {
            self.wait_for_oldest(Duration::MAX)?;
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

    fn submit_locked(&mut self, g: &mut Task) -> Result<SubmittedTask, TaskError> {
        todo!()
    }
}

pub(super) struct SubmittedTask {
    pub(super) completion: Completion,
    pub(super) receiver: Option<Receiver<Result<(), ExecError>>>,
    pub(super) error: Option<TaskError>,
}

pub(super) struct SubmitPanicGuard<'a> {
    pub(super) context: &'a ExecutionContextShared,
}

impl Drop for SubmitPanicGuard<'_> {
    fn drop(&mut self) {
        todo!()
    }
}
