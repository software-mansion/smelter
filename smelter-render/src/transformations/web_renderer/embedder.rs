use crate::state::RegisterCtx;
use crate::state::RenderCtx;
use crate::state::node_texture::NodeTexture;
use crate::transformations::web_renderer::chromium_sender::ChromiumSender;
use crate::wgpu::WgpuCtx;
use crate::wgpu::texture::TextureExt;
use bytes::Bytes;
use crossbeam_channel::bounded;
use nalgebra_glm::Mat4;
use std::sync::Arc;
use tracing::error;

use super::WebEmbeddingMethod;
use super::chromium_sender::ChromiumSenderError;
use super::node::EmbeddingData;

#[derive(Debug)]
pub(super) struct EmbeddingHelper {
    wgpu_ctx: Arc<WgpuCtx>,
    chromium_sender: ChromiumSender,
    embedding_method: WebEmbeddingMethod,
}

impl EmbeddingHelper {
    pub fn new(
        ctx: &RegisterCtx,
        chromium_sender: ChromiumSender,
        embedding_method: WebEmbeddingMethod,
    ) -> Self {
        Self {
            wgpu_ctx: ctx.wgpu_ctx.clone(),
            chromium_sender,
            embedding_method,
        }
    }

    pub fn prepare_embedding(
        &self,
        ctx: &mut RenderCtx,
        sources: &[&NodeTexture],
        embedding_data: &EmbeddingData,
    ) -> Result<(), EmbedError> {
        match self.embedding_method {
            WebEmbeddingMethod::ChromiumEmbedding => {
                self.chromium_embedding(ctx, sources, embedding_data)?
            }
            WebEmbeddingMethod::NativeEmbeddingOverContent
            | WebEmbeddingMethod::NativeEmbeddingUnderContent => self
                .chromium_sender
                .request_frame_positions(embedding_data.children_ids.clone())?,
        }

        Ok(())
    }

    /// Send sources to chromium and render them on canvases via JS API
    fn chromium_embedding(
        &self,
        ctx: &mut RenderCtx,
        sources: &[&NodeTexture],
        embedding_data: &EmbeddingData,
    ) -> Result<(), EmbedError> {
        self.chromium_sender.ensure_shared_memory(sources)?;

        let mut pending_downloads = Vec::new();
        for (source_idx, (texture, buffer)) in
            sources.iter().zip(&embedding_data.buffers).enumerate()
        {
            let Some(texture_state) = texture.state() else {
                continue;
            };
            let texture = texture_state.texture();
            texture.copy_to_buffer(&mut ctx.encoder, buffer);
            pending_downloads.push(self.copy_buffer_to_shmem(
                source_idx,
                texture.size(),
                buffer.clone(),
                &mut ctx.encoder,
            ));
        }

        ctx.submit_recorded_commands();
        self.wgpu_ctx
            .device
            .poll(wgpu::PollType::wait_indefinitely())?;

        // Finish every download even if one fails, so that no buffer is left mapped. A mapped
        // buffer can't be used in the next frame's `copy_to_buffer`.
        let mut result = Ok(());
        for pending in pending_downloads {
            let pending_result = pending();
            if result.is_ok() {
                result = pending_result;
            }
        }
        result?;

        self.chromium_sender
            .embed_sources(sources, embedding_data.children_ids.clone())
            .map_err(EmbedError::ChromiumSenderError)
    }

    fn copy_buffer_to_shmem<'a>(
        &'a self,
        source_idx: usize,
        size: wgpu::Extent3d,
        buffer: wgpu::Buffer,
        encoder: &mut wgpu::CommandEncoder,
    ) -> impl FnOnce() -> Result<(), EmbedError> + use<'a> {
        let (s, r) = bounded(1);
        encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Read, .., move |result| {
            if let Err(err) = s.send(result) {
                error!("channel send error: {err}")
            }
        });

        move || {
            r.recv().unwrap()?;

            // `update_shared_memory` returns only after the sender thread stopped reading the
            // buffer, so it's safe to unmap it, also on error.
            let result =
                self.chromium_sender
                    .update_shared_memory(source_idx, buffer.clone(), size);
            buffer.unmap();

            Ok(result?)
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Zeroable, bytemuck::Pod)]
pub(super) struct RenderInfo {
    is_website_texture: i32,
    _padding: [i32; 3],
    transformation_matrix: [[f32; 4]; 4],
}

impl RenderInfo {
    pub fn website() -> Self {
        Self {
            is_website_texture: 1,
            _padding: Default::default(),
            transformation_matrix: Mat4::identity().transpose().into(),
        }
    }

    pub fn source_transform(transformation_matrix: &Mat4) -> Self {
        Self {
            is_website_texture: 0,
            _padding: [0; 3],
            transformation_matrix: transformation_matrix.transpose().into(),
        }
    }

    pub fn bytes(self) -> Bytes {
        Bytes::copy_from_slice(bytemuck::cast_slice(&[self]))
    }

    pub fn size() -> u32 {
        std::mem::size_of::<RenderInfo>() as u32
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EmbedError {
    #[error("Failed to download source frame")]
    DownloadFrame(#[from] wgpu::BufferAsyncError),

    #[error(transparent)]
    ChromiumSenderError(#[from] ChromiumSenderError),

    #[error("Failed to poll the GPU")]
    PollError(#[from] wgpu::PollError),
}
