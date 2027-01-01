use crate::{DevicePixels, Size};
use std::{any::Any, fmt, os::windows::io::OwnedHandle, sync::Arc};

/// The pixel layout of a [`D3d11Frame`]: a full resolution plane of luma, and a
/// plane of interleaved Cb and Cr with half the width and height.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum D3d11FrameFormat {
    /// 8 bits per component: `DXGI_FORMAT_NV12`.
    Nv12,
    /// 10 bits per component, in the high bits of 16-bit words: `DXGI_FORMAT_P010`.
    P010,
}

/// A picture that is already in GPU memory, such as one from a hardware video
/// decoder, in a texture shared by another Direct3D device. Painted without a copy by
/// [`Window::paint_surface`](crate::Window::paint_surface).
///
/// The producer must have finished writing the picture, and must not write to its
/// memory again before `owner` is dropped.
pub struct D3d11Frame {
    /// The size of the picture, at the top left of the texture.
    pub size: Size<DevicePixels>,
    /// The layout of the pixels, which is that of the texture.
    pub format: D3d11FrameFormat,
    /// An NT handle to an array of textures that shaders can read, on the GPU that draws
    /// the window. It is opened once for all the frames that have the same `Arc`.
    pub texture: Arc<OwnedHandle>,
    /// The size of the texture, which can be larger than the picture.
    pub texture_size: Size<DevicePixels>,
    /// Which texture of the array holds the picture.
    pub texture_index: u32,
    /// The rows of the matrix that turns `(y, cb, cr, 1)` into red, green and blue.
    /// Its input is what the GPU samples from the planes, from 0 to 1.
    pub color_matrix: [[f32; 4]; 3],
    /// How far chroma samples are to the left and to the top of the center of the
    /// 2x2 luma pixels they color, in luma pixels.
    pub chroma_offset: [f32; 2],
    /// The rows of the matrix that turns `(x, y, 1)`, a position in the painted bounds,
    /// into the position of the picture to show there. Both go from 0 to 1, from the top
    /// left corner. Rotates or flips the picture.
    pub position_matrix: [[f32; 3]; 2],
    /// Keeps the memory from being reused. Dropped, on any thread, once the GPU has
    /// finished with the frame.
    pub owner: Box<dyn Any + Send + Sync>,
}

impl fmt::Debug for D3d11Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("D3d11Frame")
            .field("size", &self.size)
            .field("format", &self.format)
            .field("texture", &self.texture)
            .field("texture_size", &self.texture_size)
            .field("texture_index", &self.texture_index)
            .finish_non_exhaustive()
    }
}

/// Frames are equal only to themselves: their pixels are not compared.
impl PartialEq for D3d11Frame {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for D3d11Frame {}
