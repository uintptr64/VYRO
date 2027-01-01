//! Window and application lifecycle state.
//!
//! The lifecycle owns the decisions the window backend must not make: close-to-tray,
//! tray show/hide and recreation, always-on-top, bounds/maximized persistence,
//! start-hidden (tray-only start), the changelog trigger and the crash screen state.
//! It is deliberately windowing-toolkit agnostic; [`WindowBackend`] is the seam the
//! eframe shell implements and tests record.

use std::sync::{Arc, Mutex, PoisonError};

use ytm_core::Rect;
use ytm_state::StateStore;
use ytm_store::SettingsStore;
use ytm_ui::{UiEvent, WindowState};

use crate::channel::UiChannel;

/// What the window backend should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowCommand {
    /// Make the main window visible and focus it.
    Show,
    /// Hide the main window without destroying it (close-to-tray).
    Hide,
    /// Ask the windowing loop to close (a real quit).
    Close,
    /// Minimize the main window.
    Minimize,
    /// Toggle maximize/restore.
    ToggleMaximize,
    /// Change the always-on-top flag.
    SetAlwaysOnTop(bool),
    /// Recreate a destroyed window from the saved/current bounds.
    Recreate,
    /// Request the user's attention (taskbar/dock flash).
    RequestAttention(bool),
}

/// The windowing backend seam.
pub trait WindowBackend: Send + Sync {
    /// Applies one window command. Must return promptly; never block on the UI thread.
    fn apply(&self, command: WindowCommand);
}

/// Records every command; used by headless tests.
#[derive(Debug, Default)]
pub struct RecordingWindowBackend {
    commands: Mutex<Vec<WindowCommand>>,
}

impl RecordingWindowBackend {
    /// Creates an empty recording backend.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every command recorded so far, in order.
    pub fn commands(&self) -> Vec<WindowCommand> {
        self.commands.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// Clears the recording.
    pub fn clear(&self) {
        self.commands.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
    }
}

impl WindowBackend for RecordingWindowBackend {
    fn apply(&self, command: WindowCommand) {
        self.commands.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(command);
    }
}

/// What should happen when the main window asks to close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    /// Hide the window and stay in the tray.
    HideToTray,
    /// Close the window and quit.
    Close,
}

/// Inputs for constructing a [`Lifecycle`].
pub struct LifecycleConfig {
    /// Settings store (read live for `general.hideToTrayOnClose` and metadata).
    pub store: SettingsStore,
    /// Persisted runtime state.
    pub state: StateStore,
    /// Window backend seam.
    pub backend: Arc<dyn WindowBackend>,
    /// UI event channel.
    pub channel: UiChannel,
    /// Whether the window starts hidden (tray-only start).
    pub start_hidden: bool,
    /// The product version used for the changelog acknowledgement.
    pub app_version: String,
}

/// A plain snapshot of lifecycle flags, for tests and the shell.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LifecycleSnapshot {
    /// Whether the main window is visible.
    pub visible: bool,
    /// Whether a window currently exists.
    pub window_alive: bool,
    /// Always-on-top flag.
    pub always_on_top: bool,
    /// Maximized flag.
    pub maximized: bool,
    /// Fullscreen flag.
    pub fullscreen: bool,
    /// Focused flag.
    pub focused: bool,
    /// Hidden to tray after a close request.
    pub hidden_to_tray: bool,
    /// How many times a destroyed window was recreated.
    pub recreations: u32,
    /// Whether the crash screen is showing.
    pub crashed: bool,
    /// Safe crash message.
    pub crash_message: Option<String>,
    /// Redacted captured backtrace, when available.
    pub crash_stack: Option<String>,
    /// Whether the changelog screen is showing.
    pub changelog_visible: bool,
}

struct Inner {
    store: SettingsStore,
    state: StateStore,
    backend: Arc<dyn WindowBackend>,
    channel: UiChannel,
    app_version: String,
    snapshot: Mutex<LifecycleSnapshot>,
    on_quit: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
}

/// Window and application lifecycle decisions.
#[derive(Clone)]
pub struct Lifecycle {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Lifecycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lifecycle").field("snapshot", &self.snapshot()).finish()
    }
}

impl Lifecycle {
    /// Builds the lifecycle state. Touches no window; the backend only receives
    /// commands later.
    pub fn new(config: LifecycleConfig) -> Self {
        let maximized = config.state.read().window_maximized;
        let snapshot = LifecycleSnapshot {
            visible: !config.start_hidden,
            window_alive: true,
            always_on_top: false,
            maximized,
            fullscreen: false,
            focused: !config.start_hidden,
            hidden_to_tray: false,
            recreations: 0,
            crashed: false,
            crash_message: None,
            crash_stack: None,
            changelog_visible: false,
        };
        Self {
            inner: Arc::new(Inner {
                store: config.store,
                state: config.state,
                backend: config.backend,
                channel: config.channel,
                app_version: config.app_version,
                on_quit: std::sync::OnceLock::new(),
                snapshot: Mutex::new(snapshot),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LifecycleSnapshot> {
        self.inner.snapshot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A snapshot of every lifecycle flag.
    pub fn snapshot(&self) -> LifecycleSnapshot {
        self.lock().clone()
    }

    /// Whether the main window is visible.
    pub fn is_visible(&self) -> bool {
        self.lock().visible
    }

    /// Whether a main window currently exists.
    pub fn window_alive(&self) -> bool {
        self.lock().window_alive
    }

    /// How many times a destroyed window was recreated from the tray.
    pub fn recreations(&self) -> u32 {
        self.lock().recreations
    }

    /// Whether the crash screen is active.
    pub fn is_crashed(&self) -> bool {
        self.lock().crashed
    }

    /// The crash screen's safe message.
    pub fn crash_message(&self) -> Option<String> {
        self.lock().crash_message.clone()
    }

    /// The redacted crash backtrace, when captured.
    pub fn crash_stack(&self) -> Option<String> {
        self.lock().crash_stack.clone()
    }

    /// Requests the OS taskbar/dock attention flash (F058).
    pub fn request_attention(&self) {
        self.inner.backend.apply(WindowCommand::RequestAttention(true));
    }

    /// Whether the changelog screen is showing.
    pub fn changelog_visible(&self) -> bool {
        self.lock().changelog_visible
    }

    /// Runs `hook` whenever an explicit quit starts, before anything else.
    pub(crate) fn set_quit_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        let _ = self.inner.on_quit.set(Box::new(hook));
    }

    fn quitting(&self) {
        if let Some(hook) = self.inner.on_quit.get() {
            hook();
        }
    }

    /// The current window flags for the view model.
    pub fn window_state(&self) -> WindowState {
        let snapshot = self.lock();
        WindowState {
            maximized: snapshot.maximized,
            focused: snapshot.focused,
            fullscreen: snapshot.fullscreen,
            always_on_top: snapshot.always_on_top,
        }
    }

    fn push_window_state(&self) {
        let state = self.window_state();
        self.inner.channel.push(UiEvent::WindowState(state));
    }

    /// Saves the window bounds and maximized flag (called on resize/move/close).
    pub fn save_window_bounds(&self, bounds: Rect, maximized: bool) {
        self.inner.state.set_window_bounds(bounds);
        self.inner.state.set_window_maximized(maximized);
    }

    /// Handles a close request from the window manager or the close button.
    ///
    /// Saves bounds/maximized first, then hides to tray when
    /// `general.hideToTrayOnClose` is set, matching spec F038/F039.
    pub fn request_close(&self, bounds: Option<Rect>, maximized: Option<bool>) -> CloseDecision {
        if let Some(bounds) = bounds {
            self.inner.state.set_window_bounds(bounds);
        }
        if let Some(maximized) = maximized {
            self.inner.state.set_window_maximized(maximized);
        }
        // Without a tray there is no way back to a hidden window.
        let hide = !ytm_os::switches::get().no_tray
            && self.inner.store.get_bool("general.hideToTrayOnClose").unwrap_or(false);
        if hide {
            {
                let mut snapshot = self.lock();
                snapshot.visible = false;
                snapshot.hidden_to_tray = true;
                snapshot.focused = false;
            }
            self.inner.backend.apply(WindowCommand::Hide);
            self.push_window_state();
            CloseDecision::HideToTray
        } else {
            self.quitting();
            {
                let mut snapshot = self.lock();
                snapshot.visible = false;
                snapshot.window_alive = false;
                snapshot.focused = false;
                snapshot.hidden_to_tray = false;
            }
            self.inner.backend.apply(WindowCommand::Close);
            self.push_window_state();
            CloseDecision::Close
        }
    }

    /// Quits unconditionally (tray Quit / application quit), bypassing close-to-tray.
    pub fn request_quit(&self) {
        self.quitting();
        {
            let mut snapshot = self.lock();
            snapshot.visible = false;
            snapshot.window_alive = false;
            snapshot.focused = false;
            snapshot.hidden_to_tray = false;
        }
        self.inner.backend.apply(WindowCommand::Close);
        self.push_window_state();
    }

    /// Shows and focuses the main window, recreating it when it was destroyed.
    ///
    /// Returns `true` when a window was recreated.
    pub fn show_window(&self) -> bool {
        let recreated = {
            let mut snapshot = self.lock();
            let recreated = !snapshot.window_alive;
            snapshot.window_alive = true;
            snapshot.visible = true;
            snapshot.hidden_to_tray = false;
            snapshot.focused = true;
            if recreated {
                snapshot.recreations = snapshot.recreations.saturating_add(1);
            }
            recreated
        };
        if recreated {
            self.inner.backend.apply(WindowCommand::Recreate);
        }
        self.inner.backend.apply(WindowCommand::Show);
        self.push_window_state();
        recreated
    }

    /// Hides the main window without destroying it.
    pub fn hide_window(&self) {
        {
            let mut snapshot = self.lock();
            snapshot.visible = false;
            snapshot.hidden_to_tray = true;
            snapshot.focused = false;
        }
        self.inner.backend.apply(WindowCommand::Hide);
        self.push_window_state();
    }

    /// Toggles visibility (tray "Show/Hide Window").
    pub fn toggle_window(&self) {
        if self.is_visible() {
            self.hide_window();
        } else {
            let _ = self.show_window();
        }
    }

    /// Handles a tray icon click: show and focus the main window.
    pub fn on_tray_click(&self) {
        let _ = self.show_window();
    }

    /// Handles a second launch: show and focus the main window.
    pub fn on_second_instance(&self) {
        let _ = self.show_window();
    }

    /// Marks the window as destroyed by the OS (for example a renderer crash), so the
    /// next tray activation recreates it.
    pub fn window_destroyed(&self) {
        let mut snapshot = self.lock();
        snapshot.window_alive = false;
        snapshot.visible = false;
        snapshot.focused = false;
        drop(snapshot);
        self.push_window_state();
    }

    /// Minimizes the main window.
    pub fn minimize(&self) {
        self.inner.backend.apply(WindowCommand::Minimize);
        let mut snapshot = self.lock();
        snapshot.focused = false;
        drop(snapshot);
        self.push_window_state();
    }

    /// Toggles maximize/restore and persists the flag.
    pub fn toggle_maximize(&self) {
        let maximized = {
            let mut snapshot = self.lock();
            snapshot.maximized = !snapshot.maximized;
            snapshot.maximized
        };
        self.inner.state.set_window_maximized(maximized);
        self.inner.backend.apply(WindowCommand::ToggleMaximize);
        self.push_window_state();
    }

    /// Sets always-on-top and applies it to the window.
    pub fn set_always_on_top(&self, always_on_top: bool) {
        {
            let mut snapshot = self.lock();
            snapshot.always_on_top = always_on_top;
        }
        self.inner.backend.apply(WindowCommand::SetAlwaysOnTop(always_on_top));
        self.push_window_state();
    }

    /// Mirrors window flags reported by the windowing toolkit without sending
    /// commands back (maximize/focus/fullscreen can change via the window manager).
    pub fn sync_window_state(
        &self,
        maximized: Option<bool>,
        focused: Option<bool>,
        fullscreen: Option<bool>,
    ) {
        let changed = {
            let mut snapshot = self.lock();
            let mut changed = false;
            if let Some(maximized) = maximized
                && snapshot.maximized != maximized
            {
                snapshot.maximized = maximized;
                changed = true;
            }
            if let Some(focused) = focused
                && snapshot.focused != focused
            {
                snapshot.focused = focused;
                changed = true;
            }
            if let Some(fullscreen) = fullscreen
                && snapshot.fullscreen != fullscreen
            {
                snapshot.fullscreen = fullscreen;
                changed = true;
            }
            changed
        };
        if let Some(maximized) = maximized {
            let _ = self.inner.state.set_window_maximized(maximized);
        }
        if changed {
            self.push_window_state();
        }
    }

    /// Updates focus from the windowing toolkit.
    pub fn set_focused(&self, focused: bool) {
        let changed = {
            let mut snapshot = self.lock();
            if snapshot.focused == focused {
                false
            } else {
                snapshot.focused = focused;
                true
            }
        };
        if changed {
            self.push_window_state();
        }
    }

    /// Updates fullscreen from the windowing toolkit.
    pub fn set_fullscreen(&self, fullscreen: bool) {
        let changed = {
            let mut snapshot = self.lock();
            if snapshot.fullscreen == fullscreen {
                false
            } else {
                snapshot.fullscreen = fullscreen;
                true
            }
        };
        if changed {
            self.push_window_state();
        }
    }

    /// Shows the changelog when `metadata.appVersion` differs from the running version
    /// (spec F017).
    pub fn maybe_open_changelog(&self) -> bool {
        let previous = self.inner.store.get_string("metadata.appVersion");
        if previous.as_deref() != Some(self.inner.app_version.as_str()) {
            // Earlier builds numbered higher (2.x); that is not an update to announce.
            let parse = |text: &str| ytm_update::Version::parse(text).ok();
            let newer_before = previous
                .as_deref()
                .and_then(parse)
                .zip(parse(&self.inner.app_version))
                .is_some_and(|(before, now)| before.is_newer_than(&now));
            if newer_before {
                self.close_changelog();
                return false;
            }
            self.lock().changelog_visible = true;
            return true;
        }
        false
    }

    /// Closes the changelog and records the current app version (F057).
    pub fn close_changelog(&self) {
        let _ = self
            .inner
            .store
            .set("metadata.appVersion", serde_json::Value::String(self.inner.app_version.clone()));
        self.lock().changelog_visible = false;
    }

    /// Enters the crash screen state; state writes are blocked by the panic callback.
    pub fn enter_crash_screen(&self, message: impl Into<String>) {
        self.enter_crash_screen_with_stack(message, None);
    }

    /// Enters the crash screen with a captured (already formatted) stack.
    pub fn enter_crash_screen_with_stack(&self, message: impl Into<String>, stack: Option<String>) {
        let message = message.into();
        {
            let mut snapshot = self.lock();
            snapshot.crashed = true;
            snapshot.crash_message = Some(message.clone());
            snapshot.crash_stack = stack;
        }
        self.inner.channel.push(UiEvent::Toast(ytm_ui::Toast::error(format!(
            "VYRO stopped unexpectedly: {message}"
        ))));
    }

    /// Leaves the crash screen (only after a deliberate recovery).
    pub fn clear_crash_screen(&self) {
        let mut snapshot = self.lock();
        snapshot.crashed = false;
        snapshot.crash_message = None;
        snapshot.crash_stack = None;
    }
}
