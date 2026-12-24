//! Imports [`HardwareBufferFrame`]s, Android's shared GPU memory, without copying them
//! through main memory.
//!
//! Video decoders write to these buffers in layouts of their own, such as compressed
//! YCbCr, that Vulkan names by an opaque "external format". It only samples them through
//! a YCbCr conversion sampler, which wgpu does not have. So a small render pass, written
//! against Vulkan directly, converts each frame once into a luma and a chroma texture at
//! full size, both owned by wgpu, which the surface shader then draws like dma-bufs.
//!
//! Vulkan drivers may refuse layouts that their GPU knows: [`gles`] then copies the
//! buffer, through OpenGL ES, to an RGBA one that Vulkan samples.
//!
//! The SPIR-V comes from the GLSL next to this file, built with the `glslc` of the
//! Android NDK (`$ANDROID_NDK_HOME/shader-tools/<host>/glslc`):
//!
//! ```sh
//! glslc -O -o hardware_buffer.vert.spv hardware_buffer.vert
//! glslc -O -o hardware_buffer.frag.spv hardware_buffer.frag
//! ```

use anyhow::{Context as _, Result};
use ash::vk;
use gpui::HardwareBufferFrame;
use gpui_util::collections::FxHashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use wgpu::hal::{self, Device as _, api::Vulkan};

mod gles;

const VERTEX_SHADER: &[u8] = include_bytes!("hardware_buffer.vert.spv");
const FRAGMENT_SHADER: &[u8] = include_bytes!("hardware_buffer.frag.spv");
/// The textures the conversion writes, as wgpu and Vulkan name them.
const TARGET_FORMATS: [(wgpu::TextureFormat, vk::Format); 2] = [
    (wgpu::TextureFormat::R8Unorm, vk::Format::R8_UNORM),
    (wgpu::TextureFormat::Rg8Unorm, vk::Format::R8G8_UNORM),
];
/// The device extensions that importing hardware buffers needs, beyond Vulkan 1.1.
const EXTENSIONS: [&std::ffi::CStr; 2] = [
    ash::android::external_memory_android_hardware_buffer::NAME,
    ash::ext::queue_family_foreign::NAME,
];

struct ImportedFrame {
    frame: Arc<HardwareBufferFrame>,
    /// Luma, then chroma.
    views: [wgpu::TextureView; 2],
    /// What converting the frame needs, until it is recorded.
    conversion: Option<Conversion>,
}

/// The frames of the current scene, as textures.
#[derive(Default)]
pub(crate) struct HardwareBufferTextures {
    frames: Vec<ImportedFrame>,
    /// Created by the first import.
    shared: Option<Shared>,
    converters: FxHashMap<ConverterKey, Converter>,
    /// Conversions recorded, to keep until the GPU has run them.
    recorded: Vec<Conversion>,
    /// Copies the buffers that Vulkan cannot sample.
    gles: Gles,
}

/// Whether OpenGL ES can copy the buffers that Vulkan cannot sample.
#[derive(Default)]
enum Gles {
    /// No buffer has needed it yet.
    #[default]
    Untried,
    Ready(gles::Gles),
    /// It could not be prepared: such buffers are refused.
    Unavailable,
}

/// What converting any frame needs.
struct Shared {
    device: ash::Device,
    buffers: ash::android::external_memory_android_hardware_buffer::Device,
    queue_family: u32,
    render_pass: vk::RenderPass,
    vertex: vk::ShaderModule,
    fragment: vk::ShaderModule,
}

/// What a [`Converter`] depends on: the layout of the buffers, and how to sample them.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ConverterKey {
    format: vk::Format,
    sampler: Sampler,
}

/// How a [`Converter`] samples its buffers.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Sampler {
    /// Through a YCbCr conversion, which keeps the values: a buffer of the producer.
    Ycbcr {
        external_format: u64,
        components: [vk::ComponentSwizzle; 4],
        x_chroma: vk::ChromaLocation,
        y_chroma: vk::ChromaLocation,
        filter: vk::Filter,
    },
    /// As it is: an RGBA copy of [`gles`], already in the order of the conversion.
    Rgba,
}

/// The buffer that Vulkan imports for a frame.
enum Imported<'a> {
    /// That of the producer.
    Frame(&'a ndk::hardware_buffer::HardwareBuffer),
    /// A copy, which Vulkan can sample.
    Copy(gles::Copied),
}

/// Converts the buffers of one layout. The conversion is part of the sampler, which
/// is part of the descriptor set layout, hence of the pipeline.
struct Converter {
    /// Null for [`Sampler::Rgba`].
    conversion: vk::SamplerYcbcrConversion,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

/// The Vulkan objects that convert one frame. They must live until the GPU has run
/// the conversion, or be dropped before it is recorded.
struct Conversion {
    device: ash::Device,
    /// Keeps the buffer, and the producer from writing to it.
    _frame: Arc<HardwareBufferFrame>,
    /// The copy that Vulkan imports instead, if any.
    _copy: Option<gles::Copied>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    targets: [vk::ImageView; 2],
    framebuffer: vk::Framebuffer,
    pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    extent: vk::Extent2D,
    /// See `Crop` in the vertex shader.
    scale: [f32; 2],
}

/// Opens a device that can import hardware buffers, if the adapter can. Returns `None`
/// for wgpu to open one as usual otherwise.
pub(crate) fn open_device(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Option<Result<(wgpu::Device, wgpu::Queue)>> {
    let open = {
        // SAFETY: the adapter is only used to open a device, and outlives the guard.
        let adapter = unsafe { adapter.as_hal::<Vulkan>() }?;
        let capabilities = adapter.physical_device_capabilities();
        if capabilities.properties().api_version < vk::API_VERSION_1_1
            || !EXTENSIONS
                .iter()
                .all(|name| capabilities.supports_extension(name))
        {
            log::info!("this GPU cannot import hardware buffers");
            return None;
        }
        let mut supported = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default();
        let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut supported);
        // SAFETY: the physical device belongs to this instance, which is Vulkan 1.1.
        unsafe {
            adapter
                .shared_instance()
                .raw_instance()
                .get_physical_device_features2(adapter.raw_physical_device(), &mut features)
        };
        if supported.sampler_ycbcr_conversion == vk::FALSE {
            log::info!("this GPU has no YCbCr conversion: it cannot import hardware buffers");
            return None;
        }
        let mut ycbcr = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default()
            .sampler_ycbcr_conversion(true);
        let callback = enable_hardware_buffers(&mut ycbcr);
        // SAFETY: the callback only adds extensions and a feature that the device has,
        // checked above, and turns nothing off.
        unsafe {
            adapter.open_with_callback(
                desc.required_features,
                &desc.required_limits,
                &desc.memory_hints,
                Some(callback),
            )
        }
    };
    let open = match open {
        Ok(open) => open,
        Err(error) => {
            log::warn!("cannot open a device that imports hardware buffers: {error}");
            return None;
        }
    };
    // SAFETY: the device was opened from this adapter, with the features and limits
    // of `desc`.
    let device = unsafe { adapter.create_device_from_hal(open, desc) };
    Some(device.context("cannot create the wgpu device"))
}

impl HardwareBufferTextures {
    /// Imports `frame` before the scene that shows it.
    ///
    /// Only a drawn scene forgets frames, and a hidden window draws none: this would
    /// keep each frame of a video, and with it the producer's memory. The latest frame
    /// is enough, since drawing imports those that are missing.
    pub(crate) fn prepare(
        &mut self,
        device: &wgpu::Device,
        frame: &Arc<HardwareBufferFrame>,
    ) -> Result<()> {
        self.frames.retain(|imported| {
            imported.conversion.is_none() || Arc::ptr_eq(&imported.frame, frame)
        });
        self.import(device, frame)
    }

    /// Imports `frame`, unless it already is.
    pub(crate) fn import(
        &mut self,
        device: &wgpu::Device,
        frame: &Arc<HardwareBufferFrame>,
    ) -> Result<()> {
        if self.views(frame).is_some() {
            return Ok(());
        }
        if self.shared.is_none() {
            self.shared = Some(Shared::new(device)?);
        }
        let Some(shared) = &self.shared else {
            unreachable!("created above");
        };

        let mut imported = Imported::Frame(frame.buffer.get());
        let (mut format, mut allocation_size, mut memory_types) =
            shared.properties(imported.buffer())?;
        if !format
            .format_features
            .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
        {
            let refused = || {
                anyhow::anyhow!(
                    "this GPU cannot sample hardware buffers of format {:?} ({:#x})",
                    format.format,
                    format.external_format
                )
            };
            let Some(gles) = self.gles.get() else {
                return Err(refused());
            };
            let copy = gles
                .copy(frame.buffer.get())
                .map_err(|error| error.context(refused()))?;
            (format, allocation_size, memory_types) = shared.properties(copy.buffer())?;
            anyhow::ensure!(
                format
                    .format_features
                    .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE),
                "this GPU cannot sample RGBA hardware buffers"
            );
            imported = Imported::Copy(copy);
        }
        let buffer = imported.buffer();
        let description = buffer.describe();
        let (width, height) = (
            u32::try_from(frame.size.width.0)?,
            u32::try_from(frame.size.height.0)?,
        );
        let limit = device.limits().max_texture_dimension_2d;
        anyhow::ensure!(
            (1..=limit.min(description.width)).contains(&width)
                && (1..=limit.min(description.height)).contains(&height),
            "unsupported hardware buffer size: {width}x{height} in {}x{}",
            description.width,
            description.height
        );
        let key = match imported {
            Imported::Frame(_) => ConverterKey::new(&format, frame.chroma_offset),
            Imported::Copy(_) => ConverterKey {
                format: format.format,
                sampler: Sampler::Rgba,
            },
        };
        let converter = match self.converters.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(shared.converter(&key)?),
        };

        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let mut conversion = Conversion {
            device: shared.device.clone(),
            _frame: Arc::clone(frame),
            _copy: None,
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            targets: [vk::ImageView::null(); 2],
            framebuffer: vk::Framebuffer::null(),
            pipeline: converter.pipeline,
            pipeline_layout: converter.pipeline_layout,
            extent: vk::Extent2D { width, height },
            scale: [
                width as f32 / description.width as f32,
                height as f32 / description.height as f32,
            ],
        };
        // SAFETY: every object is created on this device, from valid descriptions, and
        // stored at once in `conversion`, which destroys it if anything below fails.
        // The buffer outlives them: `conversion` holds the frame.
        // SAFETY: every object is created on this device, from valid descriptions, and
        // stored at once in `conversion`, which destroys it if anything below fails.
        // The buffer outlives them: `conversion` holds the frame. The targets are
        // written by the conversion, recorded before anything draws them.
        let views = unsafe {
            conversion.import(
                shared,
                converter,
                &key,
                &format,
                buffer.as_ptr().cast(),
                [description.width, description.height],
                allocation_size,
                memory_types,
            )?;
            let [
                (luma_format, raw_luma_format),
                (chroma_format, raw_chroma_format),
            ] = TARGET_FORMATS;
            let (luma, raw_luma) = create_target(device, size, luma_format)?;
            let (chroma, raw_chroma) = create_target(device, size, chroma_format)?;
            // The textures outlive the conversion: wgpu frees them once the commands
            // that draw them, submitted after the conversion, have run.
            conversion.attach(
                shared,
                [(raw_luma, raw_luma_format), (raw_chroma, raw_chroma_format)],
            )?;
            [luma, chroma]
                .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()))
        };
        if let Imported::Copy(copy) = imported {
            conversion._copy = Some(copy);
        }
        self.frames.push(ImportedFrame {
            frame: Arc::clone(frame),
            views,
            conversion: Some(conversion),
        });
        Ok(())
    }

    pub(crate) fn views(
        &self,
        frame: &Arc<HardwareBufferFrame>,
    ) -> Option<&[wgpu::TextureView; 2]> {
        self.frames
            .iter()
            .find(|imported| Arc::ptr_eq(&imported.frame, frame))
            .map(|imported| &imported.views)
    }

    /// How far to move from where luma is sampled to sample chroma, in texture
    /// coordinates: nowhere, since the conversion samples chroma at each pixel.
    pub(crate) fn chroma_offset(_frame: &HardwareBufferFrame) -> [f32; 2] {
        [0.0, 0.0]
    }

    /// Forgets the frames for which `keep` is false.
    pub(crate) fn retain(&mut self, keep: impl Fn(&Arc<HardwareBufferFrame>) -> bool) {
        self.frames.retain(|imported| keep(&imported.frame));
    }

    /// The commands that convert newly imported frames, to run before drawing them.
    pub(crate) fn acquire(&mut self, device: &wgpu::Device) -> Option<wgpu::CommandBuffer> {
        let shared = self.shared.as_ref()?;
        let conversions: Vec<_> = self
            .frames
            .iter_mut()
            .filter_map(|imported| imported.conversion.take())
            .collect();
        if conversions.is_empty() {
            return None;
        }
        // Raw commands cannot be mixed with others in the same encoder.
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("hardware_buffer_conversion"),
        });
        // SAFETY: the command buffer is being recorded, outside of any render pass,
        // and belongs to the device of `shared`. The objects it names live until the GPU
        // has run it: `submitted` keeps them.
        unsafe {
            encoder.as_hal_mut::<Vulkan, _, _>(|encoder| {
                if let Some(encoder) = encoder {
                    for conversion in &conversions {
                        conversion.record(shared, encoder.raw_handle());
                    }
                }
            });
        }
        self.recorded.extend(conversions);
        Some(encoder.finish())
    }

    /// To be called after submitting the commands of [`Self::acquire`]: keeps what they
    /// use until the GPU has run them.
    pub(crate) fn submitted(&mut self, queue: &wgpu::Queue) {
        if self.recorded.is_empty() {
            return;
        }
        let recorded = std::mem::take(&mut self.recorded);
        queue.on_submitted_work_done(move || drop(recorded));
    }
}

impl Drop for HardwareBufferTextures {
    fn drop(&mut self) {
        let Some(shared) = self.shared.take() else {
            return;
        };
        // SAFETY: waiting has no requirement. Once idle, the GPU uses none of what is
        // destroyed below, all created on this device.
        unsafe {
            if let Err(error) = shared.device.device_wait_idle() {
                log::error!("cannot wait for the GPU before freeing conversions: {error}");
            }
            self.frames.clear();
            self.recorded.clear();
            for (_, converter) in self.converters.drain() {
                converter.destroy(&shared.device);
            }
            shared.destroy();
        }
    }
}

impl Gles {
    /// Prepares OpenGL ES the first time, and remembers if it cannot be.
    fn get(&mut self) -> Option<&gles::Gles> {
        if let Self::Untried = self {
            *self = match gles::Gles::new() {
                Ok(gles) => Self::Ready(gles),
                Err(error) => {
                    log::info!("cannot copy hardware buffers through OpenGL ES: {error:#}");
                    Self::Unavailable
                }
            };
        }
        match self {
            Self::Ready(gles) => Some(gles),
            Self::Untried | Self::Unavailable => None,
        }
    }
}

impl Imported<'_> {
    fn buffer(&self) -> &ndk::hardware_buffer::HardwareBuffer {
        match self {
            Self::Frame(buffer) => buffer,
            Self::Copy(copy) => copy.buffer(),
        }
    }
}

impl Shared {
    fn new(device: &wgpu::Device) -> Result<Self> {
        // SAFETY: the raw device is cloned, not destroyed: wgpu owns it.
        let hal_device =
            unsafe { device.as_hal::<Vulkan>() }.context("hardware buffers need Vulkan")?;
        let enabled = hal_device.enabled_device_extensions();
        anyhow::ensure!(
            EXTENSIONS.iter().all(|name| enabled.contains(name)),
            "this device cannot import hardware buffers"
        );
        let raw = hal_device.raw_device().clone();
        let buffers = ash::android::external_memory_android_hardware_buffer::Device::new(
            hal_device.shared_instance().raw_instance(),
            &raw,
        );
        let attachments = TARGET_FORMATS.map(|(_, format)| {
            vk::AttachmentDescription::default()
                .format(format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                // What wgpu expects of a texture in the `RESOURCE` state.
                .final_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        });
        let references = [0, 1].map(|attachment| {
            vk::AttachmentReference::default()
                .attachment(attachment)
                .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        });
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&references)];
        let dependencies = [
            vk::SubpassDependency::default()
                .src_subpass(vk::SUBPASS_EXTERNAL)
                .dst_subpass(0)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE),
            // The surface shader samples the targets in the next command buffer.
            vk::SubpassDependency::default()
                .src_subpass(0)
                .dst_subpass(vk::SUBPASS_EXTERNAL)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::FRAGMENT_SHADER)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ),
        ];
        let info = vk::RenderPassCreateInfo::default()
            .attachments(&attachments)
            .subpasses(&subpasses)
            .dependencies(&dependencies);
        let mut shared = Self {
            buffers,
            queue_family: hal_device.queue_family_index(),
            render_pass: vk::RenderPass::null(),
            vertex: vk::ShaderModule::null(),
            fragment: vk::ShaderModule::null(),
            device: raw,
        };
        // SAFETY: the descriptions are valid, and each object is stored at once in
        // `shared`, which destroys it if a later one fails.
        unsafe {
            let result = (|| {
                shared.render_pass = shared.device.create_render_pass(&info, None)?;
                shared.vertex = shader(&shared.device, VERTEX_SHADER)?;
                shared.fragment = shader(&shared.device, FRAGMENT_SHADER)?;
                anyhow::Ok(())
            })();
            if let Err(error) = result {
                shared.destroy();
                return Err(error.context("cannot prepare the conversion of hardware buffers"));
            }
        }
        Ok(shared)
    }

    /// How Vulkan sees `buffer`: its format, the size of its memory and the memory
    /// types that can hold it.
    fn properties(
        &self,
        buffer: &ndk::hardware_buffer::HardwareBuffer,
    ) -> Result<(
        vk::AndroidHardwareBufferFormatPropertiesANDROID<'static>,
        vk::DeviceSize,
        u32,
    )> {
        let mut format = vk::AndroidHardwareBufferFormatPropertiesANDROID::default();
        let (allocation_size, memory_types) = {
            let mut properties =
                vk::AndroidHardwareBufferPropertiesANDROID::default().push_next(&mut format);
            // SAFETY: the buffer is valid while borrowed, and the extension is enabled
            // (`Shared::new`).
            unsafe {
                self.buffers
                    .get_android_hardware_buffer_properties(buffer.as_ptr().cast(), &mut properties)
            }
            .context("cannot read the properties of a hardware buffer")?;
            (properties.allocation_size, properties.memory_type_bits)
        };
        Ok((format, allocation_size, memory_types))
    }

    /// Creates what converts buffers described by `key`.
    fn converter(&self, key: &ConverterKey) -> Result<Converter> {
        let device = &self.device;
        let mut converter = Converter {
            conversion: vk::SamplerYcbcrConversion::null(),
            sampler: vk::Sampler::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
        };
        // SAFETY: the descriptions are valid: the conversion only uses what the format
        // supports (`ConverterKey::new`). Each object is stored at once in `converter`,
        // which destroys it if a later one fails.
        let result = unsafe {
            (|| {
                let filter = match key.sampler {
                    Sampler::Ycbcr {
                        external_format,
                        components: [r, g, b, a],
                        x_chroma,
                        y_chroma,
                        filter,
                    } => {
                        let mut external =
                            vk::ExternalFormatANDROID::default().external_format(external_format);
                        let info = vk::SamplerYcbcrConversionCreateInfo::default()
                            .format(key.format)
                            // Keeps the values: the surface shader applies the frame's
                            // matrix.
                            .ycbcr_model(vk::SamplerYcbcrModelConversion::RGB_IDENTITY)
                            .ycbcr_range(vk::SamplerYcbcrRange::ITU_FULL)
                            .components(vk::ComponentMapping { r, g, b, a })
                            .x_chroma_offset(x_chroma)
                            .y_chroma_offset(y_chroma)
                            .chroma_filter(filter)
                            .force_explicit_reconstruction(false)
                            .push_next(&mut external);
                        converter.conversion =
                            device.create_sampler_ycbcr_conversion(&info, None)?;
                        filter
                    }
                    // The copy has the size of the targets: each pixel samples its own.
                    Sampler::Rgba => vk::Filter::NEAREST,
                };

                let mut conversion =
                    vk::SamplerYcbcrConversionInfo::default().conversion(converter.conversion);
                let mut info = vk::SamplerCreateInfo::default()
                    .mag_filter(filter)
                    .min_filter(filter)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
                if converter.conversion != vk::SamplerYcbcrConversion::null() {
                    info = info.push_next(&mut conversion);
                }
                converter.sampler = device.create_sampler(&info, None)?;

                let samplers = [converter.sampler];
                let bindings = [vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                    .immutable_samplers(&samplers)];
                converter.set_layout = device.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )?;

                let set_layouts = [converter.set_layout];
                let push_constants = [vk::PushConstantRange::default()
                    .stage_flags(vk::ShaderStageFlags::VERTEX)
                    .size(std::mem::size_of::<[f32; 2]>() as u32)];
                converter.pipeline_layout = device.create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&set_layouts)
                        .push_constant_ranges(&push_constants),
                    None,
                )?;

                let stages = [
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::VERTEX)
                        .module(self.vertex)
                        .name(c"main"),
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::FRAGMENT)
                        .module(self.fragment)
                        .name(c"main"),
                ];
                let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
                let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
                    .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
                let viewport = vk::PipelineViewportStateCreateInfo::default()
                    .viewport_count(1)
                    .scissor_count(1);
                let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
                    .polygon_mode(vk::PolygonMode::FILL)
                    .cull_mode(vk::CullModeFlags::NONE)
                    .line_width(1.0);
                let multisample = vk::PipelineMultisampleStateCreateInfo::default()
                    .rasterization_samples(vk::SampleCountFlags::TYPE_1);
                let blend = [
                    vk::ColorComponentFlags::R,
                    vk::ColorComponentFlags::R | vk::ColorComponentFlags::G,
                ]
                .map(|mask| {
                    vk::PipelineColorBlendAttachmentState::default().color_write_mask(mask)
                });
                let color_blend =
                    vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend);
                let dynamic = vk::PipelineDynamicStateCreateInfo::default()
                    .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
                let info = vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vertex_input)
                    .input_assembly_state(&input_assembly)
                    .viewport_state(&viewport)
                    .rasterization_state(&rasterization)
                    .multisample_state(&multisample)
                    .color_blend_state(&color_blend)
                    .dynamic_state(&dynamic)
                    .layout(converter.pipeline_layout)
                    .render_pass(self.render_pass)
                    .subpass(0);
                converter.pipeline = device
                    .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
                    .map_err(|(_, error)| error)?[0];
                anyhow::Ok(())
            })()
        };
        match result {
            Ok(()) => Ok(converter),
            Err(error) => {
                // SAFETY: nothing uses the objects yet.
                unsafe { converter.destroy(device) };
                Err(error.context("cannot prepare the conversion of a hardware buffer"))
            }
        }
    }

    /// # Safety
    ///
    /// The GPU must not use anything created by `self` any more.
    unsafe fn destroy(self) {
        // SAFETY: the caller guarantees it. Null handles are ignored.
        unsafe {
            self.device.destroy_shader_module(self.fragment, None);
            self.device.destroy_shader_module(self.vertex, None);
            self.device.destroy_render_pass(self.render_pass, None);
        }
    }
}

impl ConverterKey {
    /// Samples the buffers described by `format` as closely to `chroma_offset` (see
    /// [`HardwareBufferFrame::chroma_offset`]) as they allow.
    fn new(
        format: &vk::AndroidHardwareBufferFormatPropertiesANDROID<'_>,
        chroma_offset: [f32; 2],
    ) -> Self {
        let features = format.format_features;
        let location = |offset: f32, suggested: vk::ChromaLocation| {
            let cosited = features.contains(vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES);
            let midpoint = features.contains(vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES);
            match (offset >= 0.25, cosited, midpoint) {
                (true, true, _) => vk::ChromaLocation::COSITED_EVEN,
                (false, _, true) => vk::ChromaLocation::MIDPOINT,
                _ => suggested,
            }
        };
        let linear =
            features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER);
        let vk::ComponentMapping { r, g, b, a } = format.sampler_ycbcr_conversion_components;
        Self {
            format: format.format,
            sampler: Sampler::Ycbcr {
                external_format: if format.format == vk::Format::UNDEFINED {
                    format.external_format
                } else {
                    0
                },
                components: [r, g, b, a],
                x_chroma: location(chroma_offset[0], format.suggested_x_chroma_offset),
                y_chroma: location(chroma_offset[1], format.suggested_y_chroma_offset),
                filter: if linear {
                    vk::Filter::LINEAR
                } else {
                    vk::Filter::NEAREST
                },
            },
        }
    }
}

impl Converter {
    /// # Safety
    ///
    /// The GPU must not use the converter any more.
    unsafe fn destroy(&self, device: &ash::Device) {
        // SAFETY: the caller guarantees it. Null handles are ignored.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_sampler(self.sampler, None);
            device.destroy_sampler_ycbcr_conversion(self.conversion, None);
        }
    }
}

impl Conversion {
    /// Creates the image of the buffer, and what samples it.
    ///
    /// # Safety
    ///
    /// `buffer` must be that of the frame, described by `format`, `size`,
    /// `allocation_size` and `memory_types`, and `converter` made for `key`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn import(
        &mut self,
        shared: &Shared,
        converter: &Converter,
        key: &ConverterKey,
        format: &vk::AndroidHardwareBufferFormatPropertiesANDROID<'_>,
        buffer: *mut vk::AHardwareBuffer,
        size: [u32; 2],
        allocation_size: vk::DeviceSize,
        memory_types: u32,
    ) -> Result<()> {
        let device = &shared.device;
        let external_format = match key.sampler {
            Sampler::Ycbcr {
                external_format, ..
            } => external_format,
            Sampler::Rgba => 0,
        };
        let mut external = vk::ExternalFormatANDROID::default().external_format(external_format);
        let mut external_memory = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::ANDROID_HARDWARE_BUFFER_ANDROID);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format.format)
            .extent(vk::Extent3D {
                width: size[0],
                height: size[1],
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external_memory)
            .push_next(&mut external);
        // SAFETY: see the caller's guarantees. Each object is stored in `self`.
        unsafe {
            self.image = device.create_image(&info, None)?;

            anyhow::ensure!(memory_types != 0, "no memory type for this hardware buffer");
            let mut import = vk::ImportAndroidHardwareBufferInfoANDROID::default().buffer(buffer);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(self.image);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(allocation_size)
                .memory_type_index(memory_types.trailing_zeros())
                .push_next(&mut import)
                .push_next(&mut dedicated);
            self.memory = device.allocate_memory(&info, None)?;
            device.bind_image_memory(self.image, self.memory, 0)?;

            let mut conversion =
                vk::SamplerYcbcrConversionInfo::default().conversion(converter.conversion);
            let mut info = vk::ImageViewCreateInfo::default()
                .image(self.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format.format)
                .subresource_range(color_range());
            if converter.conversion != vk::SamplerYcbcrConversion::null() {
                info = info.push_next(&mut conversion);
            }
            self.view = device.create_image_view(&info, None)?;

            // Some GPUs need a descriptor per plane for a YCbCr image.
            let sizes = [vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(3)];
            self.pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )?;
            let layouts = [converter.set_layout];
            self.set = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.pool)
                    .set_layouts(&layouts),
            )?[0];
            let images = [vk::DescriptorImageInfo::default()
                .image_view(self.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let write = vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&images);
            device.update_descriptor_sets(&[write], &[]);
        }
        Ok(())
    }

    /// Creates what writes to `targets`, the images of the luma and chroma textures.
    ///
    /// # Safety
    ///
    /// The images must belong to the device of `shared`, have the size of the frame,
    /// and outlive `self`.
    unsafe fn attach(
        &mut self,
        shared: &Shared,
        targets: [(vk::Image, vk::Format); 2],
    ) -> Result<()> {
        let device = &shared.device;
        // SAFETY: see the caller's guarantees. Each object is stored in `self`.
        unsafe {
            for (view, (image, format)) in self.targets.iter_mut().zip(targets) {
                let info = vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(color_range());
                *view = device.create_image_view(&info, None)?;
            }
            let info = vk::FramebufferCreateInfo::default()
                .render_pass(shared.render_pass)
                .attachments(&self.targets)
                .width(self.extent.width)
                .height(self.extent.height)
                .layers(1);
            self.framebuffer = device.create_framebuffer(&info, None)?;
        }
        Ok(())
    }

    /// Records the conversion in `commands`.
    ///
    /// # Safety
    ///
    /// `commands` must be recording, outside of a render pass, on the device of
    /// `shared`, and run before `self` is dropped.
    unsafe fn record(&self, shared: &Shared, commands: vk::CommandBuffer) {
        let device = &shared.device;
        // The producer is not Vulkan. `GENERAL` keeps the content, which `UNDEFINED`
        // would allow to be discarded.
        let acquire = vk::ImageMemoryBarrier::default()
            .image(self.image)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .dst_queue_family_index(shared.queue_family)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .subresource_range(color_range());
        let area = vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: self.extent,
        };
        let viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: self.extent.width as f32,
            height: self.extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let begin = vk::RenderPassBeginInfo::default()
            .render_pass(shared.render_pass)
            .framebuffer(self.framebuffer)
            .render_area(area);
        let scale: Vec<u8> = self
            .scale
            .iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect();
        // SAFETY: see the caller's guarantees. The objects named are valid.
        unsafe {
            device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[acquire],
            );
            device.cmd_begin_render_pass(commands, &begin, vk::SubpassContents::INLINE);
            device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            device.cmd_set_viewport(commands, 0, &[viewport]);
            device.cmd_set_scissor(commands, 0, &[area]);
            device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[self.set],
                &[],
            );
            device.cmd_push_constants(
                commands,
                self.pipeline_layout,
                vk::ShaderStageFlags::VERTEX,
                0,
                &scale,
            );
            device.cmd_draw(commands, 3, 1, 0, 0);
            device.cmd_end_render_pass(commands);
        }
    }
}

impl Drop for Conversion {
    fn drop(&mut self) {
        // SAFETY: the GPU no longer uses these objects: either the conversion was never
        // recorded, or it has run (`HardwareBufferTextures::submitted`). Null handles are
        // ignored, and the descriptor set goes with its pool.
        unsafe {
            self.device.destroy_framebuffer(self.framebuffer, None);
            for view in self.targets {
                self.device.destroy_image_view(view, None);
            }
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device.destroy_image_view(self.view, None);
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

/// What [`open_device`] adds to wgpu's device: the extensions, and the YCbCr
/// conversion feature, `ycbcr`, which wgpu-hal does not add to the chain itself.
fn enable_hardware_buffers<'this>(
    ycbcr: &'this mut vk::PhysicalDeviceSamplerYcbcrConversionFeatures<'static>,
) -> Box<hal::vulkan::CreateDeviceCallback<'this>> {
    Box::new(
        move |args: hal::vulkan::CreateDeviceCallbackArgs<'_, '_, 'this>| {
            let ycbcr = ycbcr;
            args.extensions.extend(EXTENSIONS);
            *args.create_info = std::mem::take(args.create_info).push_next(ycbcr);
        },
    )
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

/// # Safety
///
/// `code` must be valid SPIR-V.
unsafe fn shader(device: &ash::Device, code: &[u8]) -> Result<vk::ShaderModule> {
    // `glslc` writes little-endian words.
    anyhow::ensure!(
        code.len().is_multiple_of(4),
        "SPIR-V is made of 32-bit words"
    );
    let words: Vec<u32> = code
        .chunks_exact(4)
        .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
        .collect();
    // SAFETY: the caller guarantees the code is valid.
    Ok(unsafe {
        device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)?
    })
}

/// A texture the conversion writes to and the surface shader samples, and its image.
///
/// # Safety
///
/// The texture must be written before wgpu uses it: it is created as already in the
/// `RESOURCE` state.
unsafe fn create_target(
    device: &wgpu::Device,
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
) -> Result<(wgpu::Texture, vk::Image)> {
    let usage = wgpu::TextureUses::COLOR_TARGET | wgpu::TextureUses::RESOURCE;
    // SAFETY: the description is valid, and the texture is handed to wgpu at once.
    unsafe {
        let hal_device = device
            .as_hal::<Vulkan>()
            .context("hardware buffers need Vulkan")?;
        let texture = hal_device.create_texture(&hal::TextureDescriptor {
            label: Some("hardware_buffer_plane"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            memory_flags: hal::MemoryFlags::empty(),
            view_formats: Vec::new(),
            texture_binding_view_dimension: None,
        })?;
        let image = texture.raw_handle();
        drop(hal_device);
        let texture = device.create_texture_from_hal::<Vulkan>(
            texture,
            &wgpu::TextureDescriptor {
                label: Some("hardware_buffer_plane"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
                texture_binding_view_dimension: None,
            },
            // The conversion leaves it in the layout of this state.
            wgpu::TextureUses::RESOURCE,
            true,
        );
        Ok((texture, image))
    }
}
