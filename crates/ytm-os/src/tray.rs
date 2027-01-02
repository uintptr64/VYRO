//! Tray icon selection and the tray context menu (spec §20).
//!
//! The menu labels are a user-visible contract: the menu shows the app name
//! (disabled), `Show/Hide Window`, `Play/Pause`, `Previous`, `Next`, `Quit`, with
//! separators in fixed places. The labels are pinned here and tested so a rewrite of the
//! platform backend cannot quietly rename them.
//!
//! The backend is deliberately not in this module. [`context_menu`] and [`TrayIcon`] are
//! data; the platform code that turns them into an `NSStatusItem`, a `Shell_NotifyIcon`
//! window or an `AppIndicator` lives in `crate::linux`, `crate::windows_impl` and
//! `crate::macos`, behind the `install`/`select_icon` functions here.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use ytm_core::CoreError;

use crate::RequestSink;

/// The icon file the tray should use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIcon {
    /// `tray.ico` (Windows).
    WindowsIco,
    /// `trayTemplate.png`, a macOS template image.
    MacTemplate,
    /// `vyro_white.png` (Linux, light icon for a dark panel).
    White,
    /// `vyro_black.png` (Linux, dark icon for a light panel).
    Black,
}

impl TrayIcon {
    /// File name inside the icons directory.
    pub const fn file_name(self) -> &'static str {
        match self {
            TrayIcon::WindowsIco => "tray.ico",
            TrayIcon::MacTemplate => "trayTemplate.png",
            TrayIcon::White => "vyro_white.png",
            TrayIcon::Black => "vyro_black.png",
        }
    }

    /// Picks the icon for a platform.
    ///
    /// `style` is `appearance.trayIconStyle` (0 auto, 1 white, 2 black) and is only
    /// consulted on Linux, exactly as in the original. `dark_theme` is the OS's current
    /// colour-scheme preference, used only in auto mode.
    pub const fn for_platform(platform: crate::Platform, style: u8, dark_theme: bool) -> Self {
        match platform {
            crate::Platform::Windows => TrayIcon::WindowsIco,
            crate::Platform::MacOs => TrayIcon::MacTemplate,
            _ => match style {
                1 => TrayIcon::White,
                2 => TrayIcon::Black,
                _ => {
                    if dark_theme {
                        TrayIcon::White
                    } else {
                        TrayIcon::Black
                    }
                }
            },
        }
    }
}

/// One entry of the tray context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayMenuItem {
    /// A disabled heading entry.
    Heading(&'static str),
    /// A clickable entry.
    Action {
        /// Visible label, verbatim from the original.
        label: &'static str,
        /// What the app should do.
        action: TrayAction,
    },
    /// A separator line.
    Separator,
}

/// What a tray menu entry does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// Show the main window, or hide it when it is already visible; closes the
    /// miniplayer first when one is open (§20, F324).
    ShowHideWindow,
    /// Send `playPause`.
    PlayPause,
    /// Send `previous`.
    Previous,
    /// Send `next`.
    Next,
    /// Quit the application.
    Quit,
}

impl TrayAction {
    /// The remote command this action sends, when it sends one.
    ///
    /// `ShowHideWindow` and `Quit` are handled by the front end, not the player.
    pub const fn command(self) -> Option<ytm_core::Command> {
        match self {
            TrayAction::PlayPause => Some(ytm_core::Command::PlayPause),
            TrayAction::Previous => Some(ytm_core::Command::Previous),
            TrayAction::Next => Some(ytm_core::Command::Next),
            TrayAction::ShowHideWindow | TrayAction::Quit => None,
        }
    }

    /// The action's label, as shown in the menu.
    pub const fn label(self) -> &'static str {
        match self {
            TrayAction::ShowHideWindow => "Show/Hide Window",
            TrayAction::PlayPause => "Play/Pause",
            TrayAction::Previous => "Previous",
            TrayAction::Next => "Next",
            TrayAction::Quit => "Quit",
        }
    }
}

/// The full tray menu, in the original's order.
///
/// Built fresh each time it is shown because the "Show/Hide Window" label does not
/// depend on state in the original (it is a single label for both directions).
pub fn context_menu() -> Vec<TrayMenuItem> {
    vec![
        TrayMenuItem::Heading("Vyro"),
        TrayMenuItem::Separator,
        TrayMenuItem::Action {
            label: TrayAction::ShowHideWindow.label(),
            action: TrayAction::ShowHideWindow,
        },
        TrayMenuItem::Action {
            label: TrayAction::PlayPause.label(),
            action: TrayAction::PlayPause,
        },
        TrayMenuItem::Action { label: TrayAction::Previous.label(), action: TrayAction::Previous },
        TrayMenuItem::Action { label: TrayAction::Next.label(), action: TrayAction::Next },
        TrayMenuItem::Separator,
        TrayMenuItem::Action { label: TrayAction::Quit.label(), action: TrayAction::Quit },
    ]
}

/// The tray tooltip.
pub const TOOLTIP: &str = "Vyro";

/// Whether a tray is currently installed, so `install`/`uninstall` stay idempotent.
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Creates the tray with `icon_path`.
///
/// Returns [`CoreError::Unavailable`] when the platform has no tray backend or the
/// session has no tray host (a headless or `ssh` session on Linux), and
/// [`CoreError::InvalidArgument`] when the icon file is missing — a tray with a blank
/// icon is worse than an honest error.
pub(crate) fn install(icon_path: &Path, sink: &RequestSink) -> Result<(), CoreError> {
    if crate::switches::get().no_tray {
        return Ok(());
    }
    if INSTALLED.load(Ordering::Acquire) {
        return select_icon(icon_path);
    }
    if !icon_path.is_file() {
        return Err(CoreError::InvalidArgument(format!(
            "tray icon not found: {}",
            icon_path.display()
        )));
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::tray::install(icon_path, sink)?;
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::tray::install(icon_path, sink)?;
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::tray::install(icon_path, sink)?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (icon_path, sink);
        return Err(CoreError::Unavailable("tray"));
    }
    INSTALLED.store(true, Ordering::Release);
    Ok(())
}

/// Re-reads the icon, e.g. after the OS theme changed (§20, F321).
pub(crate) fn select_icon(icon_path: &Path) -> Result<(), CoreError> {
    if !INSTALLED.load(Ordering::Acquire) {
        return Ok(());
    }
    if !icon_path.is_file() {
        return Err(CoreError::InvalidArgument(format!(
            "tray icon not found: {}",
            icon_path.display()
        )));
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::tray::select_icon(icon_path)?;
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::tray::select_icon(icon_path)?;
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::tray::select_icon(icon_path)?;
    }
    Ok(())
}

/// Removes the tray. Idempotent.
pub(crate) fn uninstall() -> Result<(), CoreError> {
    if !INSTALLED.swap(false, Ordering::AcqRel) {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::tray::uninstall();
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::tray::uninstall();
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::tray::uninstall();
    }
    Ok(())
}

/// Whether a tray is installed right now. Exposed for the platform tests.
pub fn is_installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Platform;

    #[test]
    fn menu_labels_and_order_are_pinned() {
        let labels: Vec<String> = context_menu()
            .iter()
            .map(|item| match item {
                TrayMenuItem::Heading(label) => format!("[{label}]"),
                TrayMenuItem::Action { label, .. } => (*label).to_string(),
                TrayMenuItem::Separator => "---".to_string(),
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "[Vyro]",
                "---",
                "Show/Hide Window",
                "Play/Pause",
                "Previous",
                "Next",
                "---",
                "Quit",
            ]
        );
        assert_eq!(TOOLTIP, "Vyro");
    }

    #[test]
    fn tray_actions_map_to_commands() {
        let commands: Vec<Option<ytm_core::Command>> = context_menu()
            .iter()
            .filter_map(|item| match item {
                TrayMenuItem::Action { action, .. } => Some(action.command()),
                _ => None,
            })
            .collect();
        assert_eq!(
            commands,
            vec![
                None,
                Some(ytm_core::Command::PlayPause),
                Some(ytm_core::Command::Previous),
                Some(ytm_core::Command::Next),
                None
            ]
        );
    }

    #[test]
    fn menu_labels_agree_with_the_actions_own_labels() {
        for item in context_menu() {
            if let TrayMenuItem::Action { label, action } = item {
                assert_eq!(label, action.label());
            }
        }
    }

    #[test]
    fn icon_files_and_platform_rules() {
        assert_eq!(TrayIcon::WindowsIco.file_name(), "tray.ico");
        assert_eq!(TrayIcon::MacTemplate.file_name(), "trayTemplate.png");
        assert_eq!(TrayIcon::White.file_name(), "vyro_white.png");
        assert_eq!(TrayIcon::Black.file_name(), "vyro_black.png");

        assert_eq!(TrayIcon::for_platform(Platform::Windows, 1, true), TrayIcon::WindowsIco);
        assert_eq!(TrayIcon::for_platform(Platform::MacOs, 2, false), TrayIcon::MacTemplate);
        // Linux honours the style setting, then the theme.
        assert_eq!(TrayIcon::for_platform(Platform::Linux, 1, false), TrayIcon::White);
        assert_eq!(TrayIcon::for_platform(Platform::Linux, 2, true), TrayIcon::Black);
        assert_eq!(TrayIcon::for_platform(Platform::Linux, 0, true), TrayIcon::White);
        assert_eq!(TrayIcon::for_platform(Platform::Linux, 0, false), TrayIcon::Black);
        // Out-of-range styles fall back to auto rather than panicking.
        assert_eq!(TrayIcon::for_platform(Platform::Linux, 9, true), TrayIcon::White);
        assert_eq!(TrayIcon::for_platform(Platform::Other, 2, true), TrayIcon::Black);
    }

    #[test]
    fn a_missing_icon_is_reported_not_ignored() {
        let dir = std::env::temp_dir().join(format!("ytm-tray-{}", std::process::id()));
        let missing = dir.join("nope.png");
        let error = install(&missing, &RequestSink::default()).unwrap_err();
        assert!(matches!(error, CoreError::InvalidArgument(_)), "{error:?}");
        assert!(!is_installed());
        assert!(uninstall().is_ok());
    }
}
