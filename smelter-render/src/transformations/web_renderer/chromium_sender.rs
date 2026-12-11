use std::sync::Arc;

use crate::{
    RendererId, Resolution, scene::ComponentId, state::node_texture::NodeTexture,
    transformations::web_renderer::chromium_context::ChromiumContext,
};
use crossbeam_channel::Sender;
use tracing::error;

use super::{
    WebRendererSpec,
    browser_client::BrowserClient,
    chromium_sender_thread::{ChromiumSenderThread, ChromiumSenderThreadError},
};

#[derive(Debug)]
pub(super) struct ChromiumSender {
    message_sender: Sender<ChromiumSenderMessage>,
}

impl Drop for ChromiumSender {
    fn drop(&mut self) {
        if let Err(err) = self.message_sender.send(ChromiumSenderMessage::Quit) {
            error!("Failed to close ChromiumSenderThread: {err}");
        }
    }
}

impl ChromiumSender {
    pub fn new(
        chromium_context: Arc<ChromiumContext>,
        instance_id: &RendererId,
        spec: &WebRendererSpec,
        browser_client: BrowserClient,
    ) -> Self {
        let (message_sender, message_receiver) = crossbeam_channel::unbounded();

        ChromiumSenderThread::new(
            chromium_context,
            instance_id,
            spec,
            browser_client,
            message_receiver,
        )
        .spawn();

        Self { message_sender }
    }

    pub fn embed_sources(
        &self,
        sources: &[&NodeTexture],
        children_ids: Vec<ComponentId>,
    ) -> Result<(), ChromiumSenderError> {
        let resolutions = sources.iter().map(|texture| texture.resolution()).collect();
        self.message_sender
            .send(ChromiumSenderMessage::EmbedSources {
                resolutions,
                children_ids,
            })
            .map_err(|_| ChromiumSenderError::MessageChannelDisconnected)
    }

    pub fn ensure_shared_memory(
        &self,
        sources: &[&NodeTexture],
    ) -> Result<(), ChromiumSenderError> {
        let resolutions = sources.iter().map(|texture| texture.resolution()).collect();
        self.message_sender
            .send(ChromiumSenderMessage::EnsureSharedMemory { resolutions })
            .map_err(|_| ChromiumSenderError::MessageChannelDisconnected)
    }

    /// Copies the mapped `buffer` to the shared memory of the source. Blocks until the copy
    /// finishes or fails, so the caller can unmap `buffer` once this returns, even on error.
    pub fn update_shared_memory(
        &self,
        source_idx: usize,
        buffer: wgpu::Buffer,
        size: wgpu::Extent3d,
    ) -> Result<(), ChromiumSenderError> {
        let info = UpdateSharedMemoryInfo {
            source_idx,
            buffer,
            size,
        };
        let (reply_sender, reply_receiver) = crossbeam_channel::bounded(1);

        self.message_sender
            .send(ChromiumSenderMessage::UpdateSharedMemory {
                info,
                reply: reply_sender,
            })
            .map_err(|_| ChromiumSenderError::MessageChannelDisconnected)?;

        // The sender thread replies after it stops reading the buffer. If it dies without
        // replying, `reply_sender` is dropped and `recv` returns an error instead of blocking.
        reply_receiver
            .recv()
            .map_err(|_| ChromiumSenderError::MessageChannelDisconnected)?
            .map_err(ChromiumSenderError::UpdateSharedMemoryFailed)
    }

    pub fn request_frame_positions(
        &self,
        children_ids: Vec<ComponentId>,
    ) -> Result<(), ChromiumSenderError> {
        self.message_sender
            .send(ChromiumSenderMessage::GetFramePositions { children_ids })
            .map_err(|_| ChromiumSenderError::MessageChannelDisconnected)
    }
}

pub(super) enum ChromiumSenderMessage {
    EmbedSources {
        resolutions: Vec<Option<Resolution>>,
        children_ids: Vec<ComponentId>,
    },
    EnsureSharedMemory {
        resolutions: Vec<Option<Resolution>>,
    },
    UpdateSharedMemory {
        info: UpdateSharedMemoryInfo,
        reply: Sender<Result<(), ChromiumSenderThreadError>>,
    },
    GetFramePositions {
        children_ids: Vec<ComponentId>,
    },
    Quit,
}

pub(super) struct UpdateSharedMemoryInfo {
    pub source_idx: usize,
    pub buffer: wgpu::Buffer,
    pub size: wgpu::Extent3d,
}

#[derive(Debug, thiserror::Error)]
pub enum ChromiumSenderError {
    #[error("Chromium message channel is disconnected")]
    MessageChannelDisconnected,

    #[error("Failed to copy source frame to shared memory")]
    UpdateSharedMemoryFailed(#[source] ChromiumSenderThreadError),
}
