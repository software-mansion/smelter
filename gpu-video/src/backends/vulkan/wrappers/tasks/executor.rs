use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::backends::vulkan::{
    vulkan_device::queues::{QueueIndex, QueueIndices},
    wrappers::{
        Device,
        tasks::{CommandBufferPool, ExecutionContextShared, Timeline},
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

        let hal_device = unsafe { device.as_hal::<VkApi>().unwrap() };
        let hal_queue = unsafe { queue.as_hal::<VkApi>().unwrap() };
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
        ExecutionContext {
            executor: self.clone(),
            shared: Arc::new(ExecutionContextShared::new()),
            max_in_flight,
            in_flight: VecDeque::new(),
        }
    }

    pub(crate) fn sharing(&self, roles: &[Role]) -> Result<Sharing, TaskError> {
        let families = roles
            .iter()
            .map(|r| self.family_index(*r).ok_or(TaskError::NoQueueForRole(*r)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Sharing::from_families(families))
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
        self.waiter.is_current_thread()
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
