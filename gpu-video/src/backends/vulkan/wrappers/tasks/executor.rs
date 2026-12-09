use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::backends::vulkan::{
    vulkan_device::queues::{QueueIndex, QueueIndices},
    wrappers::{
        Device,
        tasks::{CommandBufferPool, Timeline},
    },
};

use super::{
    ExecutionContext, Queue, QueueBinding, Role, Sharing, TaskError,
    waiter::{Request, SharedState, WaiterThreadHandle},
};

#[cfg(feature = "wgpu")]
use super::WgpuBinding;

pub(crate) struct Executor {
    pub(super) shared: Arc<SharedState>,
    pub(super) waiter: WaiterThreadHandle,
    pub(super) role_queues: HashMap<Role, Vec<Arc<Queue>>>,
    pub(super) next_queue: Mutex<HashMap<Role, usize>>,
    // TODO: why lock is needed
    pub(super) submit_lock: Mutex<()>,
    device: Arc<Device>,
}

impl Executor {
    pub(crate) fn new(
        device: Arc<Device>,
        queue_indices: &QueueIndices<'static>,
    ) -> Result<Arc<Self>, TaskError> {
        let shared = Arc::new(SharedState::new(device.clone())?);
        let waiter = WaiterThreadHandle::spawn(shared.clone());

        let create_all_queues = |qi: &QueueIndex<'static>| {
            (0..qi.queue_count)
                .map(|idx| Queue::new(&device, qi, idx))
                .collect::<Vec<_>>()
        };
        let decode_queues_h264 = queue_indices
            .h264_decode
            .as_ref()
            .map(create_all_queues)
            .unwrap_or_default();
        let encode_queues_h264 = queue_indices
            .encode
            .as_ref()
            .map(create_all_queues)
            .unwrap_or_default();
        let transfer_queue = Queue::new(&device, &queue_indices.transfer, 0);
        let compute_queue = match (
            queue_indices.compute.family_index == queue_indices.transfer.family_index,
            queue_indices.transfer.queue_count > 1,
        ) {
            (true, false) => transfer_queue.clone(),
            (true, true) => Queue::new(&device, &queue_indices.transfer, 1),
            (false, _) => Queue::new(&device, &queue_indices.compute, 0),
        };
        let wgpu_queue = Queue::new(&device, &queue_indices.graphics_transfer_compute, 0);

        let role_queues = [
            (Role::Decode, decode_queues_h264),
            (Role::Encode, encode_queues_h264),
            (Role::Transfer, vec![transfer_queue]),
            (Role::Compute, vec![compute_queue]),
            (Role::Wgpu, vec![wgpu_queue]),
        ]
        .into_iter()
        .filter(|(_, queues)| !queues.is_empty())
        .collect();

        Ok(Arc::new(Self {
            shared,
            waiter,
            role_queues,
            next_queue: Mutex::new(HashMap::new()),
            submit_lock: Mutex::new(()),
        }))
    }

    pub(crate) fn bind(
        self: &Arc<Self>,
        role: Role,
        label: &str,
    ) -> Result<QueueBinding, TaskError> {
        let queue = self.pick_queue(role)?;
        let timeline = Arc::new(Timeline::new(self.device.clone(), label)?);
        let pool = Arc::new(CommandBufferPool::new(
            self.device.clone(),
            queue.family_index,
        )?);
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn bind_wgpu(
        self: &Arc<Self>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<WgpuBinding, TaskError> {
        todo!()
    }

    pub(crate) fn execution_context(self: &Arc<Self>, max_in_flight: usize) -> ExecutionContext {
        todo!()
    }

    pub(crate) fn sharing(&self, roles: &[Role]) -> Result<Sharing, TaskError> {
        todo!()
    }

    pub(crate) fn family_index(&self, role: Role) -> Option<u32> {
        todo!()
    }

    pub(crate) fn supports_result_status_queries(&self, role: Role) -> bool {
        todo!()
    }

    pub(crate) fn on_waiter_thread(&self) -> bool {
        todo!()
    }

    pub(crate) fn lost(&self) -> bool {
        todo!()
    }

    pub(super) fn lock_submit(&self) -> MutexGuard<'_, ()> {
        todo!()
    }

    pub(super) fn register(&self, request: Request) {
        todo!()
    }

    pub(super) fn mark_lost(&self) {
        todo!()
    }

    fn pick_queue(&self, role: Role) -> Result<Arc<Queue>, TaskError> {
        let queues = self
            .role_queues
            .get(&role)
            .ok_or(TaskError::NoQueueForRole(role))?;
        let mut next_queue_indices = self
            .next_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let queue_idx = next_queue_indices.entry(role).or_default();
        let picked_queue = queues[*queue_idx].clone();
        *queue_idx = (*queue_idx + 1) % queues.len();

        Ok(picked_queue)
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        todo!()
    }
}
