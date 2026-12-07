use std::{
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, PoisonError, atomic::AtomicBool, mpsc::Sender},
    thread::{JoinHandle, ThreadId},
};

use crate::backends::vulkan::wrappers::{Device, TimelineSemaphore};

use super::{CompletionCallback, ExecError, ExecutionContextId, TaskError, TaskResults, Timeline};

pub(super) struct SharedState {
    pub(super) device: Arc<Device>,
    pub(super) waker: Waker,
    pub(super) requests: Mutex<Vec<Request>>,
    pub(super) should_quit: AtomicBool,
    // TODO: weird that waiter thread handles that no?
    pub(super) wgpu_pinned: Mutex<Vec<Arc<Timeline>>>,
}

impl SharedState {
    pub(super) fn new(device: Arc<Device>) -> Result<Self, TaskError> {
        let waker = Waker::new(device.clone())?;

        Ok(Self {
            device,
            waker,
            requests: Mutex::new(Vec::new()),
            should_quit: AtomicBool::new(false),
            wgpu_pinned: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn push_request(&self, request: Request) {
        let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        requests.push(request);
        self.waker.wake();
    }

    pub(super) fn pin(&self, timeline: Arc<Timeline>) {
        if !timeline.mark_pinned() {
            return;
        }
        let mut pinned_timelines = self
            .wgpu_pinned
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pinned_timelines.push(timeline);
    }
}

pub(super) struct Request {
    pub(super) waits: Vec<(Arc<Timeline>, u64)>,
    pub(super) context: ExecutionContextId,
    pub(super) results: Option<TaskResults>,
    // TODO: Why optional?
    pub(super) on_complete: Option<CompletionCallback>,
    pub(super) outcome: Result<(), ExecError>,
    pub(super) sender: Sender<Result<(), ExecError>>,
}

impl Request {
    fn is_reached(&self) -> bool {
        for (timeline, waits_for) in self.waits.iter() {
            if timeline.completed() < *waits_for {
                return false;
            }
        }

        true
    }

    fn finish(mut self) {
        let callback_result = std::panic::catch_unwind(AssertUnwindSafe(move || {
            let (Some(results), Some(on_complete)) = (self.results.take(), self.on_complete.take())
            else {
                return;
            };
            match self.outcome {
                Ok(_) => on_complete(Ok(&results)),
                Err(err) => on_complete(Err(err)),
            }
        }));

        // TODO: shouldn't we resume_unwind on caller thread? Also log it?
        let outcome = match callback_result {
            Ok(_) => self.outcome,
            Err(_) => Err(ExecError::CallbackPanicked),
        };

        let _ = self.sender.send(outcome);
    }
}

pub(super) struct Waker {
    wait_for: Mutex<u64>,
    semaphore: TimelineSemaphore,
}

impl Waker {
    fn new(device: Arc<Device>) -> Result<Self, TaskError> {
        let wait_for = Mutex::new(1);
        let semaphore = TimelineSemaphore::new(device, 0, Some("Waiter thread waker semaphore"))?;
        Ok(Self {
            wait_for,
            semaphore,
        })
    }

    pub(super) fn wait_value(&self) -> u64 {
        *self.wait_for.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn wake(&self) {
        // `wait_for` uses a mutex instead of atomic here by design.
        // If we used AtomicU64, 2 threads would fetch_add `wait_for` value
        // and then call signal with the `wait_for` value they fetched.
        // Depending on which thread signals first, this could result in
        // the semaphore being signaled in the wrong order (i.e. signaled with `2` and then `1`)
        let mut wait_for = self.wait_for.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(err) = self.semaphore.signal(*wait_for) {
            tracing::error!("Failed to wake the waiter thread: {err}");
            return;
        }

        *wait_for += 1;
    }
}

pub(super) struct WaiterThreadHandle {
    pub(super) handle: Option<JoinHandle<()>>,
    pub(super) thread_id: ThreadId,
}

impl WaiterThreadHandle {
    pub(super) fn spawn(shared: Arc<SharedState>) -> Result<Self, TaskError> {
        todo!()
    }

    pub(super) fn is_current_thread(&self) -> bool {
        todo!()
    }

    pub(super) fn shut_down(&mut self, shared: &SharedState) {
        todo!()
    }
}

struct WaiterThread {
    shared: Arc<SharedState>,
}

struct DeathGuard {
    shared: Arc<SharedState>,
}

impl Drop for DeathGuard {
    fn drop(&mut self) {
        todo!()
    }
}

impl WaiterThread {
    fn run(self) {
        todo!()
    }

    fn run_normal_mode(&self) -> LoopState {
        todo!()
    }

    fn snapshot_heads(&self) -> Vec<Vec<(Arc<Timeline>, u64)>> {
        todo!()
    }

    fn refresh_counters(
        &self,
        heads: &[Vec<(Arc<Timeline>, u64)>],
    ) -> Result<bool, ash::vk::Result> {
        todo!()
    }

    fn finish_ready_fronts(&self) -> bool {
        todo!()
    }

    fn wait_any(&self, heads: &[Vec<(Arc<Timeline>, u64)>]) -> Result<(), ash::vk::Result> {
        todo!()
    }
}

enum LoopState {
    Continue,
    Quit,
}
