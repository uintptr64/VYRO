//! `ytm-os` — everything that touches the operating system (spec §18–§22, §25).
//!
//! Owns the pieces the original spread across `TrayManager`, `TaskbarManager`,
//! `ShortcutManager`, `ProtocolManager`, the notifier and `xosms`:
//!
//! * **tray** — per-platform icon choice (including the Linux white/black/auto setting)
//!   and the exact context menu;
//! * **media controls** — MPRIS on Linux, SMTC on Windows, Now Playing on macOS;
//! * **shortcuts** — register/unregister the accelerators users already have stored in
//!   `shortcuts.*` and report which ones failed to register, honestly (including
//!   Wayland);
//! * **notifications** — one now-playing notification per track change;
//! * **autostart** — the "start on boot" login item;
//! * **single instance** — a second launch hands its arguments to the running copy;
//! * **deep links** — `ytmd://play/<videoId>/<playlistId>`;
//! * **external links** — open a URL in the browser only if the spec's allow-list
//!   accepts it.
//!
//! # No event loop of our own
//!
//! Everything is expressed as *data* plus a pumping function. The OS backends that need
//! to observe something (a D-Bus method call, a Win32 message, an AppKit notification)
//! turn it into an [`OsRequest`] and queue it; the front end drains the queue:
//!
//! ```
//! use ytm_core::Integration;
//! use ytm_os::{OsLayer, OsLayerConfig};
//!
//! let layer = OsLayer::new(OsLayerConfig::default());
//! // In the front end's own loop, as often as it likes (there is no callback into us):
//! for request in layer.pump() {
//!     println!("{request:?}");
//! }
//! // Enabling is what creates the tray, the media service and the shortcuts.
//! let _ = layer.enable();
//! ```
//!
//! [`OsLayer::pump`] never blocks and never assumes a windowing toolkit. A front end
//! with its own loop can call it from a timer; one without can call it from a thread.
//!
//! # Platform coverage
//!
//! The Linux backends are complete and exercised by tests against a private session bus
//! (`crates/ytm-os/tests/`). The Windows and macOS backends are written against the
//! documented Win32/AppKit/MediaPlayer APIs and compile-checked for their targets but
//! have not been *run* — `docs/DECISIONS.md` D-018 records what that means.

// `forbid(unsafe_code)` everywhere except the two Apple/Microsoft bindings: the `windows`
// crate's 0.62 generation marks the `Shell_NotifyIcon`/`RegisterHotKey`/`WinHttp*` family
// `unsafe` (raw pointers and out-params), and `objc2` marks every Objective-C message send
// `unsafe` by design. Each block says which API it calls and why the pointer is valid;
// the pure modules (deep links, the accelerator grammar, the tray model, media translation,
// notifications, shortcuts, single instance, external links) stay safe Rust on every
// platform.
#![cfg_attr(not(any(target_os = "windows", target_os = "macos")), deny(unsafe_code))]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod accelerator;
pub mod app_menu;
pub mod autostart;
pub mod deeplink;
pub mod diag;
pub mod external;
pub mod file_dialog;
pub mod legacy_instance;
pub mod media;
pub mod message_box;
pub mod notifications;
pub mod open_url;
pub mod protocol;
pub mod shortcuts;
pub mod single_instance;
pub mod stdio;
pub mod switches;
pub mod taskbar;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod taskbar_worker;
pub mod tray;
mod windows_shared;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows_impl;
#[cfg(target_os = "windows")]
pub use windows_impl::pipe::{NamedPipeClientStream, create_private_named_pipe_server};

pub use autostart::{Autostart, AutostartState};

/// The hour of the day where this computer is, `0..24`, for a greeting.
/// `None` when the system does not say.
#[cfg(unix)]
pub fn local_hour() -> Option<u8> {
    let mut parts = std::mem::MaybeUninit::<libc::tm>::uninit();
    // `time` accepts null; `localtime_r` writes only into `parts` and returns
    // null when it could not.
    #[allow(unsafe_code)]
    let parts = unsafe {
        let now = libc::time(std::ptr::null_mut());
        if libc::localtime_r(&now, parts.as_mut_ptr()).is_null() {
            return None;
        }
        parts.assume_init()
    };
    u8::try_from(parts.tm_hour).ok()
}

/// The hour of the day where this computer is, `0..24`, for a greeting.
#[cfg(target_os = "windows")]
pub fn local_hour() -> Option<u8> {
    // Takes no argument and cannot fail.
    #[allow(unsafe_code)]
    let now = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    u8::try_from(now.wHour).ok()
}

/// Unknown on this system.
#[cfg(not(any(unix, target_os = "windows")))]
pub fn local_hour() -> Option<u8> {
    None
}
pub use deeplink::{DeepLink, DeepLinkError};
pub use external::{ExternalLinkPolicy, ExternalLinkVerdict};
pub use file_dialog::pick_css_file;
pub use media::{MediaControl, MediaOutcome, MediaSnapshot};
pub use notifications::{Notification, NotificationService};
pub use protocol::{ProtocolHandler, ProtocolState};
pub use shortcuts::{
    ShortcutAction, ShortcutBackend, ShortcutFailure, ShortcutManager, ShortcutOutcome,
    ShortcutTable,
};
pub use single_instance::{Launch, SingleInstance};

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ytm_core::{CoreError, Integration};

/// A labelled guard held while the window thread does OS work.
pub type UiWatch = fn(&'static str) -> Box<dyn std::any::Any>;

static UI_WATCH: std::sync::OnceLock<UiWatch> = std::sync::OnceLock::new();

/// Lets the app's watchdog name the work done inside window procedures.
pub fn set_ui_watch(watch: UiWatch) {
    let _ = UI_WATCH.set(watch);
}

#[cfg(target_os = "windows")]
pub(crate) fn ui_watch(name: &'static str) -> Option<Box<dyn std::any::Any>> {
    UI_WATCH.get().map(|watch| watch(name))
}

/// Which OS this build runs on, for the decisions that genuinely differ per platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// Windows.
    Windows,
    /// macOS.
    MacOs,
    /// Linux (X11 or Wayland).
    Linux,
    /// Anything else; features degrade gracefully.
    Other,
}

impl Platform {
    /// The platform this binary was compiled for.
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Platform::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Platform::MacOs
        }
        #[cfg(target_os = "linux")]
        {
            Platform::Linux
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            Platform::Other
        }
    }

    /// Whether the taskbar thumbnail buttons and progress bar exist (Windows only, §21).
    pub const fn has_taskbar_controls(self) -> bool {
        matches!(self, Platform::Windows)
    }

    /// Whether the auto updater can work at all (Windows only, packaged builds; §23).
    pub const fn supports_auto_update(self) -> bool {
        matches!(self, Platform::Windows)
    }

    /// Whether the enhanced media service is offered in the UI (§19).
    ///
    /// Windows and Linux, as in the original; macOS showed "This integration is not
    /// available on your platform". The macOS Now Playing backend still runs, so the
    /// media keys work; see `docs/DECISIONS.md` D-020.
    pub const fn supports_enhanced_media(self) -> bool {
        matches!(self, Platform::Windows | Platform::Linux)
    }

    /// Whether a normal application menu is installed (macOS only; elsewhere the
    /// original removed the menu entirely for startup speed, §3).
    pub const fn has_app_menu(self) -> bool {
        matches!(self, Platform::MacOs)
    }

    /// Whether the "hide to tray on close" setting is shown (hidden on macOS).
    pub const fn shows_hide_to_tray(self) -> bool {
        !matches!(self, Platform::MacOs)
    }

    /// Whether this platform has a global-shortcut backend at all.
    ///
    /// The honest per-session answer for Linux comes from
    /// [`shortcuts::ShortcutManager::backend_note`].
    pub const fn has_global_shortcuts(self) -> bool {
        !matches!(self, Platform::Other)
    }
}

/// Which windowing session a Linux desktop is in.
///
/// Decides whether a global shortcut can be registered at all. The spec has no story
/// for Wayland (§22 predates it being the default); see `docs/DECISIONS.md` D-019.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// `X11`: `XGrabKey` works for any client.
    X11,
    /// Wayland: a client cannot see global key presses.
    Wayland,
    /// Unknown; treated like Wayland, because promising a shortcut that will never fire
    /// is worse than saying it cannot be registered.
    Unknown,
}

impl SessionKind {
    /// Detects the session from the environment.
    pub fn detect() -> Self {
        Self::from_vars(
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
            std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
            std::env::var("DISPLAY").ok().as_deref(),
        )
    }

    /// Pure form of [`SessionKind::detect`], so it can be tested without touching the
    /// process environment.
    pub fn from_vars(
        session_type: Option<&str>,
        wayland_display: Option<&str>,
        display: Option<&str>,
    ) -> Self {
        match session_type.map(str::trim) {
            Some(kind) if kind.eq_ignore_ascii_case("x11") => return Self::X11,
            Some(kind) if kind.eq_ignore_ascii_case("wayland") => return Self::Wayland,
            Some(kind) if !kind.is_empty() => return Self::Unknown,
            _ => {}
        }
        if wayland_display.is_some_and(|value| !value.is_empty()) {
            return Self::Wayland;
        }
        if display.is_some_and(|value| !value.is_empty()) {
            return Self::X11;
        }
        Self::Unknown
    }

    /// Whether a client can grab a key globally here.
    pub const fn can_grab_globally(self) -> bool {
        matches!(self, Self::X11)
    }
}

/// Everything [`OsLayer`] needs from the rest of the app.
///
/// Plain data only: the OS layer never reaches into the store, the app or the player.
/// The front end reads settings and calls [`OsLayer::apply_config`], and pushes player
/// state with [`OsLayer::update_player_state`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsLayerConfig {
    /// `appearance.trayIconStyle`: 0 auto, 1 white, 2 black (Linux only).
    pub tray_icon_style: u8,
    /// Whether the OS currently reports a dark colour scheme.
    pub dark_theme: bool,
    /// `general.showNotificationOnSongChange`.
    pub notify_on_song_change: bool,
    /// `general.startOnBoot`.
    pub start_on_boot: bool,
    /// `integrations.enhancedMediaServiceEnabled`.
    pub enhanced_media: bool,
    /// `playback.progressInTaskbar`.
    pub progress_in_taskbar: bool,
    /// The ten `shortcuts.*` values, in the spec's order.
    pub shortcuts: ShortcutTable,
    /// Directory holding the icons, or `None` for the platform default.
    pub icons_dir: Option<PathBuf>,
    /// The executable a second launch or the login item runs.
    pub executable: PathBuf,
    /// The main window's native handle, when the front end has one.
    ///
    /// Windows needs it for SMTC (the media controls are per-window) and for the taskbar
    /// buttons and progress bar; it is what the original's `BrowserWindow.getNativeWindowHandle()`
    /// handed to `xosms` and `setThumbarButtons`. Linux and macOS do not need it.
    pub window: Option<NativeWindow>,
}

impl NativeWindow {
    /// The raw `HWND` value when this is a Windows handle; `None` for other platforms.
    ///
    /// This is the single conversion the Windows media/taskbar backends use; exposing it
    /// keeps the handle interpretation testable without compiling Win32 code.
    pub const fn win32_hwnd(self) -> Option<isize> {
        match self {
            Self::Win32(raw) => Some(raw),
            Self::X11(_) | Self::MacOs(_) => None,
        }
    }
}

/// The usable work area of every monitor, primary monitor first, in physical pixels.
///
/// Windows supplies this for restoring a saved window onto a monitor that still exists
/// (`ytm-state::bounds::place`); other platforms return an empty list, which leaves the
/// saved bounds unchanged apart from the minimum-size clamp.
pub fn monitor_work_areas() -> Vec<ytm_core::Rect> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::monitors::work_areas()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

/// Runs a session-save callback on a helper thread and waits at most `budget` for it.
///
/// Used by the Windows `WM_ENDSESSION` handler: Microsoft recommends saving data when the
/// session ends, while the shutdown handshake must not block for long (Windows warns after
/// five seconds, and WM_QUERYENDSESSION says to return immediately and defer cleanup to
/// WM_ENDSESSION). The wait is strictly bounded; a slow flush continues in the background
/// but the window procedure returns within `budget`.
#[cfg_attr(all(not(target_os = "windows"), not(test)), allow(dead_code))]
pub(crate) fn run_bounded_session_save<F>(hook: F, budget: std::time::Duration)
where
    F: FnOnce() + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new().name("ytm-session-save".into()).spawn(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(hook));
        let _ = sender.try_send(());
    });
    if spawned.is_ok() {
        let _ = receiver.recv_timeout(budget);
    }
}

/// The work area and effective DPI scale of the active monitor (cursor monitor).
///
/// Only Windows supplies this today; other platforms return `None` and keep their
/// existing placement rules.
pub fn active_monitor_work_area() -> Option<(ytm_core::Rect, f32)> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::monitors::active_work_area()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Sets the explicit Windows AppUserModelID for this process (no-op elsewhere).
///
/// Matches the AUMID used for toasts and the Start-menu shortcut the installer creates, so
/// the taskbar button, notifications and media controls share one application identity
/// instead of being grouped under the executable path.
pub fn set_app_user_model_id() -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::raw::set_app_user_model_id(ytm_core::identity::WINDOWS_AUMID)
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// Creates the per-user Start-menu shortcut carrying the AppUserModelID used by
/// Windows notifications (installer or explicit portable choice).
pub fn install_start_menu_shortcut() -> Result<std::path::PathBuf, CoreError> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::installer_helper::install_start_menu_shortcut()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(CoreError::Unsupported("Windows Start-menu shortcut".into()))
    }
}

/// Removes the per-user Start-menu shortcut created by [`install_start_menu_shortcut`].
pub fn remove_start_menu_shortcut() -> Result<bool, CoreError> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::installer_helper::remove_start_menu_shortcut()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(CoreError::Unsupported("Windows Start-menu shortcut".into()))
    }
}

/// Ends this process now, running no exit handlers: the caller has saved
/// everything. A driver's or library's handler can take seconds, or never
/// return, and ending with `abort` would write a core dump of the whole process.
pub fn end_process(code: i32) -> ! {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: the pseudo handle of this process is always valid.
        let _ = unsafe { TerminateProcess(GetCurrentProcess(), code as u32) };
    }
    #[cfg(unix)]
    {
        // SAFETY: `_exit` has no preconditions and does not return.
        #[allow(unsafe_code)]
        unsafe {
            libc::_exit(code)
        }
    }
    #[allow(unreachable_code)]
    {
        std::process::exit(code)
    }
}

/// Whether another copy of our Windows executable is currently running.
pub fn running_instances() -> Result<bool, CoreError> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::installer_helper::running_instances()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(false)
    }
}

/// Whether a process running exactly `target` (full path) is active in this login session.
pub fn running_instances_at(target: &std::path::Path) -> Result<bool, CoreError> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::installer_helper::running_instances_at(target)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = target;
        Ok(false)
    }
}

/// Politely asks other copies of our Windows executable to close and waits up to
/// `timeout`; returns `true` when none remain. Never touches other executables.
pub fn close_running_instances(timeout: std::time::Duration) -> Result<bool, CoreError> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::installer_helper::close_running_instances(timeout)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = timeout;
        Ok(true)
    }
}

/// Like [`close_running_instances`], but targets one explicit full executable path (used
/// by the installer before replacing or uninstalling that exact install).
pub fn close_running_instances_at(
    target: &std::path::Path,
    timeout: std::time::Duration,
) -> Result<bool, CoreError> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::installer_helper::close_running_instances_at(target, timeout)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (target, timeout);
        Ok(true)
    }
}

/// A native window handle, opaque to everything but the platform backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeWindow {
    /// An X11 window id (Linux; unused by the current backends but kept for parity with
    /// the front ends that have one).
    X11(u32),
    /// A `HWND` (Windows).
    Win32(isize),
    /// An `NSWindow` pointer (macOS; unused by the current Dock-menu backend).
    MacOs(usize),
}

impl Default for OsLayerConfig {
    fn default() -> Self {
        Self {
            tray_icon_style: 0,
            dark_theme: false,
            notify_on_song_change: false,
            start_on_boot: false,
            enhanced_media: true,
            progress_in_taskbar: false,
            shortcuts: ShortcutTable::default(),
            icons_dir: None,
            executable: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("vyro")),
            window: None,
        }
    }
}

impl OsLayerConfig {
    /// The tray icon this configuration selects.
    pub fn tray_icon(&self) -> tray::TrayIcon {
        tray::TrayIcon::for_platform(Platform::current(), self.tray_icon_style, self.dark_theme)
    }

    /// Where the tray icon file is read from.
    pub fn tray_icon_path(&self) -> PathBuf {
        self.icons_dir.clone().unwrap_or_else(default_icons_dir).join(self.tray_icon().file_name())
    }

    /// Where the taskbar button icons are read from (§21).
    pub fn controls_icon_dir(&self) -> PathBuf {
        self.icons_dir.clone().unwrap_or_else(default_icons_dir).join("controls")
    }
}

/// The icons directory the original used, per platform (§20).
fn default_icons_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        PathBuf::from("icons")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("assets/icons")
    }
}

/// Something the app has to act on after [`OsLayer::pump`].
///
/// These are *requests to the front end*, not state changes: the front end decides
/// whether a click hides a window, whether the player is ready, and so on. Nothing here
/// calls the player directly.
#[derive(Debug, Clone, PartialEq)]
pub enum OsRequest {
    /// The tray icon was clicked: show and focus the main window (§20).
    TrayIconClicked,
    /// A desktop notification was clicked: bring the main window forward.
    NotificationClicked,
    /// A tray menu entry was chosen.
    TrayAction(tray::TrayAction),
    /// A media key, OS media control or macOS remote command was pressed.
    Media(MediaControl),
    /// A global shortcut fired.
    Shortcut(ShortcutAction),
    /// A `ytmd://` link to hand to the player as [`ytm_core::Command::Navigate`].
    DeepLink(deeplink::DeepLink),
    /// A `ytmd://` link the parser rejected (hostile or mistyped input).
    DeepLinkRejected(deeplink::DeepLinkError),
    /// Another launch was forwarded by the single-instance channel (§4.5). The front
    /// end should raise its window, then act on any requests that follow it.
    SecondInstance(Launch),
    /// The OS switched between light and dark: re-set the tray icon (§20, F321).
    ThemeChanged {
        /// Whether the OS is now in dark mode.
        dark: bool,
    },
    /// Windows is asking whether the app is ready to end the session (WM_QUERYENDSESSION).
    ///
    /// The front end should flush state, settings and the logger quickly, then allow the
    /// shutdown to proceed without blocking the hook; it must not stop the player or quit
    /// yet because Windows may still cancel the shutdown.
    SessionEnding,
    /// Windows confirmed that the session is ending (WM_ENDSESSION with wParam TRUE).
    ///
    /// The front end should flush quickly, force-terminate the player host immediately
    /// without waiting for a graceful backend shutdown, and exit promptly.
    SessionEnd,
    /// Windows cancelled a queried session end (WM_ENDSESSION with wParam FALSE).
    ///
    /// The front end should clear its terminating state and continue normally.
    SessionEndingCancelled,
    /// The installer helper asked this copy to close cleanly so files can be replaced.
    ///
    /// Unlike a window close, this must bypass close-to-tray and the player-visible close
    /// path; the app saves state and exits through its normal quit path.
    InstallerQuit,
    /// The machine is about to suspend (WM_POWERBROADCAST / PBT_APMSUSPEND).
    ///
    /// The front end should flush state and settings quickly, but must not quit or show a
    /// dialog.
    SystemSuspend,
    /// The machine resumed from sleep (WM_POWERBROADCAST resume event).
    ///
    /// The front end should reset the player host's heartbeat/connection state; a stale
    /// connection after sleep is not a crash.
    SystemResume,
}

/// Callback invoked when a backend queues an [`OsRequest`].
pub type WakeHook = Arc<dyn Fn() + Send + Sync + 'static>;

/// A shared, cloneable queue of [`OsRequest`]s.
///
/// The platform backends hold one; [`OsLayer::pump`] drains it. Locking is
/// `parking_lot`-free on purpose: a poisoned lock is recovered rather than panicking, so
/// a panicking backend cannot take the front end down with it.
#[derive(Default)]
pub struct RequestQueue {
    queue: Mutex<VecDeque<OsRequest>>,
    wake: Mutex<Option<WakeHook>>,
}

impl std::fmt::Debug for RequestQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestQueue")
            .field("pending", &self.queue.lock().map(|q| q.len()).unwrap_or(0))
            .field("has_wake_hook", &self.wake.lock().map(|w| w.is_some()).unwrap_or(false))
            .finish()
    }
}

impl RequestQueue {
    /// Installs the hook called after every pushed request.
    ///
    /// The front end uses this to wake its event loop instead of polling
    /// [`OsLayer::pump`]; the hook must be cheap and non-blocking.
    pub fn set_wake_hook(&self, wake: WakeHook) {
        *self.wake.lock().unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }

    /// Whether a request to quit is waiting.
    pub fn quit_queued(&self) -> bool {
        self.lock().iter().any(|request| {
            matches!(
                request,
                OsRequest::InstallerQuit | OsRequest::TrayAction(tray::TrayAction::Quit)
            )
        })
    }

    /// Queues a request as if a backend had produced it. Useful for tests and for a
    /// front end that wants to route an OS event through the same channel.
    pub fn push(&self, request: OsRequest) {
        self.lock().push_back(request);
        let wake = self.wake.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<OsRequest>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drains everything queued. Never blocks.
    pub fn drain(&self) -> Vec<OsRequest> {
        self.lock().drain(..).collect()
    }

    /// Whether anything is queued.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// The handle the platform backends use to report a request.
///
/// A front end can build one with [`RequestSink::default`] and pass it to the standalone
/// pieces ([`ShortcutManager`], [`SingleInstance`], [`NotificationService`]) when it does
/// not want a whole [`OsLayer`]; [`OsLayer::pump`] drains the same queue.
pub type RequestSink = Arc<RequestQueue>;

/// The platform integration layer.
///
/// One handle owns the tray, media controls, shortcut registrations, notification pump,
/// autostart item and single-instance listener. [`OsLayer::pump`] is the only function
/// the front end has to call regularly.
///
/// Constructing it touches nothing outside the process: no tray is created, no shortcut
/// is registered, no file is written. [`Integration::enable`] does that, and reports
/// honestly what it could not do.
///
/// # Example
///
/// ```
/// use ytm_core::Integration;
/// use ytm_os::{OsLayer, OsLayerConfig};
///
/// let layer = OsLayer::new(OsLayerConfig::default());
/// let _ = layer.enable();
/// for request in layer.pump() {
///     println!("{request:?}");
/// }
/// ```
#[derive(Debug)]
pub struct OsLayer {
    config: Mutex<OsLayerConfig>,
    requests: RequestSink,
    enabled: AtomicBool,
    notifications: NotificationService,
    shortcuts: ShortcutManager,
    single_instance: Arc<SingleInstance>,
    owns_instance: bool,
    player_state: Mutex<ytm_core::PlayerState>,
}

/// Whether the platform media service can be installed with the current window handle.
///
/// Windows SMTC is bound to a top-level window; before the first UI frame supplies it,
/// media install is deferred rather than failing the whole OS layer (which would also
/// remove the tray and global shortcuts).
fn media_window_ready(config: &OsLayerConfig) -> bool {
    #[cfg(target_os = "windows")]
    {
        config.window.is_some()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = config;
        true
    }
}

impl OsLayer {
    /// Creates a disabled OS layer.
    pub fn new(config: OsLayerConfig) -> Self {
        Self::new_with_parts(config, None, None)
    }

    /// Creates a disabled OS layer with a shared request queue and/or an already
    /// claimed [`SingleInstance`].
    ///
    /// The app claims its single-instance lock before the window exists and passes
    /// that same instance (and request sink) here, so [`OsLayer::enable`] reuses it
    /// instead of competing for the socket. An injected instance is not released by
    /// the OS layer; its owner releases it at shutdown.
    pub fn new_with_parts(
        config: OsLayerConfig,
        request_sink: Option<RequestSink>,
        single_instance: Option<Arc<SingleInstance>>,
    ) -> Self {
        let (single_instance, owns_instance) = match single_instance {
            Some(instance) => (instance, false),
            None => (Arc::new(SingleInstance::new()), true),
        };
        Self {
            notifications: NotificationService::new(),
            shortcuts: ShortcutManager::new(),
            single_instance,
            owns_instance,
            player_state: Mutex::new(ytm_core::PlayerState::default()),
            config: Mutex::new(config),
            requests: request_sink.unwrap_or_default(),
            enabled: AtomicBool::new(false),
        }
    }

    /// Takes the tray icon away at once, for quitting. [`Integration::disable`]
    /// releases everything else.
    pub fn remove_tray(&self) {
        let _ = tray::uninstall();
    }

    /// The shared request sink used by the OS backends.
    pub fn request_sink(&self) -> RequestSink {
        Arc::clone(&self.requests)
    }

    /// Installs a wake hook on the request queue (replaces front-end polling).
    pub fn set_wake_hook(&self, wake: impl Fn() + Send + Sync + 'static) {
        self.requests.set_wake_hook(Arc::new(wake));
    }

    fn release_instance_if_owned(&self) {
        if self.owns_instance {
            self.single_instance.release();
        }
    }

    /// The current configuration.
    pub fn config(&self) -> OsLayerConfig {
        self.config.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn sink(&self) -> &RequestSink {
        &self.requests
    }

    /// Applies new settings and re-reconciles what depends on them.
    ///
    /// Idempotent and cheap: unchanged services are not touched. Both the tray icon and
    /// the shortcuts are only re-registered when the value that selects them actually
    /// changed — the original called `globalShortcut.unregisterAll()` on every config
    /// change, which dropped and re-grabbed every key (§22).
    pub fn apply_config(&self, config: OsLayerConfig) -> Result<(), CoreError> {
        let (previous, enabled) = {
            let mut guard = self.config.lock().unwrap_or_else(PoisonError::into_inner);
            (std::mem::replace(&mut *guard, config.clone()), self.is_enabled())
        };
        if previous.tray_icon() != config.tray_icon() {
            tray::select_icon(&config.tray_icon_path())?;
        }
        if previous.shortcuts != config.shortcuts {
            self.shortcuts.reconcile(&config.shortcuts, self.sink())?;
        }
        if enabled && previous.start_on_boot != config.start_on_boot {
            Autostart::new().set_enabled(config.start_on_boot, &config.executable)?;
        }
        #[cfg(target_os = "windows")]
        if let Some(window) = config.window {
            // Install the window subclasses on the UI thread before the services worker
            // enables the layer. The taskbar subclass waits for TaskbarButtonCreated;
            // the session hook only queues requests and is harmless before enable.
            let _ = crate::windows_impl::taskbar::attach_window(Some(window));
            let _ = crate::windows_impl::session::install(window, self.sink());
        }
        if enabled && config.enhanced_media && media_window_ready(&config) {
            // Idempotent per backend (install returns Ok if already present); also retries
            // media installation once the window handle arrives after the OS layer started.
            media::install(&self.media_snapshot(), config.window, self.sink())?;
        } else if enabled && !config.enhanced_media && previous.enhanced_media {
            media::uninstall()?;
        }
        self.notifications.set_enabled(config.notify_on_song_change);
        #[cfg(target_os = "windows")]
        if enabled && config.window.is_none() {
            crate::windows_impl::session::uninstall();
        }
        if enabled && media_window_ready(&config) {
            self.reconcile_taskbar()?;
        }
        Ok(())
    }

    /// Subclasses the main window. Must run on the thread that owns the window;
    /// it makes no shell call, so it never waits.
    pub fn attach_window(&self, window: NativeWindow) {
        #[cfg(target_os = "windows")]
        {
            let _ = crate::windows_impl::taskbar::attach_window(Some(window));
            let _ = crate::windows_impl::session::install(window, self.sink());
        }
        #[cfg(not(target_os = "windows"))]
        let _ = window;
    }

    /// Records the OS colour scheme and, when it flipped, re-sets the tray icon.
    ///
    /// The front end calls this from its own theme notification; the Linux and Windows
    /// backends also call it when they observe a change themselves.
    pub fn set_dark_theme(&self, dark: bool) -> Result<(), CoreError> {
        let icon_path = {
            let mut guard = self.config.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.dark_theme == dark {
                return Ok(());
            }
            guard.dark_theme = dark;
            guard.tray_icon_path()
        };
        if self.is_enabled() {
            tray::select_icon(&icon_path)?;
        }
        self.requests.push(OsRequest::ThemeChanged { dark });
        Ok(())
    }

    /// Pushes a new player state into every OS-visible surface.
    ///
    /// One MPRIS/SMTC/Now Playing update when anything changed (§19), the taskbar
    /// progress and buttons (§21), and the song-change notification (§18).
    pub fn update_player_state(&self, state: &ytm_core::PlayerState) -> Result<(), CoreError> {
        {
            let mut guard = self.player_state.lock().unwrap_or_else(PoisonError::into_inner);
            if *guard == *state {
                return Ok(());
            }
            *guard = state.clone();
        }
        #[cfg(target_os = "windows")]
        crate::windows_impl::ensure_com();
        self.reconcile_media()?;
        self.notifications.player_state_changed(state, self.sink());
        if self.is_enabled() {
            self.reconcile_taskbar()?;
        }
        Ok(())
    }

    /// The player state last pushed in.
    pub fn player_state(&self) -> ytm_core::PlayerState {
        self.player_state.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Handles a `ytmd://` URL from any source (argv, macOS `open-url`, second launch).
    ///
    /// Returns the request it queued, so a caller can react without pumping. A rejected
    /// link is *not* an error: hostile input is expected on a protocol handler and is
    /// reported as [`OsRequest::DeepLinkRejected`] so it can be logged.
    pub fn handle_deep_link(&self, url: &str) -> OsRequest {
        self.handle_open_url(url)
    }

    /// Handles a URL from an OS `open-url` event (macOS AppleEvent; F022).
    ///
    /// macOS's AppleEvent handler and the argv/second-instance paths all funnel through
    /// [`open_url::request_for_open_url`], so the same validation applies everywhere.
    pub fn handle_open_url(&self, url: &str) -> OsRequest {
        let request = open_url::request_for_open_url(url);
        self.requests.push(request.clone());
        request
    }

    /// Handles a command line: the last `ytmd://` argument wins.
    ///
    /// The original took the last argv element "whatever it is" (§4.5); requiring the
    /// scheme keeps a stray argument from being treated as a navigation target.
    pub fn handle_command_line<I, S>(&self, args: I) -> Option<OsRequest>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let url = args
            .into_iter()
            .map(|arg| arg.as_ref().to_owned())
            .collect::<Vec<_>>()
            .into_iter()
            .rfind(|arg| arg.starts_with("ytmd://"))?;
        Some(self.handle_deep_link(&url))
    }

    /// Drains the request queue. Never blocks; call it from the front end's own loop.
    pub fn pump(&self) -> Vec<OsRequest> {
        self.requests.drain()
    }

    /// Whether anything is waiting.
    pub fn has_pending(&self) -> bool {
        !self.requests.is_empty()
    }

    /// The tray context menu as data, in the spec's order.
    pub fn tray_menu(&self) -> Vec<tray::TrayMenuItem> {
        tray::context_menu()
    }

    /// The Windows taskbar thumbnail buttons for the current state (§21).
    pub fn taskbar_buttons(&self) -> Vec<taskbar::ThumbarButton> {
        taskbar::buttons(&self.player_state(), &self.config().controls_icon_dir())
    }

    /// The Windows taskbar progress bar for the current state (§21).
    pub fn taskbar_progress(&self) -> taskbar::TaskbarProgress {
        taskbar::progress(&self.player_state(), self.config().progress_in_taskbar)
    }

    /// Tells the OS layer the main window became visible again (spec §4.1 thumbar quirk).
    ///
    /// On Windows the thumbnail buttons are re-applied here because a call made before the
    /// window was shown can fail (the original Electron bug #1850 workaround); elsewhere
    /// this is a no-op.
    pub fn notify_window_shown(&self) -> Result<(), CoreError> {
        if !self.is_enabled() {
            return Ok(());
        }
        let config = self.config();
        taskbar::notify_window_shown(&config)
    }

    /// The metadata the OS media service would be showing right now.
    pub fn media_snapshot(&self) -> MediaSnapshot {
        MediaSnapshot::from_player_state(&self.player_state())
    }

    /// Registers a synchronous, bounded session-save callback for Windows shutdown/logoff.
    ///
    /// The callback runs from `WM_ENDSESSION` with a strict time budget so persisted state,
    /// settings and logs are saved even if the queued `OsRequest` is never pumped before the
    /// process is terminated.
    pub fn set_session_save_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        #[cfg(target_os = "windows")]
        {
            crate::windows_impl::session::set_save_hook(std::sync::Arc::new(hook));
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = hook;
        }
    }

    /// Why desktop notifications cannot be shown on this installation, if any.
    ///
    /// Used by Settings to explain a portable Windows copy without the Start-menu
    /// shortcut carrying the application identity.
    pub fn notification_unavailable_reason(&self) -> Option<String> {
        self.notifications.unavailable_reason()
    }

    /// Re-probes whether desktop notifications are available (for example after the
    /// portable Start-menu shortcut was created or removed while running).
    pub fn refresh_notification_availability(&self) {
        self.notifications.refresh_unavailable_reason();
    }

    /// The shortcut registrations that failed, and why (§22, F328).
    pub fn shortcut_failures(&self) -> Vec<ShortcutFailure> {
        self.shortcuts.failure_snapshot()
    }

    /// What this platform/session can do with global shortcuts, and why not (§22, D-019).
    pub fn shortcut_backend(&self) -> shortcuts::ShortcutBackend {
        self.shortcuts.backend_note()
    }

    fn reconcile_media(&self) -> Result<(), CoreError> {
        if !self.is_enabled() || !self.config().enhanced_media {
            return Ok(());
        }
        media::update(&self.media_snapshot())
    }

    fn reconcile_taskbar(&self) -> Result<(), CoreError> {
        if !self.is_enabled() {
            return Ok(());
        }
        let config = self.config();
        if !media_window_ready(&config) {
            return Ok(());
        }
        taskbar::update(&self.player_state(), &config, self.sink())
    }
}

impl Integration for OsLayer {
    fn name(&self) -> &'static str {
        "os-layer"
    }

    fn display_name(&self) -> &'static str {
        "Desktop Integration"
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn enable(&self) -> Result<(), CoreError> {
        if self.is_enabled() {
            return Ok(());
        }
        let config = self.config();

        // The taskbar click subclass reports through the same request sink as the other
        // backends; Windows' taskbar install is per-window and does not take a sink.
        #[cfg(target_os = "windows")]
        crate::windows_impl::taskbar::set_sink(self.sink());

        // The single-instance listener comes first so a second launch cannot slip
        // through while the tray is being created; each later step undoes itself if a
        // previous one failed.
        self.single_instance.claim(self.sink())?;
        #[cfg(target_os = "windows")]
        if let Some(window) = config.window {
            let _ = crate::windows_impl::taskbar::attach_window(Some(window));
        }
        if let Err(error) = Autostart::new().set_enabled(config.start_on_boot, &config.executable) {
            self.release_instance_if_owned();
            return Err(error);
        }
        if let Err(error) = tray::install(&config.tray_icon_path(), self.sink()) {
            self.release_instance_if_owned();
            return Err(error);
        }
        #[cfg(target_os = "macos")]
        if let Err(error) = macos::menu::install() {
            let _ = tray::uninstall();
            self.single_instance.release();
            return Err(error);
        }
        #[cfg(target_os = "macos")]
        if let Err(error) = macos::open_url::install(self.sink()) {
            macos::menu::uninstall();
            let _ = tray::uninstall();
            self.single_instance.release();
            return Err(error);
        }
        // macOS has no taskbar; the Dock menu is where the same actions live (§21).
        #[cfg(target_os = "macos")]
        if let Err(error) = macos::dock::install(self.sink()) {
            macos::open_url::uninstall();
            macos::menu::uninstall();
            let _ = tray::uninstall();
            self.release_instance_if_owned();
            return Err(error);
        }
        if let Err(error) = self.shortcuts.reconcile(&config.shortcuts, self.sink()) {
            let _ = tray::uninstall();
            self.release_instance_if_owned();
            return Err(error);
        }
        if config.enhanced_media
            && media_window_ready(&config)
            && let Err(error) = media::install(&self.media_snapshot(), config.window, self.sink())
        {
            let _ = self.shortcuts.uninstall();
            let _ = tray::uninstall();
            self.release_instance_if_owned();
            return Err(error);
        }
        if let Err(error) = self.notifications.install(self.sink()) {
            let _ = media::uninstall();
            let _ = self.shortcuts.uninstall();
            let _ = tray::uninstall();
            self.release_instance_if_owned();
            return Err(error);
        }
        self.notifications.set_enabled(config.notify_on_song_change);
        self.enabled.store(true, Ordering::Release);
        #[cfg(target_os = "windows")]
        if let Some(window) = config.window
            && let Err(error) = crate::windows_impl::session::install(window, self.sink())
        {
            // The session hook is best-effort: a window that is missing or not ready yet
            // must not fail the whole OS layer. `apply_config` retries once the handle
            // arrives.
            let _ = error;
        }
        if let Err(error) = self.reconcile_taskbar() {
            self.disable()?;
            return Err(error);
        }
        Ok(())
    }

    fn disable(&self) -> Result<(), CoreError> {
        if !self.is_enabled() {
            return Ok(());
        }
        self.enabled.store(false, Ordering::Release);
        #[cfg(target_os = "windows")]
        crate::windows_impl::session::uninstall();
        let mut first_error = None;
        #[cfg(target_os = "macos")]
        {
            macos::open_url::uninstall();
            macos::menu::uninstall();
            macos::dock::uninstall();
        }
        for result in [
            media::uninstall(),
            tray::uninstall(),
            self.shortcuts.uninstall(),
            taskbar::uninstall(),
        ] {
            if let Err(error) = result
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        self.notifications.set_enabled(false);
        self.release_instance_if_owned();
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer() -> OsLayer {
        OsLayer::new(OsLayerConfig::default())
    }

    #[test]
    fn lifecycle_is_idempotent_and_reports_unavailable() {
        let layer = layer();
        let integration: &dyn Integration = &layer;
        assert_eq!(integration.name(), "os-layer");
        assert_eq!(integration.display_name(), "Desktop Integration");
        assert!(!layer.has_pending());
        assert!(layer.pump().is_empty());
        integration.disable().unwrap();
        assert!(!integration.is_enabled());
    }

    #[test]
    fn platform_capabilities_match_the_original() {
        assert!(Platform::Windows.has_taskbar_controls());
        assert!(!Platform::Linux.has_taskbar_controls());
        assert!(Platform::Windows.supports_auto_update());
        assert!(!Platform::MacOs.supports_auto_update());
        assert!(Platform::Windows.supports_enhanced_media());
        assert!(Platform::Linux.supports_enhanced_media());
        assert!(!Platform::MacOs.supports_enhanced_media());
        assert!(Platform::MacOs.has_app_menu());
        assert!(!Platform::Linux.has_app_menu());
        assert!(!Platform::MacOs.shows_hide_to_tray());
        assert!(Platform::Windows.shows_hide_to_tray());
        assert!(Platform::Linux.has_global_shortcuts());
    }

    #[test]
    fn current_platform_is_detected() {
        let platform = Platform::current();
        assert!(matches!(
            platform,
            Platform::Windows | Platform::MacOs | Platform::Linux | Platform::Other
        ));
    }

    #[test]
    fn session_detection_prefers_the_declared_type() {
        assert_eq!(SessionKind::from_vars(Some("x11"), None, None), SessionKind::X11);
        assert_eq!(SessionKind::from_vars(Some("wayland"), Some(":0"), None), SessionKind::Wayland);
        assert_eq!(SessionKind::from_vars(Some("X11"), None, None), SessionKind::X11);
        assert_eq!(SessionKind::from_vars(Some("tty"), None, None), SessionKind::Unknown);
        assert_eq!(SessionKind::from_vars(Some(""), Some("wayland-0"), None), SessionKind::Wayland);
        assert_eq!(SessionKind::from_vars(None, None, Some(":0")), SessionKind::X11);
        assert_eq!(SessionKind::from_vars(None, None, None), SessionKind::Unknown);
        assert!(SessionKind::X11.can_grab_globally());
        assert!(!SessionKind::Wayland.can_grab_globally());
        assert!(!SessionKind::Unknown.can_grab_globally());
    }

    #[test]
    fn deep_links_are_queued_and_drain_once() {
        let layer = layer();
        let request = layer.handle_deep_link("ytmd://play/abc/PL1");
        assert!(matches!(request, OsRequest::DeepLink(_)));
        assert!(layer.has_pending());
        assert_eq!(layer.pump(), vec![request]);
        assert!(!layer.has_pending());
    }

    #[test]
    fn hostile_deep_links_are_reported_not_panicked_on() {
        let layer = layer();
        let hostile = [
            "",
            "ytmd://",
            "ytmd://play/",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ytmd://play",
            "ytmd://play/",
            "ytmd://play/%00",
            "https://evil.test/ytmd://play/x",
            "ytmd://../play/x",
            "ytmd://play/..",
        ];
        for url in hostile {
            match layer.handle_deep_link(url) {
                OsRequest::DeepLinkRejected(_) => {}
                other => panic!("{url} should be rejected, got {other:?}"),
            }
        }
        assert_eq!(layer.pump().len(), hostile.len());
    }

    #[test]
    fn command_line_takes_the_last_deep_link_argument() {
        let layer = layer();
        let request = layer.handle_command_line(["vyro", "--flag", "ytmd://play/abc", "/tmp/x"]);
        assert!(matches!(request, Some(OsRequest::DeepLink(_))));
        assert!(layer.handle_command_line(["--no-op"]).is_none());
        assert_eq!(layer.pump().len(), 1);
    }

    #[test]
    fn config_changes_are_idempotent_before_enable() {
        let layer = layer();
        let config = OsLayerConfig {
            tray_icon_style: 1,
            dark_theme: true,
            progress_in_taskbar: true,
            ..OsLayerConfig::default()
        };
        layer.apply_config(config.clone()).unwrap();
        layer.apply_config(config.clone()).unwrap();
        assert_eq!(layer.config(), config);
    }

    #[test]
    fn tray_icon_path_follows_the_style() {
        let config = OsLayerConfig {
            tray_icon_style: 1,
            icons_dir: Some(PathBuf::from("/icons")),
            ..OsLayerConfig::default()
        };
        let path = config.tray_icon_path();
        assert_eq!(path.parent(), Some(std::path::Path::new("/icons")));
        assert_eq!(config.controls_icon_dir(), PathBuf::from("/icons/controls"));
        assert!(path.file_name().is_some());
    }

    #[test]
    fn theme_flip_is_queued_once() {
        let layer = OsLayer::new(OsLayerConfig { dark_theme: false, ..OsLayerConfig::default() });
        layer.set_dark_theme(true).unwrap();
        layer.set_dark_theme(true).unwrap();
        assert_eq!(layer.pump(), vec![OsRequest::ThemeChanged { dark: true }]);
    }

    #[test]
    fn request_sink_wake_hook_runs_when_a_request_is_queued() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sink = RequestSink::default();
        let wakes = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&wakes);
        sink.set_wake_hook(std::sync::Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        sink.push(OsRequest::ThemeChanged { dark: true });
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(sink.drain().len(), 1);
    }

    #[test]
    fn player_state_updates_only_reconcile_when_it_changed() {
        let layer = layer();
        let state = ytm_core::PlayerState::default();
        layer.update_player_state(&state).unwrap();
        layer.update_player_state(&state).unwrap();
        assert_eq!(layer.player_state(), state);
        assert!(layer.pump().is_empty());
    }

    #[test]
    fn f007_f022_f390_menus_and_open_url_have_linux_visible_models() {
        let menus = app_menu::model();
        assert_eq!(menus[0].title, app_menu::APP_MENU_LABEL);
        assert_eq!(menus[1].title, app_menu::EDIT_MENU_LABEL);
        assert!(menus[1].items.iter().any(|item| matches!(
            item,
            app_menu::AppMenuItem::Action(entry) if entry.action == "paste:" && entry.key_equivalent == "v"
        )));

        let layer = layer();
        let request = layer.handle_open_url("ytmd://play/abc");
        assert!(matches!(request, OsRequest::DeepLink(_)));
        assert!(matches!(
            layer.handle_open_url("file:///etc/passwd"),
            OsRequest::DeepLinkRejected(_)
        ));
        assert_eq!(layer.pump().len(), 2);
    }

    #[test]
    fn windows_handles_are_recognised_and_window_show_is_safe_off_windows() {
        assert_eq!(NativeWindow::Win32(0x1234).win32_hwnd(), Some(0x1234));
        assert_eq!(NativeWindow::X11(7).win32_hwnd(), None);
        assert_eq!(NativeWindow::MacOs(9).win32_hwnd(), None);

        let layer = OsLayer::new(OsLayerConfig {
            window: Some(NativeWindow::Win32(0x1234)),
            ..OsLayerConfig::default()
        });
        assert_eq!(layer.config().window.and_then(NativeWindow::win32_hwnd), Some(0x1234));
        // Disabled layer: notify_window_shown is a harmless no-op on every platform.
        layer.notify_window_shown().unwrap();
    }

    #[test]
    fn session_and_power_requests_survive_the_sink_in_order() {
        let layer = layer();
        let sink = layer.request_sink();
        let requests = [
            OsRequest::SessionEnding,
            OsRequest::SessionEndingCancelled,
            OsRequest::SessionEnd,
            OsRequest::SystemSuspend,
            OsRequest::SystemResume,
        ];
        for request in &requests {
            sink.push(request.clone());
        }
        assert_eq!(layer.pump(), requests.to_vec());
        assert!(!layer.has_pending());
    }

    #[test]
    fn f067_apply_config_reconciles_the_notification_setting() {
        let layer = layer();
        assert!(!layer.notifications.is_enabled());
        layer
            .apply_config(OsLayerConfig { notify_on_song_change: true, ..OsLayerConfig::default() })
            .unwrap();
        assert!(layer.notifications.is_enabled());
        layer
            .apply_config(OsLayerConfig {
                notify_on_song_change: false,
                ..OsLayerConfig::default()
            })
            .unwrap();
        assert!(!layer.notifications.is_enabled());
    }
}

/// Whether Windows High Contrast is enabled.
///
/// Set `YTM_UI_HIGH_CONTRAST=1` (or `0`) to force the result for tests; otherwise on
/// Windows this reads `SPI_GETHIGHCONTRAST` (`HCF_HIGHCONTRASTON`). Other platforms
/// return `false` today. Used by the UI theme to raise text, border and focus contrast.
pub fn prefers_high_contrast() -> bool {
    if let Some(value) = std::env::var_os("YTM_UI_HIGH_CONTRAST") {
        return parse_high_contrast_override(value.to_str());
    }
    system_high_contrast_enabled()
}

fn parse_high_contrast_override(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "TRUE" | "yes" | "on" | "ON"))
}

#[cfg(target_os = "windows")]
fn system_high_contrast_enabled() -> bool {
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut info =
        HIGHCONTRASTW { cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some(&mut info as *mut HIGHCONTRASTW as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && (info.dwFlags.0 & HCF_HIGHCONTRASTON.0) != 0
}

#[cfg(not(target_os = "windows"))]
fn system_high_contrast_enabled() -> bool {
    false
}

/// Whether the user's interface language is Japanese. Used to choose which
/// East Asian font draws kanji that Japanese and Chinese share.
pub fn system_language_is_japanese() -> bool {
    system_language_japanese()
}

#[cfg(target_os = "windows")]
fn system_language_japanese() -> bool {
    use windows::Win32::Globalization::GetUserDefaultUILanguage;
    // SAFETY: GetUserDefaultUILanguage takes no arguments and only returns a value.
    let language = unsafe { GetUserDefaultUILanguage() };
    // The low ten bits are the primary language; 0x11 is LANG_JAPANESE.
    language & 0x3ff == 0x11
}

#[cfg(not(target_os = "windows"))]
fn system_language_japanese() -> bool {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()));
    locale.is_some_and(|value| value.starts_with("ja"))
}

/// Whether the OS asks applications to reduce motion/animation.
///
/// Set `YTM_UI_REDUCED_MOTION=1` (or `0`) to force the result; otherwise on
/// Windows this reads `SPI_GETCLIENTAREAANIMATION` ("Show animations in
/// Windows", Accessibility → Visual effects). Other platforms return `false`
/// today. Used by the miniplayer marquee so it does not animate when reduced
/// motion is requested.
pub fn prefers_reduced_motion() -> bool {
    if let Some(value) = std::env::var_os("YTM_UI_REDUCED_MOTION") {
        return parse_reduced_motion_override(value.to_str());
    }
    system_animations_disabled()
}

fn parse_reduced_motion_override(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "TRUE" | "yes" | "on" | "ON"))
}

#[cfg(target_os = "windows")]
fn system_animations_disabled() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut enabled: i32 = 1;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut enabled as *mut i32 as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && enabled == 0
}

#[cfg(not(target_os = "windows"))]
fn system_animations_disabled() -> bool {
    false
}

#[cfg(test)]
mod reduced_motion_tests {
    use super::{parse_high_contrast_override, parse_reduced_motion_override};

    #[test]
    fn high_contrast_override_values_are_recognised() {
        for on in ["1", "true", "TRUE", "yes", "on", "ON"] {
            assert!(parse_high_contrast_override(Some(on)), "{on}");
        }
        for off in ["", "0", "false", "no", "off", "random"] {
            assert!(!parse_high_contrast_override(Some(off)), "{off}");
        }
        assert!(!parse_high_contrast_override(None));
    }

    #[test]
    fn reduced_motion_override_values_are_recognised() {
        for on in ["1", "true", "TRUE", "yes", "on", "on"] {
            assert!(parse_reduced_motion_override(Some(on)), "{on}");
        }
        for off in ["", "0", "false", "no", "off", "random"] {
            assert!(!parse_reduced_motion_override(Some(off)), "{off}");
        }
        assert!(!parse_reduced_motion_override(None));
    }
}

#[cfg(test)]
mod bounded_session_save_tests {
    use super::run_bounded_session_save;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn bounded_session_save_waits_for_a_fast_hook_and_returns_on_timeout() {
        let completed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&completed);
        let started = Instant::now();
        run_bounded_session_save(
            move || {
                std::thread::sleep(Duration::from_millis(5));
                flag.store(true, Ordering::SeqCst);
            },
            Duration::from_millis(150),
        );
        assert!(completed.load(Ordering::SeqCst), "a fast save completes within the budget");
        assert!(started.elapsed() < Duration::from_millis(150));

        let started = Instant::now();
        run_bounded_session_save(
            || std::thread::sleep(Duration::from_millis(250)),
            Duration::from_millis(20),
        );
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "a slow save must not block the window procedure past its budget"
        );
    }
}
