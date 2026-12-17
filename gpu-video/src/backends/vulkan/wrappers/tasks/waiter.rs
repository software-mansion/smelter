use std::{
    collections::{HashMap, VecDeque},
    ops::DerefMut,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    thread::{JoinHandle, ThreadId},
};

use ash::vk;

use crate::backends::vulkan::wrappers::{Device, TimelineSemaphore};

use super::{CompletionCallback, ExecError, ExecutionContextId, TaskError, TaskResults, Timeline};

pub(super) struct SharedState {
    pub(super) device: Arc<Device>,
    pub(super) waker: Waker,
    pub(super) requests: Mutex<HashMap<ExecutionContextId, VecDeque<Request>>>,
    pub(super) should_quit: AtomicBool,
    pub(super) died: AtomicBool,
    pub(super) wgpu_pinned: Mutex<Vec<Arc<Timeline>>>,
}

impl SharedState {
    pub(super) fn new(device: Arc<Device>) -> Result<Self, TaskError> {
        let waker = Waker::new(device.clone())?;

        Ok(Self {
            device,
            waker,
            requests: Mutex::new(HashMap::new()),
            should_quit: AtomicBool::new(false),
            died: AtomicBool::new(false),
            wgpu_pinned: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn push_request(&self, request: Request) {
        let mut requests = self.requests();
        if self.died.load(Ordering::Relaxed) {
            return;
        }

        requests
            .entry(request.context)
            .or_default()
            .push_back(request);
        self.waker.wake();
    }

    fn requests(&self) -> MutexGuard<'_, HashMap<ExecutionContextId, VecDeque<Request>>> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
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
    pub(super) results: TaskResults,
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

    fn finish(self) {
        let callback_result = std::panic::catch_unwind(AssertUnwindSafe(move || {
            let Some(on_complete) = self.on_complete else {
                return;
            };
            match self.outcome {
                Ok(_) => on_complete(Ok(&self.results)),
                Err(err) => on_complete(Err(err)),
            }
        }));

        let outcome = match callback_result {
            Ok(_) => self.outcome,
            Err(payload) => Err(ExecError::CallbackPanicked),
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
    handle: Option<JoinHandle<()>>,
    thread_id: ThreadId,
    shared: Arc<SharedState>,
}

impl Drop for WaiterThreadHandle {
    fn drop(&mut self) {
        self.shared.should_quit.store(true, Ordering::Relaxed);
        self.shared.waker.wake();

        if self.is_waiter_thread() {
            return;
        }
        let Some(handle) = self.handle.take() else {
            return;
        };

        let _ = handle.join();
    }
}

impl WaiterThreadHandle {
    pub(super) fn spawn(shared: Arc<SharedState>) -> Self {
        let handle = std::thread::Builder::new()
            .name("gpu video waiter thread".to_string())
            .spawn({
                let shared = shared.clone();
                move || WaiterThread { shared }.run()
            })
            .unwrap();
        let thread_id = handle.thread().id();

        Self {
            handle: Some(handle),
            thread_id,
            shared,
        }
    }

    pub(super) fn is_waiter_thread(&self) -> bool {
        self.thread_id == std::thread::current().id()
    }
}

struct WaiterThread {
    shared: Arc<SharedState>,
}

impl WaiterThread {
    fn run(self) {
        loop {
            let waker_value = self.shared.waker.wait_value();

            if let Err(err) = self.refresh_counters() {
                tracing::error!("Failed to refresh counters: {err}");
                break;
            }

            self.finish_ready_requests();

            if self.should_quit() {
                break;
            }

            let waits = self.prepare_waits();
            if let Err(err) = self.wait_any(waker_value, &waits) {
                tracing::error!("Failed wait for semaphores: {err}");
                break;
            }
        }

        self.shared.died.store(true, Ordering::Relaxed);
        let requests = std::mem::take(self.shared.requests().deref_mut());
        drop(requests);
    }

    fn prepare_waits(&self) -> Vec<(Arc<Timeline>, u64)> {
        self.shared
            .requests()
            .values()
            .flat_map(VecDeque::front)
            .flat_map(|r| r.waits.iter().filter(|(t, v)| t.completed() < *v).cloned())
            .collect()
    }

    fn refresh_counters(&self) -> Result<(), ash::vk::Result> {
        let requests = self.shared.requests();
        for (timeline, v) in requests.values().flatten().flat_map(|r| &r.waits) {
            if timeline.completed() < *v {
                timeline.refresh()?;
            }
        }

        Ok(())
    }

    fn finish_ready_requests(&self) {
        let finished = {
            let mut requests = self.shared.requests();
            let mut finished = Vec::new();
            for requests in requests.values_mut() {
                while requests.front().is_some_and(Request::is_reached) {
                    finished.extend(requests.pop_front());
                }
            }
            requests.retain(|_, r| !r.is_empty());

            finished
        };

        for request in finished {
            request.finish();
        }
    }

    fn wait_any(
        &self,
        waker_value: u64,
        waits: &[(Arc<Timeline>, u64)],
    ) -> Result<(), ash::vk::Result> {
        let mut semaphores = vec![self.shared.waker.semaphore.semaphore];
        let mut values = vec![waker_value];
        for (timeline, wait_for) in waits.iter() {
            semaphores.push(timeline.raw());
            values.push(*wait_for);
        }

        let wait_info = vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores)
            .values(&values)
            .flags(vk::SemaphoreWaitFlags::ANY);
        unsafe { self.shared.device.wait_semaphores(&wait_info, u64::MAX) }
    }

    fn should_quit(&self) -> bool {
        self.shared.should_quit.load(Ordering::Relaxed) && self.shared.requests().is_empty()
    }
}
