use objc2_core_foundation as cf;
use objc2_core_video as cv;
use objc2_metal as mtl;

use crate::VideoTexture;
use crate::backends::video_toolbox::{
    error::{VTDecoderError, VTInitError},
    metal_interop::IOSurfaceTexturesConverter,
    wgpu_api::video_texture_from_pixel_buffer,
};

pub(crate) fn make_textures(
    device: &wgpu::Device,
) -> Result<IOSurfaceTexturesConverter, VTInitError> {
    IOSurfaceTexturesConverter::new_from_wgpu(device, mtl::MTLTextureUsage::ShaderRead)
}

pub(crate) fn to_video_texture(
    device: &wgpu::Device,
    textures: &IOSurfaceTexturesConverter,
    buffer: &cf::CFRetained<cv::CVBuffer>,
) -> Result<VideoTexture, VTDecoderError> {
    Ok(video_texture_from_pixel_buffer(
        textures,
        device,
        buffer,
        wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::TEXTURE_BINDING,
        wgpu::TextureUses::RESOURCE,
        true,
        "gpu-video output",
    )?)
}
