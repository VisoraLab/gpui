//! Imports [`DmaBufFrame`]s as textures, without copying them.
//!
//! This needs Vulkan. wgpu only imports single-plane dma-bufs, so luma and chroma
//! become two textures, which the surface shader combines.

use anyhow::{Context as _, Result};
use ash::vk;
use gpui::{DmaBufFormat, DmaBufFrame};
use gpui_util::collections::FxHashMap;
use std::sync::Arc;
use wgpu::hal::{self, api::Vulkan};

struct ImportedFrame {
    frame: Arc<DmaBufFrame>,
    textures: [wgpu::Texture; 2],
    views: [wgpu::TextureView; 2],
    /// Whether a barrier has made the memory available to this device.
    acquired: bool,
}

/// The frames of the current scene, as textures.
#[derive(Default)]
pub(crate) struct DmaBufTextures {
    frames: Vec<ImportedFrame>,
    /// Whether the device can sample a format with a given DRM modifier.
    importable: FxHashMap<(DmaBufFormat, u64), bool>,
}

impl DmaBufTextures {
    /// Imports `frame` before the scene that shows it.
    ///
    /// Only a drawn scene forgets frames, and a hidden window draws none: this would
    /// keep each frame of a video, and its file descriptors. The latest frame is
    /// enough, since drawing imports those that are missing.
    pub(crate) fn prepare(
        &mut self,
        device: &wgpu::Device,
        frame: &Arc<DmaBufFrame>,
    ) -> Result<()> {
        self.frames
            .retain(|imported| imported.acquired || Arc::ptr_eq(&imported.frame, frame));
        self.import(device, frame)
    }

    /// Imports `frame`, unless it already is.
    pub(crate) fn import(&mut self, device: &wgpu::Device, frame: &Arc<DmaBufFrame>) -> Result<()> {
        if self.views(frame).is_some() {
            return Ok(());
        }
        for plane in &frame.planes {
            let importable = *self
                .importable
                .entry((frame.format, plane.modifier))
                .or_insert_with(|| is_importable(device, frame.format, plane.modifier));
            anyhow::ensure!(
                importable,
                "this GPU cannot sample {:?} dma-bufs with modifier {:#x}",
                frame.format,
                plane.modifier
            );
        }
        let textures = [
            import_plane(device, frame, 0)?,
            import_plane(device, frame, 1)?,
        ];
        let views = textures
            .each_ref()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()));
        self.frames.push(ImportedFrame {
            frame: Arc::clone(frame),
            textures,
            views,
            acquired: false,
        });
        Ok(())
    }

    /// How far to move from where luma is sampled to sample chroma, in texture
    /// coordinates.
    pub(crate) fn chroma_offset(frame: &DmaBufFrame) -> [f32; 2] {
        [
            frame.chroma_offset[0] / frame.size.width.0 as f32,
            frame.chroma_offset[1] / frame.size.height.0 as f32,
        ]
    }

    pub(crate) fn views(&self, frame: &Arc<DmaBufFrame>) -> Option<&[wgpu::TextureView; 2]> {
        self.frames
            .iter()
            .find(|imported| Arc::ptr_eq(&imported.frame, frame))
            .map(|imported| &imported.views)
    }

    /// Forgets the frames for which `keep` is false.
    pub(crate) fn retain(&mut self, keep: impl Fn(&Arc<DmaBufFrame>) -> bool) {
        self.frames.retain(|imported| keep(&imported.frame));
    }

    /// The commands to run before the first use of newly imported frames.
    pub(crate) fn acquire(&mut self, device: &wgpu::Device) -> Option<wgpu::CommandBuffer> {
        if self.frames.iter().all(|imported| imported.acquired) {
            return None;
        }
        let mut barriers = Vec::new();
        for imported in self.frames.iter_mut().filter(|frame| !frame.acquired) {
            imported.acquired = true;
            for texture in &imported.textures {
                // SAFETY: the image is only named in a barrier, and `self.frames`
                // keeps it alive until the commands are submitted.
                let Some(image) = (unsafe {
                    texture
                        .as_hal::<Vulkan>()
                        .map(|texture| texture.raw_handle())
                }) else {
                    continue;
                };
                barriers.push(
                    vk::ImageMemoryBarrier::default()
                        .image(image)
                        // The producer is not Vulkan. `GENERAL` keeps the content,
                        // which `UNDEFINED` would allow to be discarded.
                        .old_layout(vk::ImageLayout::GENERAL)
                        // What wgpu expects of a texture in the `RESOURCE` state.
                        .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                        // SAFETY: only reads an index.
                        .dst_queue_family_index(unsafe {
                            device
                                .as_hal::<Vulkan>()
                                .map_or(0, |device| device.queue_family_index())
                        })
                        .dst_access_mask(vk::AccessFlags::SHADER_READ)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                );
            }
        }

        // Raw commands cannot be mixed with others in the same encoder.
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("dma_buf_acquire"),
        });
        // SAFETY: the command buffer is being recorded, outside of any render pass,
        // and belongs to `device`. The images are valid, see above.
        unsafe {
            let device = device.as_hal::<Vulkan>()?;
            encoder.as_hal_mut::<Vulkan, _, _>(|encoder| {
                if let Some(encoder) = encoder {
                    device.raw_device().cmd_pipeline_barrier(
                        encoder.raw_handle(),
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &barriers,
                    );
                }
            });
        }
        Some(encoder.finish())
    }

    /// To be called after submitting commands that use the frames: keeps them alive
    /// until the GPU has run these commands.
    pub(crate) fn submitted(&self, queue: &wgpu::Queue) {
        if self.frames.is_empty() {
            return;
        }
        let frames: Vec<_> = self
            .frames
            .iter()
            .map(|imported| Arc::clone(&imported.frame))
            .collect();
        queue.on_submitted_work_done(move || drop(frames));
    }
}

fn plane_format(format: DmaBufFormat, plane: usize) -> (wgpu::TextureFormat, vk::Format) {
    match (format, plane) {
        (DmaBufFormat::Nv12, 0) => (wgpu::TextureFormat::R8Unorm, vk::Format::R8_UNORM),
        (DmaBufFormat::Nv12, _) => (wgpu::TextureFormat::Rg8Unorm, vk::Format::R8G8_UNORM),
        (DmaBufFormat::P010, 0) => (wgpu::TextureFormat::R16Unorm, vk::Format::R16_UNORM),
        (DmaBufFormat::P010, _) => (wgpu::TextureFormat::Rg16Unorm, vk::Format::R16G16_UNORM),
    }
}

/// Whether the driver can sample both planes of a frame. Creating an image with a
/// modifier the driver does not know is undefined behavior, so this comes first.
fn is_importable(device: &wgpu::Device, format: DmaBufFormat, modifier: u64) -> bool {
    if format == DmaBufFormat::P010
        && !device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
    {
        return false;
    }
    // SAFETY: the device is only used for queries, and outlives them.
    let Some(device) = (unsafe { device.as_hal::<Vulkan>() }) else {
        return false; // OpenGL
    };
    let enabled = device.enabled_device_extensions();
    if ![
        ash::khr::external_memory_fd::NAME,
        ash::ext::external_memory_dma_buf::NAME,
        ash::ext::image_drm_format_modifier::NAME,
    ]
    .iter()
    .all(|name| enabled.contains(name))
    {
        return false;
    }
    (0..2).all(|plane| {
        let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(plane_format(format, plane).1)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .push_next(&mut modifier_info)
            .push_next(&mut external_info);
        let mut external = vk::ExternalImageFormatProperties::default();
        let mut properties = vk::ImageFormatProperties2::default().push_next(&mut external);
        // SAFETY: the physical device belongs to this instance, and the extensions
        // of the structures above are enabled.
        let supported = unsafe {
            device
                .shared_instance()
                .raw_instance()
                .get_physical_device_image_format_properties2(
                    device.raw_physical_device(),
                    &info,
                    &mut properties,
                )
        }
        .is_ok();
        supported
            && external
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
    })
}

fn import_plane(
    device: &wgpu::Device,
    frame: &DmaBufFrame,
    plane_index: usize,
) -> Result<wgpu::Texture> {
    let plane = &frame.planes[plane_index];
    let format = plane_format(frame.format, plane_index).0;
    let (width, height) = (
        u32::try_from(frame.size.width.0)?,
        u32::try_from(frame.size.height.0)?,
    );
    let limit = device.limits().max_texture_dimension_2d;
    anyhow::ensure!(
        (1..=limit).contains(&width) && (1..=limit).contains(&height),
        "unsupported dma-buf size: {width}x{height}"
    );
    let divisor = if plane_index == 0 { 1 } else { 2 };
    let size = wgpu::Extent3d {
        width: width.div_ceil(divisor),
        height: height.div_ceil(divisor),
        depth_or_array_layers: 1,
    };
    let fd = plane.fd.try_clone().context("cannot duplicate a dma-buf")?;
    // SAFETY: `is_importable` has checked the extensions, the format and the
    // modifier. `DmaBufFrame` describes the memory, and the descriptors match.
    unsafe {
        let texture = device
            .as_hal::<Vulkan>()
            .context("dma-bufs need Vulkan")?
            .texture_from_dmabuf_fd(
                fd,
                &hal::TextureDescriptor {
                    label: Some("dma_buf_plane"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUses::RESOURCE,
                    memory_flags: hal::MemoryFlags::empty(),
                    view_formats: Vec::new(),
                    texture_binding_view_dimension: None,
                },
                plane.modifier,
                plane.stride,
                plane.offset,
            )?;
        Ok(device.create_texture_from_hal::<Vulkan>(
            texture,
            &wgpu::TextureDescriptor {
                label: Some("dma_buf_plane"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            },
            wgpu::TextureUses::RESOURCE,
            true,
        ))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::WgpuContext;
    use gpui::{DevicePixels, DmaBufPlane, size};
    use std::os::fd::{FromRawFd as _, OwnedFd};

    const DRM_FORMAT_MOD_LINEAR: u64 = 0;

    /// GPU memory large enough for a small picture, as a dma-buf.
    fn dma_buf(device: &wgpu::Device) -> Result<OwnedFd> {
        // SAFETY: the memory is freed once exported, and the descriptor, which this
        // function owns, keeps what it stands for.
        unsafe {
            let device = device.as_hal::<Vulkan>().context("not Vulkan")?;
            let raw = device.raw_device();
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(1 << 20)
                .push_next(&mut export);
            let memory = raw.allocate_memory(&info, None)?;
            let external = ash::khr::external_memory_fd::Device::new(
                device.shared_instance().raw_instance(),
                raw,
            );
            let fd = external.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            );
            raw.free_memory(memory, None);
            Ok(OwnedFd::from_raw_fd(fd?))
        }
    }

    fn frame(device: &wgpu::Device) -> Result<Arc<DmaBufFrame>> {
        let fd = dma_buf(device)?;
        let plane = |fd, offset| DmaBufPlane {
            fd,
            modifier: DRM_FORMAT_MOD_LINEAR,
            offset,
            stride: 256,
        };
        Ok(Arc::new(DmaBufFrame {
            size: size(DevicePixels(64), DevicePixels(64)),
            format: DmaBufFormat::Nv12,
            planes: [plane(fd.try_clone()?, 0), plane(fd, 1 << 16)],
            color_matrix: [[0.0; 4]; 3],
            chroma_offset: [0.0; 2],
            position_matrix: [[0.0; 3]; 2],
            owner: Box::new(()),
        }))
    }

    #[test]
    fn frames_prepared_but_never_drawn_are_released() -> Result<()> {
        let Ok((context, _)) = WgpuContext::new_headless() else {
            eprintln!("skipping: no GPU");
            return Ok(());
        };
        let device = &context.device;
        if !is_importable(device, DmaBufFormat::Nv12, DRM_FORMAT_MOD_LINEAR) {
            eprintln!("skipping: this GPU cannot import dma-bufs");
            return Ok(());
        }
        let mut textures = DmaBufTextures::default();
        let drawn = frame(device)?;
        textures.prepare(device, &drawn)?;
        textures.acquire(device);

        let mut hidden = Vec::new();
        for _ in 0..5 {
            let frame = frame(device)?;
            textures.prepare(device, &frame)?;
            textures.prepare(device, &frame)?;
            hidden.push(Arc::downgrade(&frame));
        }
        let kept: Vec<_> = hidden.iter().map(|frame| frame.strong_count()).collect();
        assert_eq!(kept, [0, 0, 0, 0, 1], "only the latest one");
        assert!(textures.views(&drawn).is_some(), "it is still on screen");
        Ok(())
    }
}
