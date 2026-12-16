use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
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
    shared: Arc<SharedState>,
    waiter: WaiterThreadHandle,
    role_queues: HashMap<Role, Vec<Arc<Queue>>>,
    next_queue: Mutex<HashMap<Role, usize>>,
    device: Arc<Device>,
}

impl Executor {
    pub(crate) fn new(
        device: Arc<Device>,
        queue_indices: &QueueIndices<'static>,
    ) -> Result<Arc<Self>, TaskError> {
        let shared = Arc::new(SharedState::new(device.clone())?);
        let waiter = WaiterThreadHandle::spawn(shared.clone());

        let mut queue_cache = QueueCache::new(&device);
        let decode_queues_h264 = queue_indices
            .h264_decode
            .as_ref()
            .map(|qi| queue_cache.all_queues(qi))
            .unwrap_or_default();
        let encode_queues_h264 = queue_indices
            .encode
            .as_ref()
            .map(|qi| queue_cache.all_queues(qi))
            .unwrap_or_default();
        let transfer_queue = queue_cache.queue(&queue_indices.transfer, 0);
        let wgpu_queue = queue_cache.queue(&queue_indices.graphics_transfer_compute, 0);

        let compute_queue = match (
            queue_indices.compute.family_index == queue_indices.transfer.family_index,
            queue_indices.transfer.queue_count > 1,
        ) {
            (true, false) => queue_cache.queue(&queue_indices.transfer, 0),
            (true, true) => queue_cache.queue(&queue_indices.transfer, 1),
            (false, _) => queue_cache.queue(&queue_indices.compute, 0),
        };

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
            device,
        }))
    }

    pub(crate) fn bind(
        self: &Arc<Self>,
        role: Role,
        label: &str,
    ) -> Result<QueueBinding, TaskError> {
        if role == Role::Wgpu {
            return Err(TaskError::NoCommandPool);
        }

        let queue = self.pick_queue(role)?;
        let timeline = Arc::new(Timeline::new(self.device.clone(), label)?);
        let pool = Arc::new(CommandBufferPool::new(
            self.device.clone(),
            queue.family_index,
        )?);

        Ok(QueueBinding {
            role,
            queue,
            timeline,
            pool,
            executor: self.clone(),
        })
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn bind_wgpu(
        self: &Arc<Self>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<WgpuBinding, TaskError> {
        use wgpu::hal::vulkan::Api as VkApi;

        let hal_device = unsafe { device.as_hal::<VkApi>().ok_or(TaskError::WrongWgpuDevice)? };
        let hal_queue = unsafe { queue.as_hal::<VkApi>().ok_or(TaskError::WrongWgpuDevice)? };
        if self.device.device.handle() != hal_device.raw_device().handle()
            || self.device.device.handle() != hal_queue.raw_device().handle()
        {
            return Err(TaskError::WrongWgpuDevice);
        }

        let timeline = Arc::new(Timeline::new(self.device.clone(), "wgpu timeline")?);
        self.shared.pin(timeline.clone());

        // TODO: yeah not so sure about this probe thingy
        let probe = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wgpu gpu-video probe"),
            size: 4,
            usage: wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(WgpuBinding {
            timeline,
            probe,
            device: device.clone(),
            queue: queue.clone(),
            executor: self.clone(),
        })
    }

    pub(crate) fn execution_context(self: &Arc<Self>, max_in_flight: usize) -> ExecutionContext {
        ExecutionContext::new(self.clone(), max_in_flight)
    }

    pub(crate) fn sharing(&self, roles: &[Role]) -> Result<Sharing, TaskError> {
        let families = roles
            .iter()
            .map(|r| self.family_index(*r).ok_or(TaskError::NoQueueForRole(*r)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Sharing::from_families(families))
    }

    pub(crate) fn device(&self) -> &Arc<Device> {
        &self.device
    }

    pub(super) fn shared_state(&self) -> &Arc<SharedState> {
        &self.shared
    }

    pub(crate) fn family_index(&self, role: Role) -> Option<u32> {
        self.role_queues.get(&role).map(|q| q[0].family_index)
    }

    pub(crate) fn supports_result_status_queries(&self, role: Role) -> bool {
        self.role_queues
            .get(&role)
            .map(|q| q[0].supports_result_status_queries())
            .unwrap_or(false)
    }

    pub(crate) fn on_waiter_thread(&self) -> bool {
        self.waiter.is_waiter_thread()
    }

    pub(super) fn register(&self, request: Request) {
        self.shared.push_request(request);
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

struct QueueCache<'a> {
    queues: HashMap<(usize, usize), Arc<Queue>>,
    device: &'a Device,
}

impl<'a> QueueCache<'a> {
    fn new(device: &'a Device) -> Self {
        Self {
            device,
            queues: HashMap::new(),
        }
    }

    fn queue(&mut self, qi: &QueueIndex<'static>, idx: usize) -> Arc<Queue> {
        self.queues
            .entry((qi.family_index, idx))
            .or_insert_with(|| Queue::new(self.device, qi, idx))
            .clone()
    }

    fn all_queues(&mut self, qi: &QueueIndex<'static>) -> Vec<Arc<Queue>> {
        (0..qi.queue_count).map(|idx| self.queue(qi, idx)).collect()
    }
}
