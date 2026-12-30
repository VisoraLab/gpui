//! The activity's window: its GPU surface, which Android destroys whenever the app leaves the
//! screen and gives back when it returns, its size, insets and input.

use super::{
    CallbackSlot,
    display::AndroidDisplay,
    events,
    overlay::VideoOverlay,
    text_input::{self, KeyboardEdit},
};
use android_activity::{
    AndroidApp, InputStatus, InsetType,
    input::{InputEvent, KeyAction, KeyEvent, Keycode, TextInputState},
};
use anyhow::Context as _;
use gpui::{
    AnyWindowHandle, Bounds, Capslock, Corners, DevicePixels, DispatchEventResult, DrawOutcome,
    Edges, GpuSpecs, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, Pixels, PlatformAtlas,
    PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow, Point, PromptButton,
    PromptLevel, RequestFrameOptions, Scene, Size, TextInputConfiguration, TextInputStateChange,
    WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowInsets, WindowParams,
    WindowVisibility, px,
};
use gpui_renderer_wgpu::{GpuContext, WgpuRenderer, WgpuSurfaceConfig};
use ndk::{configuration::UiModeNight, native_window::NativeWindow};
use raw_window_handle::{
    AndroidDisplayHandle, AndroidNdkWindowHandle, DisplayHandle, HandleError, HasDisplayHandle,
    HasWindowHandle, RawDisplayHandle, RawWindowHandle, WindowHandle,
};
use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
    rc::Rc,
};

/// The key that GPUI receives for Android's back button or gesture. Binding an action to it
/// keeps the app on screen; left unhandled, Android goes back as usual.
pub const BACK_KEY: &str = "back";

/// The window GPUI owns. The platform reaches the same state through [`WindowState`].
pub(crate) struct AndroidWindow(pub(crate) Rc<WindowState>);

pub(crate) struct WindowState {
    app: AndroidApp,
    gpu_context: GpuContext,
    renderer: RefCell<WgpuRenderer>,
    /// Where the compositor shows a video frame of the scene, beneath the window.
    overlay: RefCell<VideoOverlay>,
    /// The native window while the app is on screen.
    surface: RefCell<Option<NativeWindow>>,
    /// The surface's size in device pixels.
    size: Cell<Size<DevicePixels>>,
    scale_factor: Cell<f32>,
    insets: RefCell<WindowInsets>,
    appearance: Cell<WindowAppearance>,
    active: Cell<bool>,
    /// Whether the back button's press was handled, so that its release is too.
    back_handled: Cell<bool>,
    force_next_frame: Cell<bool>,
    input_handler: CallbackSlot<PlatformInputHandler>,
    /// The text input changed on its own: the keyboard's copy is to be updated, once GPUI is
    /// done with the frame or the event, as the handler calls into it.
    keyboard_outdated: Cell<bool>,
    /// A keyboard edit is being applied: the changes it makes are the keyboard's own.
    applying_keyboard: Cell<bool>,
    /// What the keyboard's copy is of: its edits made to another, or to an older copy, are
    /// dropped until it has the focused text input as it is.
    keyboard_copy: RefCell<text_input::KeyboardCopy>,
    request_frame: CallbackSlot<Box<dyn FnMut(RequestFrameOptions)>>,
    input: CallbackSlot<Box<dyn FnMut(PlatformInput) -> DispatchEventResult>>,
    active_status: CallbackSlot<Box<dyn FnMut(bool)>>,
    visibility: CallbackSlot<Box<dyn FnMut(WindowVisibility)>>,
    resize: CallbackSlot<Box<dyn FnMut(Size<Pixels>, f32)>>,
    appearance_changed: CallbackSlot<Box<dyn FnMut()>>,
    insets_changed: CallbackSlot<Box<dyn FnMut(WindowInsets)>>,
    close: CallbackSlot<Box<dyn FnOnce()>>,
}

/// A native window as wgpu wants it: a window handle and a display handle.
#[derive(Clone, Debug)]
struct Surface(NativeWindow);

impl AndroidWindow {
    /// Opens the window on the activity's native window, which must exist.
    pub(crate) fn new(
        _handle: AnyWindowHandle,
        _params: WindowParams,
        app: &AndroidApp,
    ) -> anyhow::Result<Self> {
        let native_window = app
            .native_window()
            .context("cannot open a window before Android gives one")?;
        let size = native_size(&native_window);
        let gpu_context = GpuContext::default();
        let renderer = WgpuRenderer::new(
            gpu_context.clone(),
            &Surface(native_window.clone()),
            surface_config(size),
            None,
        )?;
        let scale_factor = scale_factor(app);
        let state = WindowState {
            app: app.clone(),
            gpu_context,
            renderer: RefCell::new(renderer),
            overlay: RefCell::default(),
            surface: RefCell::new(Some(native_window)),
            size: Cell::new(size),
            scale_factor: Cell::new(scale_factor),
            insets: RefCell::new(read_insets(app, scale_factor)),
            appearance: Cell::new(appearance(app)),
            active: Cell::new(true),
            back_handled: Cell::new(false),
            force_next_frame: Cell::new(true),
            input_handler: CallbackSlot::default(),
            keyboard_outdated: Cell::new(false),
            applying_keyboard: Cell::new(false),
            keyboard_copy: RefCell::default(),
            request_frame: CallbackSlot::default(),
            input: CallbackSlot::default(),
            active_status: CallbackSlot::default(),
            visibility: CallbackSlot::default(),
            resize: CallbackSlot::default(),
            appearance_changed: CallbackSlot::default(),
            insets_changed: CallbackSlot::default(),
            close: CallbackSlot::default(),
        };
        Ok(Self(Rc::new(state)))
    }
}

impl WindowState {
    /// Whether the window has a surface to draw on.
    pub(crate) fn is_visible(&self) -> bool {
        self.surface.borrow().is_some()
    }

    /// Draws on the native window that Android gave back, keeping the GPU's resources.
    pub(crate) fn surface_created(&self) {
        let Some(native_window) = self.app.native_window() else {
            return;
        };
        let size = native_size(&native_window);
        let instance = self
            .gpu_context
            .borrow()
            .as_ref()
            .map(|context| context.instance.clone());
        let Some(instance) = instance else {
            log::error!("cannot draw again: the GPU context is gone");
            return;
        };
        let replaced = self.renderer.borrow_mut().replace_surface(
            &Surface(native_window.clone()),
            surface_config(size),
            &instance,
        );
        if let Err(error) = replaced {
            log::error!("cannot draw on the new window: {error:#}");
            return;
        }
        self.surface.replace(Some(native_window));
        self.force_next_frame.set(true);
        self.visibility
            .with(|callback| callback(WindowVisibility::Visible));
        self.resized();
    }

    /// Lets go of the native window, which Android is destroying. Must happen before the event
    /// that announces it returns.
    pub(crate) fn surface_destroyed(&self) {
        self.overlay.borrow_mut().remove();
        self.renderer.borrow_mut().unconfigure_surface();
        if self.surface.take().is_some() {
            self.visibility
                .with(|callback| callback(WindowVisibility::Hidden));
        }
    }

    /// Reads the size and density again, and tells GPUI if they changed.
    pub(crate) fn resized(&self) {
        let Some(size) = self.surface.borrow().as_ref().map(native_size) else {
            return;
        };
        let scale_factor = scale_factor(&self.app);
        let size_changed = self.size.replace(size) != size;
        let scale_changed = self.scale_factor.replace(scale_factor) != scale_factor;
        if !size_changed && !scale_changed {
            return;
        }
        self.renderer.borrow_mut().update_drawable_size(size);
        let content_size = self.content_size();
        self.resize
            .with(|callback| callback(content_size, scale_factor));
        self.insets_changed();
    }

    /// Reads the system bars, cutouts and keyboard again, and tells GPUI if they changed.
    pub(crate) fn insets_changed(&self) {
        let insets = read_insets(&self.app, self.scale_factor.get());
        if *self.insets.borrow() == insets {
            return;
        }
        self.insets.replace(insets.clone());
        self.insets_changed.with(|callback| callback(insets));
    }

    /// Reads the light or dark mode again, after the configuration changed.
    pub(crate) fn configuration_changed(&self) {
        let appearance = appearance(&self.app);
        if self.appearance.replace(appearance) != appearance {
            self.appearance_changed.with(|callback| callback());
        }
        self.resized();
    }

    pub(crate) fn set_active(&self, active: bool) {
        if self.active.replace(active) != active {
            self.active_status.with(|callback| callback(active));
        }
    }

    /// Asks GPUI to draw a frame, at a vsync, after recovering from a lost GPU.
    pub(crate) fn request_frame(&self) {
        if !self.is_visible() {
            return;
        }
        if self.renderer.borrow().device_lost() {
            let Some(surface) = self.surface.borrow().clone() else {
                return;
            };
            if let Err(error) = self.renderer.borrow_mut().recover(&Surface(surface)) {
                log::error!("cannot recover from the lost GPU: {error:#}");
                return;
            }
            self.force_next_frame.set(true);
        }
        if self.renderer.borrow_mut().needs_redraw() {
            self.force_next_frame.set(true);
        }
        let force_render = self.force_next_frame.replace(false);
        self.request_frame.with(|callback| {
            callback(RequestFrameOptions {
                require_presentation: force_render,
                force_render,
                ..Default::default()
            })
        });
        self.update_keyboard();
    }

    /// Hands an input event to GPUI, and says whether it was used.
    pub(crate) fn handle_input(&self, event: &InputEvent<'_>) -> InputStatus {
        let status = match event {
            InputEvent::MotionEvent(motion) => {
                for touch in events::touches(motion, self.scale_factor.get()) {
                    self.dispatch(PlatformInput::Touch(touch));
                }
                InputStatus::Handled
            }
            InputEvent::KeyEvent(key) => self.handle_key(key),
            InputEvent::TextEvent(state) => {
                self.apply_keyboard(state);
                InputStatus::Handled
            }
            // The confirm key of the keyboard, whatever its label: Enter for GPUI.
            InputEvent::TextAction(_) => {
                self.press("enter");
                InputStatus::Handled
            }
            _ => InputStatus::Unhandled,
        };
        self.update_keyboard();
        status
    }

    /// Gives GPUI the back key, and the keys of a keyboard that GPUI's text inputs handle:
    /// Enter, the deletions and the arrows, which some soft keyboards send as keys (the
    /// caret moved by a slide on the space bar), and the letters of shortcuts, with Ctrl.
    /// Every other key, such as the volume, is left to Android, and the letters typed to the
    /// soft keyboard's text input.
    fn handle_key(&self, key: &KeyEvent<'_>) -> InputStatus {
        let meta = key.meta_state();
        let name = match key.key_code() {
            Keycode::Back => BACK_KEY,
            Keycode::Enter | Keycode::NumpadEnter => "enter",
            Keycode::Del => "backspace",
            Keycode::ForwardDel => "delete",
            Keycode::DpadLeft => "left",
            Keycode::DpadRight => "right",
            Keycode::DpadUp => "up",
            Keycode::DpadDown => "down",
            Keycode::MoveHome => "home",
            Keycode::MoveEnd => "end",
            Keycode::A if meta.ctrl_on() => "a",
            Keycode::C if meta.ctrl_on() => "c",
            Keycode::V if meta.ctrl_on() => "v",
            Keycode::X if meta.ctrl_on() => "x",
            Keycode::Y if meta.ctrl_on() => "y",
            Keycode::Z if meta.ctrl_on() => "z",
            _ => return InputStatus::Unhandled,
        };
        let keystroke = Keystroke {
            modifiers: Modifiers {
                control: meta.ctrl_on(),
                alt: meta.alt_on(),
                shift: meta.shift_on(),
                platform: meta.meta_on(),
                function: false,
            },
            key: name.to_owned(),
            key_char: None,
        };
        if name != BACK_KEY {
            match key.action() {
                KeyAction::Down => {
                    self.dispatch(PlatformInput::KeyDown(KeyDownEvent {
                        keystroke,
                        is_held: key.repeat_count() > 0,
                        prefer_character_input: false,
                    }));
                }
                KeyAction::Up => {
                    self.dispatch(PlatformInput::KeyUp(KeyUpEvent { keystroke }));
                }
                _ => {}
            }
            return InputStatus::Handled;
        }
        match key.action() {
            KeyAction::Down => {
                let result = self.dispatch(PlatformInput::KeyDown(KeyDownEvent {
                    keystroke,
                    is_held: key.repeat_count() > 0,
                    prefer_character_input: false,
                }));
                self.back_handled
                    .set(result.is_some_and(|result| !result.propagate));
            }
            KeyAction::Up => {
                self.dispatch(PlatformInput::KeyUp(KeyUpEvent { keystroke }));
            }
            _ => {}
        }
        if self.back_handled.get() {
            InputStatus::Handled
        } else {
            InputStatus::Unhandled
        }
    }

    /// Presses and releases a key.
    fn press(&self, key: &str) {
        let keystroke = Keystroke {
            modifiers: Modifiers::default(),
            key: key.to_owned(),
            key_char: None,
        };
        self.dispatch(PlatformInput::KeyDown(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        }));
        self.dispatch(PlatformInput::KeyUp(KeyUpEvent { keystroke }));
    }

    /// Applies what the keyboard typed to the focused text input.
    fn apply_keyboard(&self, state: &TextInputState) {
        let field = self
            .input_handler
            .with(|handler| handler.focus_id())
            .flatten();
        match self.keyboard_copy.borrow_mut().edit(field, state) {
            KeyboardEdit::Apply => {}
            KeyboardEdit::Echo => return,
            KeyboardEdit::OtherField => {
                self.keyboard_outdated.set(true);
                return;
            }
            KeyboardEdit::Stale => return,
        }
        self.applying_keyboard.set(true);
        self.input_handler
            .with(|handler| text_input::apply(handler, state));
        self.applying_keyboard.set(false);
    }

    /// Gives the keyboard the text input as it is now, if it changed on its own.
    fn update_keyboard(&self) {
        if !self.keyboard_outdated.replace(false) {
            return;
        }
        let Some((field, Some(state))) = self
            .input_handler
            .with(|handler| (handler.focus_id(), text_input::state_of(handler)))
        else {
            return;
        };
        self.keyboard_copy.borrow_mut().sent(field, &state);
        self.app.set_text_input_state(state);
    }

    fn dispatch(&self, input: PlatformInput) -> Option<DispatchEventResult> {
        self.input.with(|callback| callback(input))
    }

    /// Tells GPUI that the window is gone for good, with its activity.
    pub(crate) fn close(&self) {
        if let Some(callback) = self.close.take() {
            callback();
        }
    }

    fn content_size(&self) -> Size<Pixels> {
        let size = self.size.get();
        let scale_factor = self.scale_factor.get();
        Size::new(
            px(size.width.0 as f32 / scale_factor),
            px(size.height.0 as f32 / scale_factor),
        )
    }
}

impl HasWindowHandle for AndroidWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let surface = self.0.surface.borrow();
        let native_window = surface.as_ref().ok_or(HandleError::Unavailable)?;
        let pointer =
            NonNull::new(native_window.ptr().as_ptr().cast()).ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(pointer));
        // SAFETY: the native window stays valid until Android destroys it, which the platform
        // waits for: it drops it in `surface_destroyed`, called before the window goes.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for AndroidWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(android_display_handle())
    }
}

impl HasWindowHandle for Surface {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        self.0.window_handle()
    }
}

impl HasDisplayHandle for Surface {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(android_display_handle())
    }
}

impl PlatformWindow for AndroidWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(Point::default(), self.0.content_size())
    }

    fn is_maximized(&self) -> bool {
        true
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Fullscreen(self.bounds())
    }

    fn content_size(&self) -> Size<Pixels> {
        self.0.content_size()
    }

    fn resize(&mut self, _size: Size<Pixels>) {
        // The activity's window has the size Android gives it.
    }

    fn scale_factor(&self) -> f32 {
        self.0.scale_factor.get()
    }

    fn appearance(&self) -> WindowAppearance {
        self.0.appearance.get()
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(Rc::new(AndroidDisplay::new(&self.0.app)))
    }

    fn mouse_position(&self) -> Point<Pixels> {
        Point::default()
    }

    fn modifiers(&self) -> Modifiers {
        Modifiers::default()
    }

    fn capslock(&self) -> Capslock {
        Capslock { on: false }
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        if input_handler.focus_id() != self.0.keyboard_copy.borrow().field() {
            self.0.keyboard_outdated.set(true);
        }
        self.0.input_handler.set(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.0.input_handler.take()
    }

    fn show_soft_keyboard(&self) {
        self.0.keyboard_outdated.set(true);
        self.0.app.show_soft_input(false);
    }

    fn hide_soft_keyboard(&self) {
        self.0.app.hide_soft_input(false);
    }

    fn set_text_input_configuration(&mut self, configuration: TextInputConfiguration) {
        let (input_type, action, options) = text_input::editor_info(&configuration);
        self.0.app.set_ime_editor_info(input_type, action, options);
    }

    fn text_input_state_changed(&self, change: TextInputStateChange) {
        match change {
            TextInputStateChange::FocusLost => self.0.app.hide_soft_input(false),
            TextInputStateChange::FocusGained
            | TextInputStateChange::SelectionChanged
            | TextInputStateChange::ContentChanged => {
                if !self.0.applying_keyboard.get() {
                    self.0.keyboard_outdated.set(true);
                }
            }
        }
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<futures::channel::oneshot::Receiver<usize>> {
        // GPUI draws its own prompt.
        None
    }

    fn activate(&self) {}

    fn is_active(&self) -> bool {
        self.0.active.get()
    }

    fn visibility(&self) -> WindowVisibility {
        if self.0.is_visible() {
            WindowVisibility::Visible
        } else {
            WindowVisibility::Hidden
        }
    }

    fn is_hovered(&self) -> bool {
        false
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        WindowBackgroundAppearance::Opaque
    }

    fn set_background_appearance(&self, _background_appearance: WindowBackgroundAppearance) {}

    fn set_title(&mut self, _title: &str) {
        // The activity's label, from the manifest, is its title.
    }

    fn minimize(&self) {}

    fn zoom(&self) {}

    fn toggle_fullscreen(&self) {}

    fn is_fullscreen(&self) -> bool {
        true
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.0.request_frame.set(callback);
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {
        self.0.input.set(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.active_status.set(callback);
    }

    fn on_visibility_change(&self, callback: Box<dyn FnMut(WindowVisibility)>) {
        self.0.visibility.set(callback);
    }

    fn on_hover_status_change(&self, _callback: Box<dyn FnMut(bool)>) {}

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.0.resize.set(callback);
    }

    fn on_moved(&self, _callback: Box<dyn FnMut()>) {}

    fn on_display_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn on_should_close(&self, _callback: Box<dyn FnMut() -> bool>) {
        // Android closes the activity without asking.
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.0.close.set(callback);
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.appearance_changed.set(callback);
    }

    fn draw(&self, scene: &Scene) -> DrawOutcome {
        let mut overlay = self.0.overlay.borrow_mut();
        let prepared = overlay.prepare(scene, self.0.surface.borrow().as_ref());
        let overlaid = prepared.as_ref().map(|(overlaid, _)| *overlaid);
        if !self
            .0
            .renderer
            .borrow_mut()
            .draw_with_overlay(scene, overlaid)
        {
            return DrawOutcome::Deferred;
        }
        // The window erased the frame's place: the layer shows it there from now on.
        match prepared {
            Some((_, placement)) => overlay.show_drawn(placement),
            None => overlay.remove(),
        }
        DrawOutcome::Presented
    }

    fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
        self.0.renderer.borrow().sprite_atlas().clone()
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.0.renderer.borrow().gpu_specs()
    }

    fn prepare_surface(&self, frame: &std::sync::Arc<gpui::HardwareBufferFrame>) -> bool {
        // The compositor shows the frame itself: the GPU need not import it.
        VideoOverlay::can_show(frame) || self.0.renderer.borrow_mut().prepare_surface(frame)
    }

    fn present_surface_frame(&self, frame: &std::sync::Arc<gpui::HardwareBufferFrame>) -> bool {
        self.0.overlay.borrow_mut().replace_frame(frame)
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {}

    fn insets(&self) -> WindowInsets {
        self.0.insets.borrow().clone()
    }

    fn on_insets_changed(&self, callback: Box<dyn FnMut(WindowInsets)>) {
        self.0.insets_changed.set(callback);
    }
}

impl Drop for AndroidWindow {
    fn drop(&mut self) {
        self.0.overlay.borrow_mut().remove();
        self.0.renderer.borrow_mut().destroy();
    }
}

fn android_display_handle() -> DisplayHandle<'static> {
    let raw = RawDisplayHandle::Android(AndroidDisplayHandle::new());
    // SAFETY: an Android display handle carries no pointer, so it cannot dangle.
    unsafe { DisplayHandle::borrow_raw(raw) }
}

fn native_size(native_window: &NativeWindow) -> Size<DevicePixels> {
    Size::new(
        DevicePixels(native_window.width()),
        DevicePixels(native_window.height()),
    )
}

fn surface_config(size: Size<DevicePixels>) -> WgpuSurfaceConfig {
    WgpuSurfaceConfig {
        size,
        // A video's layer shows through where the window erases its frames.
        transparent: true,
        // Unlike FIFO, presenting never blocks on a swapchain that Android is tearing down.
        preferred_present_mode: Some(gpui_renderer_wgpu::wgpu::PresentMode::Mailbox),
    }
}

/// Device pixels per logical pixel: Android's density, where 160 dpi is 1.
fn scale_factor(app: &AndroidApp) -> f32 {
    let density = app.config().density().unwrap_or(160);
    density as f32 / 160.
}

fn appearance(app: &AndroidApp) -> WindowAppearance {
    match app.config().ui_mode_night() {
        UiModeNight::Yes => WindowAppearance::Dark,
        _ => WindowAppearance::Light,
    }
}

/// The insets of the window, in logical pixels. The safe area avoids both the system bars and
/// the display's cutouts. The system gestures stay when the bars are hidden.
fn read_insets(app: &AndroidApp, scale_factor: f32) -> WindowInsets {
    let edges = |kind| {
        app.window_insets(kind)
            .map(|rect| Edges {
                top: px(rect.top as f32 / scale_factor),
                right: px(rect.right as f32 / scale_factor),
                bottom: px(rect.bottom as f32 / scale_factor),
                left: px(rect.left as f32 / scale_factor),
            })
            .unwrap_or_default()
    };
    let bars = edges(InsetType::SystemBars);
    let cutout = edges(InsetType::DisplayCutout);
    WindowInsets {
        safe_area: Edges {
            top: bars.top.max(cutout.top),
            right: bars.right.max(cutout.right),
            bottom: bars.bottom.max(cutout.bottom),
            left: bars.left.max(cutout.left),
        },
        ime: edges(InsetType::Ime),
        system_gestures: edges(InsetType::MandatorySystemGestures),
        corner_radii: Corners::default(),
    }
}
