//! Hides a window that enters or leaves fullscreen until it is drawn there.

use std::time::Duration;

use anyhow::Result;
use gpui::{Bounds, DevicePixels};
use gpui_util::ResultExt as _;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::DwmFlush, Gdi::*},
        UI::WindowsAndMessaging::*,
    },
    core::*,
};

use super::{WindowsWindowInner, disable_dwm_transitions, get_module_handle, set_non_rude_hwnd};

const CLASS_NAME: PCWSTR = w!("GPUI::Curtain");

/// The longest a curtain stays, if the window behind draws nothing.
const LONGEST: Duration = Duration::from_millis(500);

/// A black window over a whole display, closed when dropped.
///
/// DWM shows a window's new position, its new size and the frame drawn for them in
/// separate compositions, so a window that jumps into fullscreen would be seen in the
/// top left corner first. Nothing drawn in the window itself can hide that.
pub(super) struct Curtain(HWND);

impl Curtain {
    /// Returns once it is on the screen. To be called on the UI thread, as its drop.
    fn new(display: Bounds<DevicePixels>) -> Result<Self> {
        register_class();
        // SAFETY: The class is registered, and its procedure takes no parameter.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CLASS_NAME,
                None,
                WS_POPUP,
                display.left().0,
                display.top().0,
                display.size.width.0,
                display.size.height.0,
                None,
                None,
                Some(get_module_handle().into()),
                None,
            )
        }?;
        let curtain = Self(hwnd);
        disable_dwm_transitions(hwnd, true);
        set_non_rude_hwnd(hwnd, true); // the taskbar is not to follow it
        // SAFETY: The window is live on this thread. It is painted before it returns.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            UpdateWindow(hwnd).ok()?;
        }
        wait_for_composition();
        Ok(curtain)
    }
}

impl Drop for Curtain {
    fn drop(&mut self) {
        // SAFETY: The window was created on this thread and only this closes it.
        unsafe { DestroyWindow(self.0) }.log_err();
    }
}

impl WindowsWindowInner {
    /// Hides the window until its next frame, if it is seen.
    pub(super) fn draw_curtain(&self) {
        // SAFETY: The HWND is live on its UI thread.
        if !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            return;
        }
        let display = self.state.display.get().physical_bounds();
        let curtain = Curtain::new(display).log_err();
        self.state.curtain.replace(curtain);
    }

    /// Shows the window again once the frame that was just drawn is on the screen.
    pub(super) fn open_curtain(&self) {
        let Some(curtain) = self.state.curtain.take() else {
            return;
        };
        let executor = &self.resources.executor;
        let background = executor.background_executor().clone();
        executor
            .spawn(async move {
                background
                    .spawn(async {
                        // The GPU may still be drawing the frame at the first one.
                        wait_for_composition();
                        wait_for_composition();
                    })
                    .await;
                drop(curtain);
            })
            .detach();
    }

    /// Opens the curtain in any case, such as when the window is on a virtual desktop
    /// that isn't shown, where nothing is drawn.
    pub(super) async fn open_curtain_later(&self) {
        let background = self.resources.executor.background_executor().clone();
        background.timer(LONGEST).await;
        self.state.curtain.take();
    }
}

/// Waits for DWM to compose the windows as they are now.
fn wait_for_composition() {
    // SAFETY: The call takes no arguments. It fails when DWM has nothing to compose.
    unsafe { DwmFlush() }.log_err();
}

fn register_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let class = WNDCLASSW {
            lpfnWndProc: Some(curtain_procedure),
            lpszClassName: CLASS_NAME,
            hInstance: get_module_handle().into(),
            // SAFETY: A stock object is always there and is never freed.
            hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
            ..Default::default()
        };
        // SAFETY: The class is complete, and its name and procedure are static.
        unsafe { RegisterClassW(&class) };
    });
}

unsafe extern "system" fn curtain_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // The mouse stays over the window behind.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        // SAFETY: Forwards the message as it came.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
