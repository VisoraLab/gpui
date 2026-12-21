use crate::{DevicePixels, Size};
use std::{any::Any, fmt, os::fd::OwnedFd};

/// The pixel layout of a [`DmaBufFrame`]: a full resolution plane of luma, and a
/// plane of interleaved Cb and Cr with half the width and height.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum DmaBufFormat {
    /// 8 bits per component.
    Nv12,
    /// 10 bits per component, in the high bits of 16-bit words.
    P010,
}

/// Where a plane of a [`DmaBufFrame`] is in memory.
#[derive(Debug)]
pub struct DmaBufPlane {
    /// The dma-buf holding the plane. Planes can share the same one.
    pub fd: OwnedFd,
    /// The DRM format modifier: how pixels are arranged in memory.
    pub modifier: u64,
    /// The start of the plane in the dma-buf, in bytes.
    pub offset: u64,
    /// The distance between two rows, in bytes.
    pub stride: u64,
}

/// A picture that is already in GPU memory, such as one from a hardware video
/// decoder, shared as Linux dma-bufs. Painted without a copy by
/// [`Window::paint_surface`](crate::Window::paint_surface).
///
/// The producer must have finished writing the picture, and must not write to its
/// memory again before `owner` is dropped.
pub struct DmaBufFrame {
    /// The size of the luma plane.
    pub size: Size<DevicePixels>,
    /// The layout of the pixels.
    pub format: DmaBufFormat,
    /// The luma plane, then the chroma plane.
    pub planes: [DmaBufPlane; 2],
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

impl fmt::Debug for DmaBufFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaBufFrame")
            .field("size", &self.size)
            .field("format", &self.format)
            .field("planes", &self.planes)
            .finish_non_exhaustive()
    }
}

/// Frames are equal only to themselves: their pixels are not compared.
impl PartialEq for DmaBufFrame {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for DmaBufFrame {}
