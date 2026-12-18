use std::{collections::HashMap, time::Duration};

use futures::future::join_all;
use smelter_render::{Frame, FrameData, FrameSet, InputId};
use tracing::{error, warn};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{PlaneLayout, VideoFrameCopyToOptions, VideoPixelFormat};

use super::{
    InputFrameKind, InputFrameSet,
    types::{InputFrame, WgpuCtx},
};

pub struct RendererInputs {
    textures: HashMap<InputId, wgpu::Texture>,
    use_copy_external: bool,
}

impl RendererInputs {
    pub fn new(use_copy_external: bool) -> Self {
        Self {
            textures: HashMap::default(),
            use_copy_external,
        }
    }

    pub async fn create_input_frames(
        &mut self,
        wgpu_ctx: &WgpuCtx,
        inputs: InputFrameSet,
    ) -> Result<FrameSet<InputId>, JsValue> {
        // Errors are handled per input. A frame that fails to upload is skipped, so a single
        // broken input does not stop rendering of all outputs.
        let pending_uploads = inputs
            .frames
            .into_iter()
            .filter_map(|input| match self.input_texture(&wgpu_ctx.device, &input) {
                Ok(texture) => Some((input, texture)),
                Err(err) => {
                    warn!(input_id = %input.id, ?err, "Failed to prepare input texture.");
                    None
                }
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|(input, texture)| async {
                let input_id = input.id.clone();
                let result =
                    RendererInputs::upload_frame(wgpu_ctx, input, texture, self.use_copy_external)
                        .await;
                (input_id, result)
            });

        let mut frames = join_all(pending_uploads)
            .await
            .into_iter()
            .filter_map(|(input_id, result)| match result {
                Ok(frame) => Some((input_id, frame)),
                Err(err) => {
                    warn!(%input_id, ?err, "Failed to upload input frame.");
                    None
                }
            })
            .collect::<HashMap<_, _>>();

        // TODO: MP4 are not calculated correctly, so we are resetting
        // them to the same value as set for now
        for value in frames.values_mut() {
            value.pts = inputs.pts
        }

        Ok(FrameSet {
            frames,
            pts: inputs.pts,
        })
    }

    pub async fn upload_frame(
        wgpu_ctx: &WgpuCtx,
        input: InputFrame,
        texture: wgpu::Texture,
        use_copy_external: bool,
    ) -> Result<Frame, JsValue> {
        let InputFrame { pts, frame, .. } = input;
        match frame {
            InputFrameKind::VideoFrame(video_frame) => match use_copy_external {
                true => Self::copy_direct_from_video_frame(wgpu_ctx, video_frame, texture, pts),
                false => {
                    Self::copy_via_cpu_from_video_frame(wgpu_ctx, video_frame, texture, pts).await
                }
            },
            InputFrameKind::HtmlVideoElement(element) => {
                Self::copy_from_video_element(wgpu_ctx, element, texture, pts)
            }
        }
    }

    fn copy_direct_from_video_frame(
        wgpu_ctx: &WgpuCtx,
        video_frame: web_sys::VideoFrame,
        texture: wgpu::Texture,
        pts: Duration,
    ) -> Result<Frame, JsValue> {
        wgpu_ctx.queue.copy_external_image_to_texture(
            &wgpu::CopyExternalImageSourceInfo {
                source: wgpu::ExternalImageSource::VideoFrame(video_frame),
                origin: wgpu::Origin2d::ZERO,
                flip_y: false,
            },
            wgpu::CopyExternalImageDestInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
                color_space: wgpu::PredefinedColorSpace::Srgb,
                premultiplied_alpha: false,
            },
            texture.size(),
        );

        Ok(Frame {
            resolution: texture.size().into(),
            data: FrameData::Rgba8UnormWgpuTexture(texture),
            pts,
        })
    }

    async fn copy_via_cpu_from_video_frame(
        wgpu_ctx: &WgpuCtx,
        video_frame: web_sys::VideoFrame,
        texture: wgpu::Texture,
        pts: Duration,
    ) -> Result<Frame, JsValue> {
        let size = video_frame.size()?;
        let frame_data = get_frame_data(video_frame).await?;

        wgpu_ctx.queue.write_texture(
            texture.as_image_copy(),
            &frame_data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * size.width),
                rows_per_image: Some(size.height),
            },
            size,
        );

        Ok(Frame {
            data: FrameData::Rgba8UnormWgpuTexture(texture),
            resolution: size.into(),
            pts,
        })
    }

    fn copy_from_video_element(
        wgpu_ctx: &WgpuCtx,
        video_element: web_sys::HtmlVideoElement,
        texture: wgpu::Texture,
        pts: Duration,
    ) -> Result<Frame, JsValue> {
        wgpu_ctx.queue.copy_external_image_to_texture(
            &wgpu::CopyExternalImageSourceInfo {
                source: wgpu::ExternalImageSource::HTMLVideoElement(video_element),
                origin: wgpu::Origin2d::ZERO,
                flip_y: false,
            },
            wgpu::CopyExternalImageDestInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
                color_space: wgpu::PredefinedColorSpace::Srgb,
                premultiplied_alpha: true,
            },
            texture.size(),
        );

        Ok(Frame {
            resolution: texture.size().into(),
            data: FrameData::Rgba8UnormWgpuTexture(texture),
            pts,
        })
    }

    fn input_texture(
        &mut self,
        device: &wgpu::Device,
        input: &InputFrame,
    ) -> Result<wgpu::Texture, JsValue> {
        let size = match &input.frame {
            InputFrameKind::VideoFrame(video_frame) => video_frame.size()?,
            InputFrameKind::HtmlVideoElement(video_element) => video_element.size(),
        };
        // Creating a texture with zero size is a wgpu validation error, which panics.
        if size.width == 0 || size.height == 0 {
            return Err(JsValue::from_str(&format!(
                "Input frame has zero size ({}x{}).",
                size.width, size.height
            )));
        }
        Ok(self.ensure_texture(&input.id, device, size))
    }

    pub fn remove_input(&mut self, input_id: &InputId) {
        self.textures.remove(input_id);
    }

    fn ensure_texture(
        &mut self,
        input_id: &InputId,
        device: &wgpu::Device,
        size: wgpu::Extent3d,
    ) -> wgpu::Texture {
        let texture = self
            .textures
            .entry(input_id.clone())
            .or_insert_with(|| Self::create_texture(device, size));
        if size != texture.size() {
            *texture = Self::create_texture(device, size);
        }
        texture.clone()
    }

    fn create_texture(device: &wgpu::Device, size: wgpu::Extent3d) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            view_formats: &[wgpu::TextureFormat::Rgba8UnormSrgb],
            texture_binding_view_dimension: None,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::TEXTURE_BINDING,
            label: None,
        })
    }
}

async fn get_frame_data(frame: web_sys::VideoFrame) -> Result<Vec<u8>, JsValue> {
    let rect = frame.visible_rect().ok_or_else(closed_frame_error)?;

    let rgba_layout = &[PlaneLayout::new(0, rect.width() as u32 * 4)];

    let options = VideoFrameCopyToOptions::new();
    options.set_format(VideoPixelFormat::Rgba);
    options.set_layout(rgba_layout);

    let buffer_size = frame.allocation_size_with_options(&options)? as usize;
    let mut buffer = vec![0; buffer_size];
    let copy_promise = frame.copy_to_with_u8_slice_and_options(&mut buffer, &options);

    let plane_layouts = JsFuture::from(copy_promise).await?;
    let layouts_match = plane_layouts
        .dyn_ref()
        .is_some_and(|layouts| check_plane_layouts(&js_sys::Array::of(rgba_layout), layouts));
    if !layouts_match {
        error!(layouts = ?plane_layouts, frame = ?frame, "Copied frame's plane layouts do not match expected layouts")
    }
    Ok(buffer)
}

fn check_plane_layouts(
    expected: &js_sys::Array<PlaneLayout>,
    received: &js_sys::Array<PlaneLayout>,
) -> bool {
    if expected.length() != received.length() {
        return false;
    }

    for (expected, received) in expected.iter().zip(received.iter()) {
        if expected.get_offset() != received.get_offset() {
            return false;
        }
        if expected.get_stride() != received.get_stride() {
            return false;
        }
    }

    true
}

fn closed_frame_error() -> JsValue {
    JsValue::from_str("VideoFrame is closed.")
}

trait ExtVideoFrame {
    fn size(&self) -> Result<wgpu::Extent3d, JsValue>;
}

impl ExtVideoFrame for web_sys::VideoFrame {
    fn size(&self) -> Result<wgpu::Extent3d, JsValue> {
        // `visible_rect` is `None` when frame is closed
        let rect = self.visible_rect().ok_or_else(closed_frame_error)?;
        Ok(wgpu::Extent3d {
            width: rect.width() as u32,
            height: rect.height() as u32,
            depth_or_array_layers: 1,
        })
    }
}

trait ExtHtmlVideoElement {
    fn size(&self) -> wgpu::Extent3d;
}

impl ExtHtmlVideoElement for web_sys::HtmlVideoElement {
    fn size(&self) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width: self.video_width(),
            height: self.video_height(),
            depth_or_array_layers: 1,
        }
    }
}
