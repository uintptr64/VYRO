//! Native window handle seam (D-026).
//!
//! On Windows the OS layer needs the main window's `HWND` for SMTC and taskbar
//! buttons/progress. `eframe::Frame` exposes the raw window handle; this module
//! converts it to [`ytm_os::NativeWindow`] without leaking `raw-window-handle`
//! types into the OS layer. Other platforms do not need a handle and return
//! `None`.

use raw_window_handle::RawWindowHandle;
use ytm_os::NativeWindow;

/// Converts a raw window handle to the OS layer's native window type.
pub fn from_raw_window_handle(handle: RawWindowHandle) -> Option<NativeWindow> {
    #[cfg(target_os = "windows")]
    {
        match handle {
            RawWindowHandle::Win32(win32) => Some(NativeWindow::Win32(win32.hwnd.get())),
            _ => None,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = handle;
        None
    }
}
