//! The Windows notification-area icon (spec §20, F320–F324).
//!
//! `Shell_NotifyIconW` on a message-only window, with the menu built by
//! [`crate::windows_impl::raw::build_menu`] from the same [`crate::tray::context_menu`] the
//! other platforms use. The icon is `tray.ico` (`TrayIcon::WindowsIco`), or the black
//! `tray-light.ico` on a light taskbar; the tooltip is
//! `Vyro`, and a left click becomes [`crate::OsRequest::TrayIconClicked`] — the
//! original's `mainWindow.showAndFocus()` (§20).

use std::path::Path;
use std::sync::Mutex;

use windows::Win32::UI::Shell::NOTIFYICONDATAW;
use windows::Win32::UI::WindowsAndMessaging::{WM_CONTEXTMENU, WM_LBUTTONUP, WM_RBUTTONUP};
use ytm_core::CoreError;

use crate::windows_impl::raw::{self, MessageWindow};
use crate::{OsRequest, RequestSink};

/// The running tray.
struct Tray {
    window: MessageWindow,
    icon: windows::Win32::UI::WindowsAndMessaging::HICON,
    icon_path: std::path::PathBuf,
}

// SAFETY: the HICON and the message window handle are process-wide resources only touched
// under the mutex; `MessageWindow` is already `Send`.
unsafe impl Send for Tray {}

/// `NIN_BALLOONUSERCLICK` (`WM_USER + 5`).
const NIN_BALLOONUSERCLICK: u32 = 0x405;

static TRAY: Mutex<Option<Tray>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Tray>> {
    TRAY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `NOTIFYICONDATAW` for the current icon.
fn icon_data(
    hwnd: windows::Win32::Foundation::HWND,
    icon: windows::Win32::UI::WindowsAndMessaging::HICON,
) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: raw::icon_flags(),
        uCallbackMessage: raw::TRAY_MESSAGE,
        hIcon: icon,
        ..Default::default()
    };
    raw::copy_tip(&mut data.szTip, crate::tray::TOOLTIP);
    data
}

/// Loads the icon that can be seen on the taskbar as it is now coloured.
fn load_themed(
    icon_path: &Path,
) -> Result<windows::Win32::UI::WindowsAndMessaging::HICON, CoreError> {
    let black = icon_path.with_file_name("tray-light.ico");
    let white = icon_path.file_name().is_some_and(|name| name == "tray.ico");
    if white && crate::taskbar_is_light() && black.is_file() {
        return raw::load_icon(&black);
    }
    raw::load_icon(icon_path)
}

/// Creates the icon.
pub(crate) fn install(icon_path: &Path, sink: &RequestSink) -> Result<(), CoreError> {
    if lock().is_some() {
        return Ok(());
    }
    let icon = load_themed(icon_path)?;
    let taskbar_created = raw::register_window_message("TaskbarCreated");
    let sink_for_window = sink.clone();
    let installer_quit = raw::installer_quit_message();
    let window = MessageWindow::open("VYRO tray", move |hwnd, message, _wparam, lparam| {
        if message == installer_quit && installer_quit != 0 {
            sink_for_window.push(OsRequest::InstallerQuit);
            return;
        }
        if message == windows::Win32::UI::WindowsAndMessaging::WM_SETTINGCHANGE {
            // The Windows theme may have changed: pick the icon again.
            let path = lock().as_ref().map(|tray| tray.icon_path.clone());
            if let Some(path) = path
                && let Err(error) = select_icon(&path)
            {
                ytm_log::warn!("could not update the tray icon: {error}");
            }
            return;
        }
        if message == taskbar_created {
            // Explorer restarted: the notification-area icon is gone until it is
            // added again. TaskbarCreated is sent to every top-level window.
            let guard = lock();
            if let Some(tray) = guard.as_ref() {
                let data = icon_data(tray.window.hwnd, tray.icon);
                let _ = raw::notify_icon(raw::shell::NIM_ADD, &data);
            }
            return;
        }
        if message != raw::TRAY_MESSAGE {
            return;
        }
        // NOTIFYICONDATA callbacks put the icon id in wParam and the mouse message
        // in the low word of lParam.
        match raw::lparam_low(lparam) {
            value if value == WM_LBUTTONUP || value == NIN_BALLOONUSERCLICK => {
                sink_for_window.push(OsRequest::TrayIconClicked);
            }
            value if value == WM_RBUTTONUP || value == WM_CONTEXTMENU => {
                // The menu is shown by the window thread, which owns the HWND the
                // `TrackPopupMenu` call needs; the action comes back as a request.
                let items = crate::tray::context_menu();
                if let Ok((menu, actions)) = raw::build_menu(&items) {
                    if let Some(action) = raw::track_menu(hwnd, menu, &actions) {
                        sink_for_window.push(OsRequest::TrayAction(action));
                    }
                    raw::destroy_menu(menu);
                }
            }
            _ => {}
        }
    })?;
    let data = icon_data(window.hwnd, icon);
    if !raw::notify_icon(raw::shell::NIM_ADD, &data) {
        window.close();
        raw::destroy_icon(icon);
        return Err(CoreError::Unavailable("the notification area (Shell_NotifyIcon failed)"));
    }
    let mut guard = lock();
    if guard.is_some() {
        drop(guard);
        let data = icon_data(window.hwnd, icon);
        let _ = raw::notify_icon(raw::shell::NIM_DELETE, &data);
        window.close();
        raw::destroy_icon(icon);
        return Ok(());
    }
    *guard = Some(Tray { window, icon, icon_path: icon_path.to_path_buf() });
    Ok(())
}

/// Re-reads the icon from the same path, e.g. after a theme change replaced the file.
///
/// The file is read before taking the tray mutex so a slow or unavailable icon file cannot
/// block tray callbacks or shutdown.
pub(crate) fn select_icon(icon_path: &Path) -> Result<(), CoreError> {
    let icon = load_themed(icon_path)?;
    let mut guard = lock();
    let Some(tray) = guard.as_mut() else {
        drop(guard);
        raw::destroy_icon(icon);
        return Ok(());
    };
    let data = icon_data(tray.window.hwnd, icon);
    if !raw::notify_icon(raw::shell::NIM_MODIFY, &data) {
        drop(guard);
        raw::destroy_icon(icon);
        return Err(CoreError::Backend("Shell_NotifyIcon(NIM_MODIFY) failed".into()));
    }
    let previous = std::mem::replace(&mut tray.icon, icon);
    raw::destroy_icon(previous);
    tray.icon_path = icon_path.to_path_buf();
    Ok(())
}

/// A notification from the tray icon; clicking it opens the window.
pub(crate) fn show_notification(title: &str, text: &str) {
    use windows::Win32::UI::Shell::{NIF_INFO, NIIF_RESPECT_QUIET_TIME, NIIF_USER};
    let guard = lock();
    let Some(tray) = guard.as_ref() else {
        return;
    };
    let mut data = icon_data(tray.window.hwnd, tray.icon);
    data.uFlags |= NIF_INFO;
    data.dwInfoFlags = NIIF_USER | NIIF_RESPECT_QUIET_TIME;
    raw::copy_tip(&mut data.szInfoTitle, title);
    raw::copy_tip(&mut data.szInfo, text);
    if !raw::notify_icon(raw::shell::NIM_MODIFY, &data) {
        ytm_log::warn!("could not show a notification");
    }
}

/// Removes the icon. Idempotent.
pub(crate) fn uninstall() {
    let tray = { lock().take() };
    if let Some(tray) = tray {
        let data = icon_data(tray.window.hwnd, tray.icon);
        let _ = raw::notify_icon(raw::shell::NIM_DELETE, &data);
        tray.window.close();
        raw::destroy_icon(tray.icon);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tray_message_is_above_wm_app_so_it_cannot_collide() {
        // WM_APP is 0x8000; the tray uses the next id.
        assert_eq!(raw::TRAY_MESSAGE, 0x8001);
    }

    #[test]
    fn a_missing_icon_file_is_a_clear_error() {
        let error =
            install(Path::new("C:\\definitely\\not\\here.ico"), &Default::default()).unwrap_err();
        assert!(matches!(error, CoreError::InvalidArgument(_)), "{error:?}");
    }
}
