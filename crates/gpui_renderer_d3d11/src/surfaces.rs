//! Draws [`D3d11Frame`]s: video pictures in textures of another device, opened here
//! without copying them.

use std::{collections::VecDeque, os::windows::io::AsRawHandle as _, os::windows::io::OwnedHandle};
use std::{slice, sync::Arc};

use anyhow::{Context as _, Result};
use gpui::{D3d11Frame, D3d11FrameFormat, PaintSurface};
use windows::Win32::{
    Foundation::{HANDLE, S_OK},
    Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, D3D11_SRV_DIMENSION_TEXTURE2DARRAY},
        Direct3D11::{
            D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_DEPTH_WRITE_MASK_ZERO, D3D11_QUERY_DESC,
            D3D11_QUERY_EVENT, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
            D3D11_TEX2D_ARRAY_SRV, D3D11_TEXTURE2D_DESC, ID3D11BlendState, ID3D11Buffer,
            ID3D11DepthStencilState, ID3D11Device, ID3D11Device1, ID3D11DeviceContext,
            ID3D11PixelShader, ID3D11Query, ID3D11SamplerState, ID3D11ShaderResourceView,
            ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::Common::{
            DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R8_UNORM,
            DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM,
        },
    },
};
use windows::core::Interface as _;

use crate::directx_renderer::{
    create_constant_buffer, create_depth_stencil_state, create_fragment_shader,
    create_opaque_blend_state, create_vertex_shader, set_pipeline_state,
    shader_resources::{ShaderModule, ShaderStage, shader_bytes},
    update_buffer,
};

/// Where the shader reads the luma, then the chroma. The slots before are those of the
/// paths, bound once for the whole scene.
const FIRST_PLANE_SLOT: u32 = 4;

/// Draws the surfaces of a renderer, and keeps what that needs from one scene to the next.
pub(crate) struct Surfaces {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
    params: Option<ID3D11Buffer>,
    textures: Vec<OpenedTexture>,
    /// The frames drawn by the scene being rendered.
    drawn: Vec<Arc<D3d11Frame>>,
    /// Those of the previous ones that the GPU may still be reading, oldest first. Each
    /// query tells when it is done.
    in_flight: VecDeque<(ID3D11Query, Vec<Arc<D3d11Frame>>)>,
}

/// The array of textures of a decoder, as seen by this device.
struct OpenedTexture {
    handle: Arc<OwnedHandle>,
    texture: ID3D11Texture2D,
    array_size: u32,
    /// The views of the pictures shown so far, by their index in the array.
    views: Vec<(u32, PlaneViews)>,
}

/// The luma plane, then the chroma plane.
type PlaneViews = [Option<ID3D11ShaderResourceView>; 2];

/// `SurfaceParams` in `shaders.hlsl`.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct SurfaceParams {
    bounds: [f32; 4],
    content_mask: [f32; 4],
    color_matrix: [[f32; 4]; 3],
    position_matrix: [[f32; 4]; 2],
    chroma_offset: [f32; 2],
    picture_scale: [f32; 2],
    luma_limit: [f32; 2],
    chroma_limit: [f32; 2],
}

impl SurfaceParams {
    fn new(surface: &PaintSurface) -> Self {
        let D3d11Frame {
            size,
            format: _,
            texture: _,
            texture_size,
            texture_index: _,
            color_matrix,
            chroma_offset,
            position_matrix,
            owner: _,
        } = &*surface.frame;
        let size = [size.width.0 as f32, size.height.0 as f32];
        let texture_size = [texture_size.width.0 as f32, texture_size.height.0 as f32];
        let in_texture =
            |position: [f32; 2]| [position[0] / texture_size[0], position[1] / texture_size[1]];
        let rectangle = |bounds: gpui::Bounds<gpui::ScaledPixels>| {
            [
                bounds.origin.x.as_f32(),
                bounds.origin.y.as_f32(),
                bounds.size.width.as_f32(),
                bounds.size.height.as_f32(),
            ]
        };
        Self {
            bounds: rectangle(surface.bounds),
            content_mask: rectangle(surface.content_mask.bounds),
            color_matrix: *color_matrix,
            position_matrix: position_matrix.map(|[x, y, one]| [x, y, one, 0.0]),
            chroma_offset: in_texture(*chroma_offset),
            picture_scale: in_texture(size),
            // The centers of the last texels of each plane. Past them, filtering would mix in
            // the padding that decoders leave around the picture.
            luma_limit: in_texture(size.map(|length| length - 0.5)),
            chroma_limit: in_texture(size.map(|length| (length / 2.0).ceil() * 2.0 - 1.0)),
        }
    }
}

impl Surfaces {
    pub(crate) fn new(device: &ID3D11Device) -> Result<Self> {
        let module = ShaderModule::Surface;
        Ok(Self {
            vertex: create_vertex_shader(device, shader_bytes(module, ShaderStage::Vertex)?)?,
            fragment: create_fragment_shader(device, shader_bytes(module, ShaderStage::Fragment)?)?,
            blend_state: create_opaque_blend_state(device)?,
            depth_stencil_state: create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ZERO)?,
            params: create_constant_buffer::<SurfaceParams>(device)?,
            textures: Vec::new(),
            drawn: Vec::new(),
            in_flight: VecDeque::new(),
        })
    }

    /// Makes `frame` readable by the shaders of `device`, unless it already is.
    pub(crate) fn prepare(
        &mut self,
        device: &ID3D11Device,
        frame: &D3d11Frame,
    ) -> Result<PlaneViews> {
        let index = self
            .textures
            .iter()
            .position(|opened| Arc::ptr_eq(&opened.handle, &frame.texture));
        let opened = match index {
            Some(index) => &mut self.textures[index],
            None => {
                self.textures.push(OpenedTexture::new(device, frame)?);
                self.textures.last_mut().context("texture missing")?
            }
        };
        opened.views(device, frame)
    }

    /// Draws `surface` at the current depth.
    pub(crate) fn draw(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        sampler: &Option<ID3D11SamplerState>,
        surface: &PaintSurface,
    ) -> Result<()> {
        let views = match self.prepare(device, &surface.frame) {
            Ok(views) => views,
            Err(error) => {
                // As documented by `Window::paint_surface`, which cannot tell.
                log::debug!("cannot draw a surface: {error:#}");
                return Ok(());
            }
        };
        let params = self.params.as_ref().context("surface params missing")?;
        update_buffer(context, params, &[SurfaceParams::new(surface)])?;
        set_pipeline_state(
            context,
            &[None],
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        // SAFETY: the slots match the shaders, and the context keeps what is bound alive.
        unsafe {
            context.VSSetConstantBuffers(2, Some(slice::from_ref(&self.params)));
            context.PSSetConstantBuffers(2, Some(slice::from_ref(&self.params)));
            context.PSSetSamplers(0, Some(slice::from_ref(sampler)));
            context.PSSetShaderResources(FIRST_PLANE_SLOT, Some(&views));
            context.DrawInstanced(4, 1, 0, 0);
            context.PSSetShaderResources(FIRST_PLANE_SLOT, Some(&[None, None]));
        }
        self.drawn.push(surface.frame.clone());
        Ok(())
    }

    /// To be called once a scene is drawn: releases the frames that the GPU has finished
    /// with, and holds those of this scene until it has.
    pub(crate) fn finish_scene(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<()> {
        self.release_finished(context);
        if !self.drawn.is_empty() {
            let desc = D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            };
            let mut query = None;
            // SAFETY: `query` is a valid place for the result.
            unsafe { device.CreateQuery(&desc, Some(&mut query)) }?;
            let query = query.context("query missing")?;
            // SAFETY: an event query only has an end.
            unsafe { context.End(&query) };
            self.in_flight
                .push_back((query, std::mem::take(&mut self.drawn)));
        }
        Ok(())
    }

    /// Releases the frames that the GPU has finished with, and the textures that no frame
    /// uses any more.
    pub(crate) fn release_finished(&mut self, context: &ID3D11DeviceContext) {
        while let Some((query, _)) = self.in_flight.front() {
            let flags = D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32;
            // `S_FALSE` while the GPU is not there yet, which the safe wrapper takes for a
            // success.
            // SAFETY: the query is alive, and no data is asked for.
            let status = unsafe {
                (windows::core::Interface::vtable(context).GetData)(
                    context.as_raw(),
                    query.as_raw(),
                    std::ptr::null_mut(),
                    0,
                    flags,
                )
            };
            if status != S_OK {
                break;
            }
            self.in_flight.pop_front();
        }
        self.textures
            .retain(|opened| Arc::strong_count(&opened.handle) > 1);
    }

    #[cfg(test)]
    pub(crate) fn held_frames(&self) -> usize {
        self.in_flight.iter().map(|(_, frames)| frames.len()).sum()
    }
}

impl OpenedTexture {
    fn new(device: &ID3D11Device, frame: &D3d11Frame) -> Result<Self> {
        let device: ID3D11Device1 = device.cast().context("Direct3D 11.1 is missing")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the handle is open for as long as `frame` lives, and `desc` is a valid place
        // to write to.
        let texture: ID3D11Texture2D = unsafe {
            let texture: ID3D11Texture2D = device
                .OpenSharedResource1(HANDLE(frame.texture.as_raw_handle()))
                .context("cannot open the texture of a surface")?;
            texture.GetDesc(&mut desc);
            texture
        };
        let (format, _) = formats(frame.format);
        anyhow::ensure!(
            desc.Format == format
                && desc.Width == frame.texture_size.width.0 as u32
                && desc.Height == frame.texture_size.height.0 as u32,
            "the texture of a surface is not as described: {desc:?}"
        );
        Ok(Self {
            handle: frame.texture.clone(),
            texture,
            array_size: desc.ArraySize,
            views: Vec::new(),
        })
    }

    fn views(&mut self, device: &ID3D11Device, frame: &D3d11Frame) -> Result<PlaneViews> {
        let index = frame.texture_index;
        if let Some((_, views)) = self.views.iter().find(|(of, _)| *of == index) {
            return Ok(views.clone());
        }
        anyhow::ensure!(index < self.array_size, "no texture {index} in the array");
        let (_, planes) = formats(frame.format);
        let mut views = [None, None];
        for (format, view) in planes.into_iter().zip(&mut views) {
            // The format chooses the plane.
            let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                        FirstArraySlice: index,
                        ArraySize: 1,
                    },
                },
            };
            // SAFETY: the description matches its dimension, and `view` is a valid place for
            // the result.
            unsafe { device.CreateShaderResourceView(&self.texture, Some(&desc), Some(view)) }
                .context("cannot read the texture of a surface")?;
        }
        self.views.push((index, views.clone()));
        Ok(views)
    }
}

/// The format of the texture, and those to read its luma and its chroma.
fn formats(format: D3d11FrameFormat) -> (DXGI_FORMAT, [DXGI_FORMAT; 2]) {
    match format {
        D3d11FrameFormat::Nv12 => (
            DXGI_FORMAT_NV12,
            [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM],
        ),
        D3d11FrameFormat::P010 => (
            DXGI_FORMAT_P010,
            [DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM],
        ),
    }
}
