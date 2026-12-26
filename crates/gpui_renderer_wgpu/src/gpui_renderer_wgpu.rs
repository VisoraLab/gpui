#![doc = include_str!("../README.md")]

mod cosmic_text_system;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod dma_buf;
#[cfg(target_os = "android")]
mod hardware_buffer;
mod wgpu_atlas;
mod wgpu_context;
mod wgpu_renderer;

pub use cosmic_text_system::*;
pub use wgpu;
pub use wgpu_atlas::*;
pub use wgpu_context::*;
#[cfg(all(not(target_family = "wasm"), any(test, feature = "headless-renderer")))]
pub use wgpu_renderer::WgpuHeadlessRenderer;
pub use wgpu_renderer::{GpuContext, OverlaidSurface, WgpuRenderer, WgpuSurfaceConfig};

/// The pictures that surfaces show on this platform, and what makes them textures.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use {dma_buf::DmaBufTextures as SurfaceTextures, gpui::DmaBufFrame as SurfaceFrame};
#[cfg(target_os = "android")]
use {
    gpui::HardwareBufferFrame as SurfaceFrame,
    hardware_buffer::HardwareBufferTextures as SurfaceTextures,
};
