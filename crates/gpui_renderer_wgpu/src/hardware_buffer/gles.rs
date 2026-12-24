//! Copies hardware buffers that Vulkan cannot sample into ones it can, through OpenGL
//! ES.
//!
//! Some Vulkan drivers refuse layouts that the GLES driver of the same GPU samples, such
//! as the compressed 10-bit YCbCr of Qualcomm decoders on an Adreno 630: the system
//! compositor draws them through GLES. A render pass reads such a buffer as raw YCbCr,
//! without converting its colors (`GL_EXT_YUV_target`), and writes the values to an
//! RGBA buffer that Vulkan imports like any other. The values keep the order that the
//! YCbCr conversion of Vulkan gives: red is Cr, green Y and blue Cb.
//!
//! GLES is only loaded by the first buffer that needs it.

use anyhow::{Context as _, Result};
use glow::HasContext as _;
use gpui::HardwareBuffer;
use khronos_egl as egl;
use ndk::hardware_buffer::{HardwareBufferDesc, HardwareBufferRef, HardwareBufferUsage};
use ndk::hardware_buffer_format::HardwareBufferFormat;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

/// The extensions that the conversion needs.
const EGL_EXTENSIONS: [&str; 4] = [
    "EGL_KHR_image_base",
    "EGL_KHR_surfaceless_context",
    "EGL_ANDROID_image_native_buffer",
    "EGL_ANDROID_get_native_client_buffer",
];
const GL_EXTENSIONS: [&str; 2] = ["GL_OES_EGL_image_external_essl3", "GL_EXT_YUV_target"];
/// Buffers kept for the next frames, which usually have the same size.
const POOLED_BUFFERS: usize = 4;

const EGL_OPENGL_ES3_BIT: egl::Int = 0x40;
const EGL_NATIVE_BUFFER_ANDROID: egl::Enum = 0x3140;
const EGL_IMAGE_PRESERVED_KHR: egl::Int = 0x30D2;
const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;

const VERTEX_SHADER: &str = r"#version 300 es
// Draws a triangle that covers the whole target.
out vec2 position;

void main() {
    vec2 corner = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    position = corner;
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
";
const FRAGMENT_SHADER: &str = r"#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
#extension GL_EXT_YUV_target : require
precision highp float;

// Gives the values as they are: Y, Cb, Cr.
uniform __samplerExternal2DY2YEXT picture;

in vec2 position;
out vec4 color;

void main() {
    vec3 sampled = texture(picture, position).rgb;
    color = vec4(sampled.b, sampled.r, sampled.g, 1.0);
}
";

type GetNativeClientBuffer = unsafe extern "C" fn(buffer: *const c_void) -> *mut c_void;
type CreateImage = unsafe extern "C" fn(
    display: *mut c_void,
    context: *mut c_void,
    target: egl::Enum,
    buffer: *mut c_void,
    attributes: *const egl::Int,
) -> *mut c_void;
type DestroyImage = unsafe extern "C" fn(display: *mut c_void, image: *mut c_void) -> egl::Boolean;
type ImageTargetTexture = unsafe extern "C" fn(target: u32, image: *mut c_void);

/// A GLES context that copies hardware buffers, on the thread that renders.
pub(super) struct Gles {
    egl: egl::DynamicInstance<egl::EGL1_4>,
    display: egl::Display,
    context: egl::Context,
    gl: glow::Context,
    functions: Functions,
    program: glow::Program,
    vertex_array: glow::VertexArray,
    framebuffer: glow::Framebuffer,
    pool: Arc<Mutex<Vec<HardwareBuffer>>>,
}

/// The extension functions of EGL and GLES that `khronos-egl` and `glow` do not have.
struct Functions {
    get_native_client_buffer: GetNativeClientBuffer,
    create_image: CreateImage,
    destroy_image: DestroyImage,
    image_target_texture: ImageTargetTexture,
}

/// A copy made by [`Gles::copy`], in RGBA. Returns its buffer to the pool when dropped:
/// keep it until the GPU has finished reading it.
pub(super) struct Copied {
    buffer: Option<HardwareBuffer>,
    pool: Arc<Mutex<Vec<HardwareBuffer>>>,
}

/// Makes the context current until dropped, and destroys the images and textures made
/// meanwhile.
struct Current<'a> {
    gles: &'a Gles,
    images: Vec<*mut c_void>,
    textures: Vec<glow::Texture>,
}

impl Gles {
    /// Loads EGL and GLES, and prepares the copy. Fails if the GPU lacks an extension.
    pub(super) fn new() -> Result<Self> {
        // SAFETY: `libEGL.so` is the EGL of the system.
        let egl = unsafe { egl::DynamicInstance::<egl::EGL1_4>::load_required() }
            .context("cannot load EGL")?;
        // SAFETY: the default display is always valid to ask for.
        let display = unsafe { egl.get_display(egl::DEFAULT_DISPLAY) }.context("no EGL display")?;
        egl.initialize(display).context("cannot initialize EGL")?;
        let extensions = egl
            .query_string(Some(display), egl::EXTENSIONS)
            .context("cannot read the EGL extensions")?
            .to_string_lossy();
        if let Some(missing) = EGL_EXTENSIONS
            .iter()
            .find(|name| !extensions.split(' ').any(|extension| extension == **name))
        {
            anyhow::bail!("EGL lacks {missing}");
        }
        let functions = Functions::load(&egl)?;
        egl.bind_api(egl::OPENGL_ES_API)
            .context("cannot use OpenGL ES")?;
        let config = egl
            .choose_first_config(
                display,
                &[egl::RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT, egl::NONE],
            )
            .context("cannot choose an EGL configuration")?
            .context("no EGL configuration for OpenGL ES 3")?;
        let context = egl
            .create_context(
                display,
                config,
                None,
                &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
            )
            .context("cannot create an OpenGL ES 3 context")?;
        if let Err(error) = egl.make_current(display, None, None, Some(context)) {
            // Nothing else uses the context yet.
            egl.destroy_context(display, context).ok();
            return Err(error).context("cannot use the OpenGL ES context");
        }
        // SAFETY: the context is current, and the functions come from its EGL.
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| {
                name.to_str()
                    .ok()
                    .and_then(|name| egl.get_proc_address(name))
                    .map_or(std::ptr::null(), |function| function as *const c_void)
            })
        };
        // SAFETY: the context is current: GLES objects are created in it.
        let prepared = unsafe { prepare(&gl) };
        egl.make_current(display, None, None, None).ok();
        let (program, vertex_array, framebuffer) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                // Destroying the context deletes what it holds.
                egl.destroy_context(display, context).ok();
                return Err(error);
            }
        };
        log::info!("converting hardware buffers that Vulkan cannot sample through OpenGL ES");
        Ok(Self {
            egl,
            display,
            context,
            gl,
            functions,
            program,
            vertex_array,
            framebuffer,
            pool: Arc::default(),
        })
    }

    /// Copies `source`, which the producer has finished writing, to a buffer of the
    /// same size that Vulkan can sample. Waits for the GPU to finish.
    pub(super) fn copy(&self, source: &ndk::hardware_buffer::HardwareBuffer) -> Result<Copied> {
        let description = source.describe();
        let (width, height) = (description.width, description.height);
        let target = self.target(width, height)?;
        let copied = Copied {
            buffer: Some(HardwareBuffer::new(target)),
            pool: Arc::clone(&self.pool),
        };
        let target = copied.buffer();
        let mut current = self.make_current()?;
        let gl = &self.gl;
        // SAFETY: the context is current until `current` is dropped, which deletes the
        // images and textures made here. Both buffers outlive the copy, which is
        // finished when this returns.
        unsafe {
            let source = current.texture(GL_TEXTURE_EXTERNAL_OES, source)?;
            let target = current.texture(glow::TEXTURE_2D, target)?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(target),
                0,
            );
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            anyhow::ensure!(
                status == glow::FRAMEBUFFER_COMPLETE,
                "cannot draw to a hardware buffer: framebuffer status {status:#x}"
            );
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(source));
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vertex_array));
            gl.viewport(0, 0, i32::try_from(width)?, i32::try_from(height)?);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            // Vulkan reads the copy next.
            gl.finish();
            let error = gl.get_error();
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, None);
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                None,
                0,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            anyhow::ensure!(
                error == glow::NO_ERROR,
                "cannot copy a hardware buffer: OpenGL ES error {error:#x}"
            );
        }
        drop(current);
        Ok(copied)
    }

    /// A buffer of the pool of this size, or a new one.
    fn target(&self, width: u32, height: u32) -> Result<HardwareBufferRef> {
        let pooled = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.iter()
                .position(|buffer| {
                    let description = buffer.get().describe();
                    (description.width, description.height) == (width, height)
                })
                .map(|index| pool.swap_remove(index))
        };
        if let Some(buffer) = pooled {
            return Ok(buffer.get().acquire());
        }
        ndk::hardware_buffer::HardwareBuffer::allocate(HardwareBufferDesc {
            width,
            height,
            layers: 1,
            format: HardwareBufferFormat::R8G8B8A8_UNORM,
            usage: HardwareBufferUsage::GPU_SAMPLED_IMAGE | HardwareBufferUsage::GPU_COLOR_OUTPUT,
            stride: 0,
        })
        .with_context(|| format!("cannot allocate a hardware buffer of {width}x{height}"))
    }

    fn make_current(&self) -> Result<Current<'_>> {
        self.egl
            .make_current(self.display, None, None, Some(self.context))
            .context("cannot use the OpenGL ES context")?;
        Ok(Current {
            gles: self,
            images: Vec::new(),
            textures: Vec::new(),
        })
    }
}

impl Drop for Gles {
    fn drop(&mut self) {
        if let Ok(current) = self.make_current() {
            // SAFETY: the context is current, and the objects were created in it.
            unsafe {
                self.gl.delete_framebuffer(self.framebuffer);
                self.gl.delete_vertex_array(self.vertex_array);
                self.gl.delete_program(self.program);
            }
            drop(current);
        }
        if let Err(error) = self.egl.destroy_context(self.display, self.context) {
            log::warn!("cannot destroy the OpenGL ES context: {error}");
        }
    }
}

impl Functions {
    fn load(egl: &egl::DynamicInstance<egl::EGL1_4>) -> Result<Self> {
        let function = |name: &str| {
            egl.get_proc_address(name)
                .with_context(|| format!("EGL has no {name}"))
        };
        let get_native_client_buffer = function("eglGetNativeClientBufferANDROID")?;
        let create_image = function("eglCreateImageKHR")?;
        let destroy_image = function("eglDestroyImageKHR")?;
        let image_target_texture = function("glEGLImageTargetTexture2DOES")?;
        // SAFETY: EGL gives each function by its name, whose signature is that of its
        // extension. `extern "system"` is `extern "C"` on Android.
        unsafe {
            Ok(Self {
                get_native_client_buffer: std::mem::transmute::<
                    extern "system" fn(),
                    GetNativeClientBuffer,
                >(get_native_client_buffer),
                create_image: std::mem::transmute::<extern "system" fn(), CreateImage>(
                    create_image,
                ),
                destroy_image: std::mem::transmute::<extern "system" fn(), DestroyImage>(
                    destroy_image,
                ),
                image_target_texture: std::mem::transmute::<extern "system" fn(), ImageTargetTexture>(
                    image_target_texture,
                ),
            })
        }
    }
}

impl Copied {
    /// The copy, valid as long as `self`.
    pub(super) fn buffer(&self) -> &ndk::hardware_buffer::HardwareBuffer {
        let Some(buffer) = &self.buffer else {
            unreachable!("only taken when dropped");
        };
        buffer.get()
    }
}

impl Drop for Copied {
    fn drop(&mut self) {
        let Some(buffer) = self.buffer.take() else {
            return;
        };
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() >= POOLED_BUFFERS {
            pool.remove(0);
        }
        pool.push(buffer);
    }
}

impl Current<'_> {
    /// A texture of `buffer`, bound to `target`, deleted with `self`.
    ///
    /// # Safety
    ///
    /// `buffer` must outlive `self`.
    unsafe fn texture(
        &mut self,
        target: u32,
        buffer: &ndk::hardware_buffer::HardwareBuffer,
    ) -> Result<glow::Texture> {
        let gles = self.gles;
        let functions = &gles.functions;
        let attributes = [EGL_IMAGE_PRESERVED_KHR, egl::TRUE as egl::Int, egl::NONE];
        // SAFETY: the buffer is valid, and outlives the image (see the caller's
        // guarantees). The image is destroyed with `self`, after the texture.
        unsafe {
            let client = (functions.get_native_client_buffer)(buffer.as_ptr().cast());
            anyhow::ensure!(!client.is_null(), "EGL cannot use a hardware buffer");
            let image = (functions.create_image)(
                gles.display.as_ptr(),
                egl::NO_CONTEXT,
                EGL_NATIVE_BUFFER_ANDROID,
                client,
                attributes.as_ptr(),
            );
            anyhow::ensure!(
                !image.is_null(),
                "EGL cannot make an image of a hardware buffer: {:?}",
                gles.egl.get_error()
            );
            self.images.push(image);
            let texture = gles
                .gl
                .create_texture()
                .map_err(|error| anyhow::anyhow!("cannot create a texture: {error}"))?;
            self.textures.push(texture);
            let gl = &gles.gl;
            gl.bind_texture(target, Some(texture));
            (functions.image_target_texture)(target, image);
            for (parameter, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(target, parameter, value as i32);
            }
            gl.bind_texture(target, None);
            Ok(texture)
        }
    }
}

impl Drop for Current<'_> {
    fn drop(&mut self) {
        let gles = self.gles;
        // SAFETY: the context is still current, and these were made in it. The GPU no
        // longer uses them: the copy is finished, or failed.
        unsafe {
            for texture in self.textures.drain(..) {
                gles.gl.delete_texture(texture);
            }
            for image in self.images.drain(..) {
                (gles.functions.destroy_image)(gles.display.as_ptr(), image);
            }
        }
        gles.egl.make_current(gles.display, None, None, None).ok();
    }
}

/// Creates the program, vertex array and framebuffer of the copy.
///
/// # Safety
///
/// A context of `gl` must be current. It must check the extensions.
unsafe fn prepare(
    gl: &glow::Context,
) -> Result<(glow::Program, glow::VertexArray, glow::Framebuffer)> {
    let extensions = gl.supported_extensions();
    if let Some(missing) = GL_EXTENSIONS
        .iter()
        .find(|name| !extensions.contains(**name))
    {
        anyhow::bail!("OpenGL ES lacks {missing}");
    }
    // SAFETY: the caller guarantees a current context. Objects are deleted if a later
    // step fails.
    unsafe {
        let program = gl
            .create_program()
            .map_err(|error| anyhow::anyhow!("cannot create a program: {error}"))?;
        let mut shaders = Vec::new();
        let compiled = (|| {
            for (kind, source) in [
                (glow::VERTEX_SHADER, VERTEX_SHADER),
                (glow::FRAGMENT_SHADER, FRAGMENT_SHADER),
            ] {
                let shader = gl
                    .create_shader(kind)
                    .map_err(|error| anyhow::anyhow!("cannot create a shader: {error}"))?;
                shaders.push(shader);
                gl.shader_source(shader, source);
                gl.compile_shader(shader);
                anyhow::ensure!(
                    gl.get_shader_compile_status(shader),
                    "cannot compile the shader that copies hardware buffers: {}",
                    gl.get_shader_info_log(shader)
                );
                gl.attach_shader(program, shader);
            }
            gl.link_program(program);
            anyhow::ensure!(
                gl.get_program_link_status(program),
                "cannot link the program that copies hardware buffers: {}",
                gl.get_program_info_log(program)
            );
            gl.use_program(Some(program));
            let picture = gl.get_uniform_location(program, "picture");
            gl.uniform_1_i32(picture.as_ref(), 0);
            gl.use_program(None);
            let vertex_array = gl
                .create_vertex_array()
                .map_err(|error| anyhow::anyhow!("cannot create a vertex array: {error}"))?;
            match gl.create_framebuffer() {
                Ok(framebuffer) => Ok((vertex_array, framebuffer)),
                Err(error) => {
                    gl.delete_vertex_array(vertex_array);
                    Err(anyhow::anyhow!("cannot create a framebuffer: {error}"))
                }
            }
        })();
        for shader in shaders {
            gl.detach_shader(program, shader);
            gl.delete_shader(shader);
        }
        match compiled {
            Ok((vertex_array, framebuffer)) => Ok((program, vertex_array, framebuffer)),
            Err(error) => {
                gl.delete_program(program);
                Err(error)
            }
        }
    }
}
