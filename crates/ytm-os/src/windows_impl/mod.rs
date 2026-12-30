//! The Windows backend (spec §19–§22, §25.1).
//!
//! Written against the documented Win32 and WinRT APIs through the `windows` crate. Every
//! `unsafe` call in this crate lives in [`raw`], where each block says which API it calls
//! and why the pointer is valid.
//!
//! # What the front end must do here
//!
//! Windows is the one platform where several of these services are tied to a window: SMTC
//! is created for an `HWND`, and the thumbnail buttons and progress bar are per-window. The
//! front end passes that handle in [`crate::OsLayerConfig::window`]; without it the
//! window-bound services report [`ytm_core::CoreError::Unavailable`] and the shortcut,
//! login-item and single-instance backends still work.

pub(crate) mod autostart;
pub(crate) mod external;
pub(crate) mod http;
pub(crate) mod installer_helper;
pub(crate) mod monitors;
pub(crate) mod notifications;
pub(crate) mod pipe;
pub(crate) mod protocol;
pub(crate) mod raw;
pub(crate) mod session;
pub(crate) mod shortcuts;
pub(crate) mod single_instance;
pub(crate) mod smtc;
pub(crate) mod taskbar;
pub(crate) mod tray;

/// Keeps the multithreaded apartment alive, so that a thread which initialises no COM of
/// its own (the state publisher) belongs to it. No thread's apartment is changed.
pub(crate) fn ensure_com() {
    static MTA: std::sync::Once = std::sync::Once::new();
    MTA.call_once(|| {
        // SAFETY: takes no pointers of ours; the usage is held until the process ends.
        if let Err(error) = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() } {
            ytm_log::info!("COM apartment: {error}");
        }
    });
}

/// The window handle, or an honest error naming what needs it.
pub(crate) fn window_handle(
    window: Option<crate::NativeWindow>,
) -> Result<windows::Win32::Foundation::HWND, ytm_core::CoreError> {
    match window {
        Some(crate::NativeWindow::Win32(raw)) => {
            Ok(windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void))
        }
        _ => {
            Err(ytm_core::CoreError::Unavailable("the main window handle (OsLayerConfig::window)"))
        }
    }
}
