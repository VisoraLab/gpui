//! Frame pacing on the display's vertical sync, through `AChoreographer`.

use std::{cell::Cell, ffi::c_void, ptr::NonNull};

thread_local! {
    /// Whether a vsync has passed since the last [`Vsync::take`]. Set by the choreographer's
    /// callback, which runs on the thread that posted it, inside its looper's poll.
    // Already `const`: Clippy 1.100 still flags it when compiling for Android.
    #[allow(clippy::missing_const_for_thread_local)]
    static FRAME_DUE: Cell<bool> = const { Cell::new(false) };
}

/// The choreographer of the `android_main` thread, which calls back at the display's next
/// vertical sync, whatever its refresh rate.
pub(crate) struct Vsync {
    choreographer: Option<NonNull<ndk_sys::AChoreographer>>,
    /// Whether a callback is posted and has not run yet.
    posted: Cell<bool>,
}

impl Vsync {
    /// Returns the choreographer of the current thread, which must have a looper.
    pub(crate) fn new() -> Self {
        // SAFETY: AChoreographer_getInstance has no preconditions: it returns null when the
        // calling thread has no looper. The `android_main` thread has one.
        let choreographer = NonNull::new(unsafe { ndk_sys::AChoreographer_getInstance() });
        if choreographer.is_none() {
            log::error!("cannot pace frames: the main thread has no choreographer");
        }
        Self {
            choreographer,
            posted: Cell::new(false),
        }
    }

    /// Asks for a callback at the next vsync, which wakes the looper and makes [`Self::take`]
    /// return `true`. Does nothing if one is already posted.
    pub(crate) fn request(&self) {
        let Some(choreographer) = self.choreographer else {
            return;
        };
        if self.posted.replace(true) {
            return;
        }
        // SAFETY: the choreographer belongs to this thread and lives as long as its looper. The
        // callback only touches a thread-local and ignores `data`, which may be null.
        unsafe {
            ndk_sys::AChoreographer_postFrameCallback64(
                choreographer.as_ptr(),
                Some(on_frame),
                std::ptr::null_mut(),
            );
        }
    }

    /// Returns whether a vsync passed since the last call.
    pub(crate) fn take(&self) -> bool {
        let due = FRAME_DUE.with(|due| due.replace(false));
        if due {
            self.posted.set(false);
        }
        due
    }
}

unsafe extern "C" fn on_frame(_frame_time_nanos: i64, _data: *mut c_void) {
    FRAME_DUE.with(|due| due.set(true));
}
