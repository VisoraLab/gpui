//! A layer beneath the window, where Android's compositor shows a video frame itself.
//!
//! Drawing a decoder's frame with the GPU converts it from YCbCr every frame, then composes it
//! with the rest of the window. Android's compositor can instead show the buffer as it is, often
//! on one of the display's overlay planes, which read YCbCr without the GPU: this is how video
//! players show their pictures. The window then only erases the frame's place, which lets the
//! layer show through, beneath what is drawn after the frame.
//!
//! The layer is an `ASurfaceControl`, a child of the window's surface (API 29). Its functions are
//! looked up when first needed, so that GPUI still runs where they are missing.
#![allow(unsafe_code)]

use gpui::{Bounds, HardwareBufferFrame, Point, ScaledPixels, Scene};
use gpui_renderer_wgpu::OverlaidSurface;
use ndk::native_window::{NativeWindow, NativeWindowTransform};
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    os::fd::{FromRawFd as _, OwnedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{self, NonNull},
    sync::{Arc, OnceLock},
    time::Duration,
};

/// How long to wait for the compositor to release a frame before giving it back anyway.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
/// Beneath the window's own buffer, above whatever is under the window.
const BENEATH_THE_WINDOW: i32 = -1;
/// `ASURFACE_TRANSACTION_VISIBILITY_SHOW`.
const VISIBILITY_SHOW: i8 = 1;
/// `ASURFACE_TRANSACTION_TRANSPARENCY_OPAQUE`: video frames have no alpha.
const TRANSPARENCY_OPAQUE: i8 = 2;

/// An `ASurfaceControl`: a layer of the compositor.
#[repr(C)]
struct ASurfaceControl {
    _private: [u8; 0],
}

/// An `ASurfaceTransaction`: changes to layers, which the compositor applies together.
#[repr(C)]
struct ASurfaceTransaction {
    _private: [u8; 0],
}

/// An `ASurfaceTransactionStats`: what happened to a transaction, given to its callback.
#[repr(C)]
struct ASurfaceTransactionStats {
    _private: [u8; 0],
}

type OnComplete = unsafe extern "C" fn(*mut c_void, *mut ASurfaceTransactionStats);

/// The functions of `libandroid.so` that the layer needs, from `android/surface_control.h`.
struct Api {
    create_from_window:
        unsafe extern "C" fn(*mut ndk_sys::ANativeWindow, *const c_char) -> *mut ASurfaceControl,
    release: unsafe extern "C" fn(*mut ASurfaceControl),
    create_transaction: unsafe extern "C" fn() -> *mut ASurfaceTransaction,
    delete_transaction: unsafe extern "C" fn(*mut ASurfaceTransaction),
    apply: unsafe extern "C" fn(*mut ASurfaceTransaction),
    set_on_complete: unsafe extern "C" fn(*mut ASurfaceTransaction, *mut c_void, OnComplete),
    reparent:
        unsafe extern "C" fn(*mut ASurfaceTransaction, *mut ASurfaceControl, *mut ASurfaceControl),
    set_visibility: unsafe extern "C" fn(*mut ASurfaceTransaction, *mut ASurfaceControl, i8),
    set_z_order: unsafe extern "C" fn(*mut ASurfaceTransaction, *mut ASurfaceControl, i32),
    set_buffer: unsafe extern "C" fn(
        *mut ASurfaceTransaction,
        *mut ASurfaceControl,
        *mut ndk_sys::AHardwareBuffer,
        c_int,
    ),
    /// The rectangles are C++ references, passed as pointers.
    set_geometry: unsafe extern "C" fn(
        *mut ASurfaceTransaction,
        *mut ASurfaceControl,
        *const ndk_sys::ARect,
        *const ndk_sys::ARect,
        i32,
    ),
    set_buffer_transparency:
        unsafe extern "C" fn(*mut ASurfaceTransaction, *mut ASurfaceControl, i8),
    set_buffer_data_space:
        unsafe extern "C" fn(*mut ASurfaceTransaction, *mut ASurfaceControl, i32),
    stats_controls: unsafe extern "C" fn(
        *mut ASurfaceTransactionStats,
        *mut *mut *mut ASurfaceControl,
        *mut usize,
    ),
    stats_release_controls: unsafe extern "C" fn(*mut *mut ASurfaceControl),
    stats_previous_release_fence:
        unsafe extern "C" fn(*mut ASurfaceTransactionStats, *mut ASurfaceControl) -> c_int,
    stats_present_fence: unsafe extern "C" fn(*mut ASurfaceTransactionStats) -> c_int,
}

/// The layer beneath the window, while it shows a frame.
#[derive(Default)]
pub(crate) struct VideoOverlay {
    layer: Option<Layer>,
}

/// Where and how the layer is to show a frame, once the window has erased its place.
pub(crate) struct Placement {
    frame: Arc<HardwareBufferFrame>,
    area: Area,
    geometry: Geometry,
}

struct Layer {
    control: NonNull<ASurfaceControl>,
    /// The frame given to the compositor, kept until it releases it.
    shown: Option<Arc<HardwareBufferFrame>>,
    /// The frame painted in the last frame the window drew.
    drawn: Option<Arc<HardwareBufferFrame>>,
    /// Where the window erased the place of the frame, last time it drew.
    area: Option<Area>,
    /// The geometry last given to the compositor.
    geometry: Option<Geometry>,
}

/// Where a surface is painted, in pixels of the window's surface.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    bounds: Bounds<ScaledPixels>,
    /// The part of `bounds` that is shown.
    mask: Bounds<ScaledPixels>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    /// The part of the buffer to show, before its transform.
    source: Rect,
    /// Where to show it, in pixels of the window's surface.
    destination: Rect,
    /// `ANativeWindowTransform` bits: flips, then a quarter turn clockwise.
    transform: i32,
    /// `ADataSpace`.
    data_space: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// A frame that a transaction's callback lets go of, once the compositor is done with it.
struct Release {
    frame: Arc<HardwareBufferFrame>,
    until: Until,
}

/// When the compositor is done with a frame.
enum Until {
    /// Once it released the buffer that the transaction replaced.
    Replaced,
    /// Once the transaction, which removed the layer, is on screen.
    Removed,
}

impl VideoOverlay {
    /// Whether the layer can show `frame`, so the GPU need not be able to draw it.
    pub(crate) fn can_show(frame: &HardwareBufferFrame) -> bool {
        frame.data_space.is_some() && transform(frame.position_matrix).is_some() && api().is_some()
    }

    /// Chooses the surface of `scene` that the layer shows, creating the layer on `window` if
    /// needed. `None` if there is none: every surface is then drawn by the GPU.
    pub(crate) fn prepare(
        &mut self,
        scene: &Scene,
        window: Option<&NativeWindow>,
    ) -> Option<(OverlaidSurface, Placement)> {
        let (index, placement) =
            scene
                .surfaces
                .iter()
                .enumerate()
                .find_map(|(index, surface)| {
                    let area = Area {
                        bounds: surface.bounds,
                        mask: surface.content_mask.bounds,
                    };
                    let geometry = geometry(&surface.frame, area)?;
                    Some((
                        OverlaidSurface(index),
                        Placement {
                            frame: surface.frame.clone(),
                            area,
                            geometry,
                        },
                    ))
                })?;
        if self.layer.is_none() {
            self.layer = Some(Layer::new(window?)?);
        }
        Some((index, placement))
    }

    /// Shows `frame` in place of the frame on the layer, without the window drawing again, if
    /// it goes in the same place, the same way. Returns whether it did.
    pub(crate) fn replace_frame(&mut self, frame: &Arc<HardwareBufferFrame>) -> bool {
        let Some(Layer {
            control: _,
            shown: _,
            drawn: _,
            area: Some(area),
            geometry: Some(current),
        }) = &self.layer
        else {
            return false;
        };
        let (area, current) = (*area, *current);
        let Some(geometry) = geometry(frame, area).filter(|geometry| *geometry == current) else {
            return false;
        };
        self.show(Placement {
            frame: frame.clone(),
            area,
            geometry,
        });
        true
    }

    /// Shows on the layer what the window drew, `placement`, whose place it has erased.
    pub(crate) fn show_drawn(&mut self, placement: Placement) {
        let Some(layer) = &mut self.layer else {
            return;
        };
        let frame = newest(&placement.frame, layer.drawn.as_ref(), layer.shown.as_ref()).clone();
        layer.drawn = Some(placement.frame.clone());
        let placement = match geometry(&frame, placement.area) {
            Some(geometry) => Placement {
                frame,
                area: placement.area,
                geometry,
            },
            None => placement,
        };
        self.show(placement);
    }

    /// Shows `placement`'s frame, whose place the window has erased.
    fn show(&mut self, placement: Placement) {
        let (Some(api), Some(layer)) = (api(), &mut self.layer) else {
            return;
        };
        let Placement {
            frame,
            area,
            geometry,
        } = placement;
        layer.area = Some(area);
        let control = layer.control.as_ptr();
        let new_frame = !layer
            .shown
            .as_ref()
            .is_some_and(|shown| Arc::ptr_eq(shown, &frame));
        let new_geometry = layer.geometry != Some(geometry);
        if !new_frame && !new_geometry {
            return;
        }
        let Some(transaction) = Transaction::new(api) else {
            return;
        };
        let first = layer.geometry.is_none();
        // SAFETY: the transaction and the layer are alive. The rectangles are read during the
        // call. The compositor takes its own reference to the buffer, whose memory `frame` keeps
        // from being reused until the callback lets go of it, once the compositor released it.
        unsafe {
            if first {
                (api.set_z_order)(transaction.0, control, BENEATH_THE_WINDOW);
                (api.set_visibility)(transaction.0, control, VISIBILITY_SHOW);
                (api.set_buffer_transparency)(transaction.0, control, TRANSPARENCY_OPAQUE);
            }
            if new_frame {
                (api.set_buffer)(transaction.0, control, frame.buffer.get().as_ptr(), -1);
            }
            if new_geometry {
                let (source, destination) =
                    (geometry.source.native(), geometry.destination.native());
                (api.set_geometry)(
                    transaction.0,
                    control,
                    &source,
                    &destination,
                    geometry.transform,
                );
                (api.set_buffer_data_space)(transaction.0, control, geometry.data_space);
            }
        }
        if new_frame && let Some(previous) = layer.shown.replace(frame) {
            transaction.release(Release {
                frame: previous,
                until: Until::Replaced,
            });
        }
        layer.geometry = Some(geometry);
        transaction.apply();
    }

    /// Removes the layer, if there is one. The window draws its surfaces again with the GPU.
    pub(crate) fn remove(&mut self) {
        let (Some(api), Some(layer)) = (api(), self.layer.take()) else {
            return;
        };
        let control = layer.control.as_ptr();
        if let Some(transaction) = Transaction::new(api) {
            // SAFETY: the transaction and the layer are alive. Without a parent, the layer
            // leaves the screen, and is destroyed once released below.
            unsafe { (api.reparent)(transaction.0, control, ptr::null_mut()) };
            if let Some(shown) = layer.shown {
                transaction.release(Release {
                    frame: shown,
                    until: Until::Removed,
                });
            }
            transaction.apply();
        }
        // SAFETY: the layer is released once, here. The transaction, which may still be in
        // flight, holds its own reference.
        unsafe { (api.release)(control) };
    }
}

impl Layer {
    fn new(window: &NativeWindow) -> Option<Self> {
        let api = api()?;
        let name = c"gpui video";
        // SAFETY: the window is alive, and the name is a valid C string. The new layer is a
        // child of the window's surface, with a reference of its own to it.
        let control = unsafe { (api.create_from_window)(window.ptr().as_ptr(), name.as_ptr()) };
        let Some(control) = NonNull::new(control) else {
            log::warn!("cannot create a layer beneath the window: the GPU draws the video");
            return None;
        };
        Some(Self {
            control,
            shown: None,
            drawn: None,
            area: None,
            geometry: None,
        })
    }
}

impl Rect {
    fn native(self) -> ndk_sys::ARect {
        let Self {
            left,
            top,
            right,
            bottom,
        } = self;
        ndk_sys::ARect {
            left,
            top,
            right,
            bottom,
        }
    }
}

impl Release {
    /// Waits for the compositor to be done with the frame, then lets go of it.
    ///
    /// # Safety
    ///
    /// `stats` must be those given to the callback of the transaction this was set on.
    unsafe fn complete(self, api: &Api, stats: *mut ASurfaceTransactionStats) {
        let fence = match self.until {
            // SAFETY: the caller gives valid stats.
            Until::Replaced => unsafe { previous_release_fence(api, stats) },
            // Once the transaction is on screen, the display no longer reads the removed layer.
            // SAFETY: the caller gives valid stats. The fence is the caller's to close.
            Until::Removed => unsafe { fence((api.stats_present_fence)(stats)) },
        };
        if let Some(fence) = fence {
            wait(&fence);
        }
        drop(self.frame);
    }
}

/// A transaction, deleted when dropped.
struct Transaction(*mut ASurfaceTransaction, &'static Api);

impl Transaction {
    fn new(api: &'static Api) -> Option<Self> {
        // SAFETY: this only allocates a transaction.
        let transaction = unsafe { (api.create_transaction)() };
        (!transaction.is_null()).then_some(Self(transaction, api))
    }

    /// Lets go of `release` once the compositor is done with it.
    fn release(&self, release: Release) {
        let context = Box::into_raw(Box::new(release));
        // SAFETY: the callback is called once, on another thread, with this context, which it
        // takes back.
        unsafe { (self.1.set_on_complete)(self.0, context.cast(), completed) };
    }

    fn apply(self) {
        // SAFETY: the transaction is alive. Applying it copies what it holds.
        unsafe { (self.1.apply)(self.0) };
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        // SAFETY: the transaction is deleted once, here, after being applied or not.
        unsafe { (self.1.delete_transaction)(self.0) };
    }
}

/// The callback of a transaction: lets go of what [`Transaction::release`] gave it.
unsafe extern "C" fn completed(context: *mut c_void, stats: *mut ASurfaceTransactionStats) {
    // SAFETY: the context is the `Release` that `Transaction::release` leaked, given back once.
    let release = unsafe { Box::from_raw(context.cast::<Release>()) };
    let Some(api) = api() else {
        return;
    };
    // Dropping the frame runs the producer's code, which must not unwind into Android.
    let completed = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: these are the stats of the transaction the release was set on.
        unsafe { release.complete(api, stats) }
    }));
    if completed.is_err() {
        log::error!("cannot let go of a video frame: it panicked");
    }
}

/// The fence that signals when the compositor no longer reads the buffer the transaction
/// replaced, if it still does.
///
/// # Safety
///
/// `stats` must be valid.
unsafe fn previous_release_fence(
    api: &Api,
    stats: *mut ASurfaceTransactionStats,
) -> Option<OwnedFd> {
    let mut controls = ptr::null_mut();
    let mut count = 0;
    // SAFETY: the stats are valid, and the array they give is released below.
    unsafe { (api.stats_controls)(stats, &mut controls, &mut count) };
    if controls.is_null() {
        return None;
    }
    // The transaction only changes the video's layer.
    // SAFETY: the array holds `count` layers.
    let fence = (count > 0).then(|| unsafe {
        let control = *controls;
        fence((api.stats_previous_release_fence)(stats, control))
    });
    // SAFETY: the array came from `stats_controls`, and is released once.
    unsafe { (api.stats_release_controls)(controls) };
    fence.flatten()
}

/// Takes `fd`, a fence whose ownership Android gives, if valid.
///
/// # Safety
///
/// `fd` must be -1 or a file descriptor that nothing else closes.
unsafe fn fence(fd: c_int) -> Option<OwnedFd> {
    // SAFETY: the caller gives the descriptor.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Waits for `fence` to signal, at most [`RELEASE_TIMEOUT`].
fn wait(fence: &OwnedFd) {
    use std::os::fd::AsRawFd as _;
    let mut poll = libc::pollfd {
        fd: fence.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll` is one valid entry, for a descriptor that stays open during the call.
    let ready = unsafe { libc::poll(&mut poll, 1, RELEASE_TIMEOUT.as_millis() as c_int) };
    if ready == 0 {
        log::warn!("the compositor kept a video frame for {RELEASE_TIMEOUT:?}: letting go of it");
    }
}

/// The frame for the layer to show once the window drew `painted`. A view that the window
/// draws again without painting it anew still paints the frame it painted `last_drawn`, while
/// [`VideoOverlay::replace_frame`] may have put a newer one `on_layer` since: that one stays,
/// rather than the video going back a few frames then forward again.
fn newest<'a, T>(
    painted: &'a Arc<T>,
    last_drawn: Option<&Arc<T>>,
    on_layer: Option<&'a Arc<T>>,
) -> &'a Arc<T> {
    match (last_drawn, on_layer) {
        (Some(last_drawn), Some(on_layer)) if Arc::ptr_eq(last_drawn, painted) => on_layer,
        (Some(_) | None, Some(_) | None) => painted,
    }
}

/// How `frame`, painted in `area`, is to be shown on the layer, if it can be.
fn geometry(frame: &HardwareBufferFrame, area: Area) -> Option<Geometry> {
    let data_space = frame.data_space?;
    let transform = transform(frame.position_matrix)?;
    let Area { bounds, mask } = area;
    let visible = bounds.intersect(&mask);
    if visible.size.width.0 < 1.0 || visible.size.height.0 < 1.0 {
        return None;
    }
    let destination = rect(
        (visible.origin.x.0, visible.origin.y.0),
        (visible.bottom_right().x.0, visible.bottom_right().y.0),
    );
    // The part of the picture that the visible part of the bounds shows.
    let [start, end] = [visible.origin, visible.bottom_right()]
        .map(|corner| picture_position(frame.position_matrix, bounds, corner));
    let (width, height) = (frame.size.width.0 as f32, frame.size.height.0 as f32);
    let source = rect(
        (start.0.min(end.0) * width, start.1.min(end.1) * height),
        (start.0.max(end.0) * width, start.1.max(end.1) * height),
    );
    if source.right <= source.left || source.bottom <= source.top {
        return None;
    }
    Some(Geometry {
        source,
        destination,
        transform,
        data_space: data_space.into(),
    })
}

/// Where in the picture, from 0 to 1, `corner` of `bounds` shows.
fn picture_position(
    matrix: [[f32; 3]; 2],
    bounds: Bounds<ScaledPixels>,
    corner: Point<ScaledPixels>,
) -> (f32, f32) {
    let x = (corner.x.0 - bounds.origin.x.0) / bounds.size.width.0;
    let y = (corner.y.0 - bounds.origin.y.0) / bounds.size.height.0;
    let [row_x, row_y] = matrix.map(|[a, b, c]| a * x + b * y + c);
    (row_x.clamp(0.0, 1.0), row_y.clamp(0.0, 1.0))
}

fn rect((left, top): (f32, f32), (right, bottom): (f32, f32)) -> Rect {
    Rect {
        left: left.round() as i32,
        top: top.round() as i32,
        right: right.round() as i32,
        bottom: bottom.round() as i32,
    }
}

/// The `ANativeWindowTransform` that shows the picture as `matrix` does, if it only rotates by
/// quarter turns and flips. `matrix` turns a position on screen into one in the picture.
fn transform(matrix: [[f32; 3]; 2]) -> Option<i32> {
    // Where a transform shows a position of the picture: flips first, then the quarter turn.
    let shown = |transform: NativeWindowTransform, (mut x, mut y): (f32, f32)| {
        if transform.contains(NativeWindowTransform::MIRROR_HORIZONTAL) {
            x = 1.0 - x;
        }
        if transform.contains(NativeWindowTransform::MIRROR_VERTICAL) {
            y = 1.0 - y;
        }
        if transform.contains(NativeWindowTransform::ROTATE_90) {
            (x, y) = (1.0 - y, x);
        }
        (x, y)
    };
    let quarter = NativeWindowTransform::ROTATE_90;
    let flips = [
        NativeWindowTransform::IDENTITY,
        NativeWindowTransform::MIRROR_HORIZONTAL,
        NativeWindowTransform::MIRROR_VERTICAL,
        NativeWindowTransform::MIRROR_HORIZONTAL | NativeWindowTransform::MIRROR_VERTICAL,
    ];
    flips
        .into_iter()
        .flat_map(|flip| [flip, flip | quarter])
        .find(|&transform| {
            [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0)]
                .into_iter()
                .all(|position| {
                    let (x, y) = shown(transform, position);
                    let [back_x, back_y] = matrix.map(|[a, b, c]| a * x + b * y + c);
                    (back_x - position.0).abs() < 1e-3 && (back_y - position.1).abs() < 1e-3
                })
        })
        .map(|transform| transform.bits())
}

/// The functions of the layer, if this Android has them.
fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let api = load();
        if api.is_none() {
            log::info!("no ASurfaceControl on this Android: the GPU draws video frames");
        }
        api
    })
    .as_ref()
}

fn load() -> Option<Api> {
    // SAFETY: libandroid.so is already loaded in every app; this only takes a reference to it,
    // which is never closed, so the functions stay valid.
    let library = unsafe { libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW) };
    if library.is_null() {
        return None;
    }
    let symbol = |name: &CStr| {
        // SAFETY: the library is open, and the name is a valid C string.
        let symbol = unsafe { libc::dlsym(library, name.as_ptr()) };
        (!symbol.is_null()).then_some(symbol)
    };
    macro_rules! function {
        ($name:literal) => {
            // SAFETY: the symbol is the function of `android/surface_control.h` that has this
            // name, whose signature is that of the field it is given to.
            unsafe { function(symbol($name)?) }
        };
    }
    Some(Api {
        create_from_window: function!(c"ASurfaceControl_createFromWindow"),
        release: function!(c"ASurfaceControl_release"),
        create_transaction: function!(c"ASurfaceTransaction_create"),
        delete_transaction: function!(c"ASurfaceTransaction_delete"),
        apply: function!(c"ASurfaceTransaction_apply"),
        set_on_complete: function!(c"ASurfaceTransaction_setOnComplete"),
        reparent: function!(c"ASurfaceTransaction_reparent"),
        set_visibility: function!(c"ASurfaceTransaction_setVisibility"),
        set_z_order: function!(c"ASurfaceTransaction_setZOrder"),
        set_buffer: function!(c"ASurfaceTransaction_setBuffer"),
        set_geometry: function!(c"ASurfaceTransaction_setGeometry"),
        set_buffer_transparency: function!(c"ASurfaceTransaction_setBufferTransparency"),
        set_buffer_data_space: function!(c"ASurfaceTransaction_setBufferDataSpace"),
        stats_controls: function!(c"ASurfaceTransactionStats_getASurfaceControls"),
        stats_release_controls: function!(c"ASurfaceTransactionStats_releaseASurfaceControls"),
        stats_previous_release_fence: function!(
            c"ASurfaceTransactionStats_getPreviousReleaseFenceFd"
        ),
        stats_present_fence: function!(c"ASurfaceTransactionStats_getPresentFenceFd"),
    })
}

/// The function at `symbol`.
///
/// # Safety
///
/// `F` must be the type of a function pointer, of the signature of the function at `symbol`.
unsafe fn function<F: Copy>(symbol: *mut c_void) -> F {
    const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
    // SAFETY: the caller says `symbol` is a function of type `F`, of the size of a pointer.
    unsafe { std::mem::transmute_copy(&symbol) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_drawn_again_does_not_replace_a_newer_one() {
        let (drawn, newer, next) = (Arc::new(1), Arc::new(2), Arc::new(3));
        assert!(Arc::ptr_eq(newest(&drawn, None, None), &drawn));
        // Painted last time, then replaced on the layer without drawing.
        assert!(Arc::ptr_eq(
            newest(&drawn, Some(&drawn), Some(&newer)),
            &newer
        ));
        // Painted anew: it shows, even if not the frame on the layer.
        assert!(Arc::ptr_eq(
            newest(&next, Some(&drawn), Some(&newer)),
            &next
        ));
    }
}
