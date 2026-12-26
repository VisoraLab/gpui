use crate::{DevicePixels, Size};
use ndk::hardware_buffer::HardwareBufferRef;
use std::{any::Any, fmt};

/// A reference to an Android `AHardwareBuffer`, the memory that the GPU, the video
/// decoders and the camera share.
pub struct HardwareBuffer(HardwareBufferRef);

// SAFETY: an `AHardwareBuffer` is reference-counted with atomics, and acquiring,
// releasing or describing it is allowed from any thread.
unsafe impl Send for HardwareBuffer {}
// SAFETY: see `Send`. Shared access only describes the buffer or acquires it again.
unsafe impl Sync for HardwareBuffer {}

impl HardwareBuffer {
    /// Holds `buffer` until this is dropped.
    pub fn new(buffer: HardwareBufferRef) -> Self {
        Self(buffer)
    }

    /// The buffer, valid for as long as `self` lives.
    pub fn get(&self) -> &ndk::hardware_buffer::HardwareBuffer {
        &self.0
    }
}

impl fmt::Debug for HardwareBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HardwareBuffer")
            .field(&self.0.as_ptr())
            .finish()
    }
}

/// A picture that is already in GPU memory, such as one from a hardware video
/// decoder, shared as an Android `AHardwareBuffer`. Painted without copying it to
/// main memory by [`Window::paint_surface`](crate::Window::paint_surface).
///
/// The buffer is YCbCr, in whatever layout the producer chose, often one only its
/// GPU knows. The renderer converts it once on the GPU before drawing it, unless
/// Android's compositor can show it itself: see [`Self::data_space`].
///
/// The producer must have finished writing the picture, and must not write to its
/// memory again before `owner` is dropped.
pub struct HardwareBufferFrame {
    /// The size of the picture to show: the top left part of the buffer, which can
    /// be larger.
    pub size: Size<DevicePixels>,
    /// The memory of the picture.
    pub buffer: HardwareBuffer,
    /// The rows of the matrix that turns `(y, cb, cr, 1)` into red, green and blue.
    /// Its input is what the GPU samples from the buffer, from 0 to 1.
    pub color_matrix: [[f32; 4]; 3],
    /// How far chroma samples are to the left and to the top of the center of the
    /// 2x2 luma pixels they color, in luma pixels: 0 or 0.5. The GPU may only know
    /// one of the two, and then uses it.
    pub chroma_offset: [f32; 2],
    /// The rows of the matrix that turns `(x, y, 1)`, a position in the painted bounds,
    /// into the position of the picture to show there. Both go from 0 to 1, from the top
    /// left corner. Rotates or flips the picture.
    pub position_matrix: [[f32; 3]; 2],
    /// How Android's compositor reads the colors of the buffer, for it to show the
    /// frame itself, on a layer beneath the window, without the GPU converting it.
    /// `None` when only [`Self::color_matrix`] gives the right colors, as when the
    /// application changes them: the GPU then always draws the frame.
    pub data_space: Option<ndk::data_space::DataSpace>,
    /// Keeps the memory from being reused. Dropped, on any thread, once the GPU has
    /// finished with the frame.
    pub owner: Box<dyn Any + Send + Sync>,
}

impl fmt::Debug for HardwareBufferFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HardwareBufferFrame")
            .field("size", &self.size)
            .field("buffer", &self.buffer)
            .finish_non_exhaustive()
    }
}

/// Frames are equal only to themselves: their pixels are not compared.
impl PartialEq for HardwareBufferFrame {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for HardwareBufferFrame {}
