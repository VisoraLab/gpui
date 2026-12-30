//! The Android implementation of GPUI's platform traits.

mod dispatcher;
mod display;
mod events;
mod overlay;
mod platform;
mod text_input;
mod vsync;
mod window;

use android_activity::AndroidApp;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Mutex, PoisonError},
};

pub use platform::AndroidPlatform;
pub use window::BACK_KEY;

/// The activity that `android_main` received last, set by [`init`].
static APP: Mutex<Option<AndroidApp>> = Mutex::new(None);

/// Gives GPUI the activity that `android_main` received. Call it before creating the application.
///
/// Android may call `android_main` again in the same process for a new activity, once the
/// application of the previous one has returned: each call replaces the activity, and a new
/// application runs on it.
pub fn init(app: AndroidApp) {
    *APP.lock().unwrap_or_else(PoisonError::into_inner) = Some(app);
}

/// Returns the native platform implementation for Android.
///
/// # Panics
///
/// Panics if [`init`] was not called first.
pub fn current_platform(_headless: bool) -> Rc<dyn gpui::Platform> {
    let app = APP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("call gpui_platform_android::init with the activity of android_main first");
    Rc::new(AndroidPlatform::new(app))
}

/// A callback that application code registers, which may replace or remove itself while it runs.
pub(crate) struct CallbackSlot<T> {
    value: RefCell<Option<T>>,
    generation: Cell<u64>,
}

impl<T> Default for CallbackSlot<T> {
    fn default() -> Self {
        Self {
            value: RefCell::new(None),
            generation: Cell::new(0),
        }
    }
}

impl<T> CallbackSlot<T> {
    pub(crate) fn set(&self, value: T) {
        self.generation.set(self.generation.get().wrapping_add(1));
        drop(self.value.replace(Some(value)));
    }

    pub(crate) fn take(&self) -> Option<T> {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.value.borrow_mut().take()
    }

    /// Runs the callback, or returns `None` if there is none or it is already running.
    pub(crate) fn with<R>(&self, callback: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut value = self.value.borrow_mut().take()?;
        let generation = self.generation.get();
        let result = callback(&mut value);
        // Do not resurrect a callback that application code replaced or removed.
        if self.generation.get() == generation {
            drop(self.value.replace(Some(value)));
        }
        Some(result)
    }
}
