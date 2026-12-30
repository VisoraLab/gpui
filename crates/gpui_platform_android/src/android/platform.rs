//! The Android platform: the event loop of the `android_main` thread, which runs GPUI's
//! main-thread tasks, the activity's events and input, and frames at each vsync.

use super::{
    CallbackSlot,
    dispatcher::{self, AndroidDispatcher},
    display::AndroidDisplay,
    vsync::Vsync,
    window::{AndroidWindow, WindowState},
};
use android_activity::{AndroidApp, MainEvent, PollEvent};
use anyhow::anyhow;
use futures::channel::oneshot;
use gpui::{
    ActivityGuard, AnyWindowHandle, AppLifecyclePhase, ClipboardItem, CursorStyle,
    ForegroundExecutor, PathPromptOptions, Platform, PlatformDisplay, PlatformKeyboardLayout,
    PlatformTextSystem, PlatformWindow, PriorityQueueReceiver, Result, RunnableVariant, Task,
    WindowAppearance, WindowParams,
};
use gpui_renderer_wgpu::CosmicTextSystem;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};

/// How long the loop runs queued tasks before it looks at input and frames again.
const TASK_BUDGET: Duration = Duration::from_millis(4);

pub struct AndroidPlatform(Rc<PlatformState>);

struct PlatformState {
    app: AndroidApp,
    foreground_executor: ForegroundExecutor,
    main_tasks: RefCell<PriorityQueueReceiver<RunnableVariant>>,
    text_system: Arc<CosmicTextSystem>,
    window: RefCell<Weak<WindowState>>,
    vsync: Vsync,
    quit_requested: Cell<bool>,
    lifecycle: CallbackSlot<Box<dyn FnMut(AppLifecyclePhase)>>,
    memory_warning: CallbackSlot<Box<dyn FnMut()>>,
    quit: CallbackSlot<Box<dyn FnMut() -> bool>>,
}

/// What the activity said during one poll of the looper, handled once the poll returns.
enum Notice {
    WindowCreated,
    WindowDestroyed,
    Resized,
    Redraw,
    InsetsChanged,
    ConfigurationChanged,
    Focus(bool),
    Lifecycle(AppLifecyclePhase),
    LowMemory,
    Destroyed,
}

/// The keyboard layout, unknown: the soft keyboard types text, not keys.
struct AndroidKeyboardLayout;

impl AndroidPlatform {
    /// Returns the platform of the activity. Call it on the `android_main` thread.
    pub fn new(app: AndroidApp) -> Self {
        let (dispatcher, main_tasks) = AndroidDispatcher::new(app.create_waker());
        let state = PlatformState {
            foreground_executor: ForegroundExecutor::new(Arc::new(dispatcher)),
            main_tasks: RefCell::new(main_tasks),
            text_system: Arc::new(CosmicTextSystem::new("Roboto")),
            window: RefCell::new(Weak::new()),
            vsync: Vsync::new(),
            quit_requested: Cell::new(false),
            lifecycle: CallbackSlot::default(),
            memory_warning: CallbackSlot::default(),
            quit: CallbackSlot::default(),
            app,
        };
        Self(Rc::new(state))
    }
}

impl PlatformState {
    fn window(&self) -> Option<Rc<WindowState>> {
        self.window.borrow().upgrade()
    }

    /// Runs the event loop until the activity is destroyed or GPUI quits. GPUI starts once
    /// Android gives the activity its window, since its first window needs it.
    fn run(&self, on_finish_launching: Box<dyn FnOnce()>) {
        let mut launch = Some(on_finish_launching);
        let mut notices = Vec::new();
        while !self.quit_requested.get() {
            self.run_main_tasks();
            if self.window().is_some_and(|window| window.is_visible()) {
                self.vsync.request();
            }
            self.app.poll_events(None, |event| {
                if let PollEvent::Main(event) = event {
                    self.receive(event, &mut notices);
                }
            });
            for notice in notices.drain(..) {
                self.handle(notice, &mut launch);
            }
            // A destroyed activity has no input left to read.
            if self.quit_requested.get() {
                break;
            }
            self.handle_input();
            if self.vsync.take()
                && let Some(window) = self.window()
            {
                window.request_frame();
            }
        }
        self.quit.with(|callback| callback());
    }

    /// Runs GPUI's queued main-thread tasks, for a while at most.
    fn run_main_tasks(&self) {
        let started = Instant::now();
        loop {
            let task = self.main_tasks.borrow_mut().try_pop();
            let Ok(Some(task)) = task else {
                return;
            };
            dispatcher::run(task);
            if started.elapsed() > TASK_BUDGET {
                // Come back to the rest once input and frames had their turn.
                self.app.create_waker().wake();
                return;
            }
        }
    }

    /// Notes an event of the activity, to handle once the poll returns. A window that Android
    /// is destroying is let go of now: it is gone once this returns.
    fn receive(&self, event: MainEvent<'_>, notices: &mut Vec<Notice>) {
        let notice = match event {
            MainEvent::InitWindow { .. } => Notice::WindowCreated,
            MainEvent::TerminateWindow { .. } => {
                if let Some(window) = self.window() {
                    window.surface_destroyed();
                }
                Notice::WindowDestroyed
            }
            MainEvent::WindowResized { .. } | MainEvent::ContentRectChanged { .. } => {
                Notice::Resized
            }
            MainEvent::RedrawNeeded { .. } => Notice::Redraw,
            MainEvent::InsetsChanged { .. } => Notice::InsetsChanged,
            MainEvent::ConfigChanged { .. } => Notice::ConfigurationChanged,
            MainEvent::GainedFocus => Notice::Focus(true),
            MainEvent::LostFocus => Notice::Focus(false),
            MainEvent::Start => Notice::Lifecycle(AppLifecyclePhase::Foreground),
            MainEvent::Resume { .. } => Notice::Lifecycle(AppLifecyclePhase::Active),
            MainEvent::Pause => Notice::Lifecycle(AppLifecyclePhase::Inactive),
            MainEvent::Stop => Notice::Lifecycle(AppLifecyclePhase::Background),
            MainEvent::LowMemory => Notice::LowMemory,
            MainEvent::Destroy => Notice::Destroyed,
            // Input is read after each poll; GPUI keeps no state for Android to save.
            MainEvent::InputAvailable | MainEvent::SaveState { .. } => return,
            _ => return,
        };
        notices.push(notice);
    }

    fn handle(&self, notice: Notice, launch: &mut Option<Box<dyn FnOnce()>>) {
        match notice {
            Notice::WindowCreated => match launch.take() {
                Some(launch) => launch(),
                None => {
                    if let Some(window) = self.window() {
                        window.surface_created();
                    }
                }
            },
            // Already handled while polling.
            Notice::WindowDestroyed => {}
            Notice::Resized => self.with_window(|window| window.resized()),
            Notice::Redraw => self.with_window(|window| window.request_frame()),
            Notice::InsetsChanged => self.with_window(|window| window.insets_changed()),
            Notice::ConfigurationChanged => {
                self.with_window(|window| window.configuration_changed())
            }
            Notice::Focus(active) => self.with_window(|window| window.set_active(active)),
            Notice::Lifecycle(phase) => {
                self.lifecycle.with(|callback| callback(phase));
            }
            Notice::LowMemory => {
                self.memory_warning.with(|callback| callback());
            }
            Notice::Destroyed => {
                self.with_window(|window| window.close());
                self.quit_requested.set(true);
            }
        }
    }

    fn with_window(&self, callback: impl FnOnce(&WindowState)) {
        if let Some(window) = self.window() {
            callback(&window);
        }
    }

    /// Hands the pending input events to the window.
    fn handle_input(&self) {
        let window = self.window();
        let Ok(mut events) = self.app.input_events_iter() else {
            return;
        };
        while events.next(|event| match &window {
            Some(window) => window.handle_input(event),
            None => android_activity::InputStatus::Unhandled,
        }) {}
    }
}

impl Platform for AndroidPlatform {
    fn platform_info(&self) -> gpui::PlatformInfo {
        gpui::PlatformInfo {
            os: gpui::OperatingSystem::Android,
            target: gpui::PlatformTarget::Native,
        }
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.0.foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.0.text_system.clone()
    }

    fn run(&self, on_finish_launching: Box<dyn 'static + FnOnce()>) {
        self.0.run(on_finish_launching);
    }

    fn quit(&self) {
        // The loop ends, and with it `run`: `android_main` can return.
        self.0.quit_requested.set(true);
        self.0.app.create_waker().wake();
    }

    fn restart(&self, _binary_path: Option<PathBuf>, _arguments: Vec<std::ffi::OsString>) {
        log::warn!("Android applications cannot restart themselves");
    }

    fn activate(&self, _ignoring_other_apps: bool) {}

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        vec![Rc::new(AndroidDisplay::new(&self.0.app))]
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(Rc::new(AndroidDisplay::new(&self.0.app)))
    }

    fn on_displays_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn active_window(&self) -> Option<AnyWindowHandle> {
        None
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> anyhow::Result<Box<dyn PlatformWindow>> {
        if self.0.window().is_some() {
            anyhow::bail!("an Android activity has a single window");
        }
        let window = AndroidWindow::new(handle, options, &self.0.app)?;
        self.0.window.replace(Rc::downgrade(&window.0));
        Ok(Box::new(window))
    }

    fn window_appearance(&self) -> WindowAppearance {
        match self.0.app.config().ui_mode_night() {
            ndk::configuration::UiModeNight::Yes => WindowAppearance::Dark,
            _ => WindowAppearance::Light,
        }
    }

    fn open_url(&self, url: &str) {
        log::warn!("cannot open {url}: not supported on Android yet");
    }

    fn on_open_urls(&self, _callback: Box<dyn FnMut(Vec<String>)>) {}

    fn register_url_scheme(&self, _url: &str) -> Task<Result<()>> {
        // URL schemes are declared in the manifest.
        Task::ready(Ok(()))
    }

    fn prompt_for_paths(
        &self,
        _options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        unsupported("cannot pick files: not supported on Android yet")
    }

    fn prompt_for_new_path(
        &self,
        _directory: &Path,
        _suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        unsupported("cannot pick a path: not supported on Android yet")
    }

    fn reveal_path(&self, _path: &Path) {}

    fn open_with_system(&self, _path: &Path) {}

    fn on_quit(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.quit.set(callback);
    }

    fn on_reopen(&self, _callback: Box<dyn FnMut()>) {}

    fn on_app_lifecycle(&self, callback: Box<dyn FnMut(AppLifecyclePhase)>) {
        self.0.lifecycle.set(callback);
    }

    fn on_memory_warning(&self, callback: Box<dyn FnMut()>) {
        self.0.memory_warning.set(callback);
    }

    fn prevent_app_nap(&self, _reason: &str) -> ActivityGuard {
        ActivityGuard::noop()
    }

    fn prevent_idle_sleep(&self, _reason: &str) -> Task<Result<ActivityGuard>> {
        Task::ready(Err(anyhow!(
            "cannot keep the screen on: not supported on Android yet"
        )))
    }

    fn app_path(&self) -> Result<PathBuf> {
        Err(anyhow!("an Android application has no path"))
    }

    fn path_for_auxiliary_executable(&self, _name: &str) -> Result<PathBuf> {
        Err(anyhow!(
            "an Android application has no auxiliary executables"
        ))
    }

    fn set_cursor_style(&self, _style: CursorStyle) {}

    fn hide_cursor_until_mouse_moves(&self) {}

    fn is_cursor_visible(&self) -> bool {
        false
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        true
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        None
    }

    fn write_to_clipboard(&self, _item: ClipboardItem) {}

    fn write_credentials(&self, _url: &str, _username: &str, _password: &[u8]) -> Task<Result<()>> {
        Task::ready(Err(anyhow!(
            "cannot store credentials: not supported on Android yet"
        )))
    }

    fn read_credentials(&self, _url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        Task::ready(Err(anyhow!(
            "cannot read credentials: not supported on Android yet"
        )))
    }

    fn delete_credentials(&self, _url: &str) -> Task<Result<()>> {
        Task::ready(Err(anyhow!(
            "cannot delete credentials: not supported on Android yet"
        )))
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(AndroidKeyboardLayout)
    }

    fn on_keyboard_layout_change(&self, _callback: Box<dyn FnMut()>) {}
}

impl PlatformKeyboardLayout for AndroidKeyboardLayout {
    fn id(&self) -> &str {
        "android"
    }

    fn name(&self) -> &str {
        "Android"
    }
}

/// A prompt that fails at once, with `message`.
fn unsupported<T>(message: &'static str) -> oneshot::Receiver<Result<T>> {
    let (sender, receiver) = oneshot::channel();
    if sender.send(Err(anyhow!(message))).is_err() {
        log::debug!("the prompt was dropped before it failed");
    }
    receiver
}
