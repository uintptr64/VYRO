//! Native message box for pre-ready crashes (F343).
//!
//! Windows uses `MessageBoxW` (the same OS dialog Electron's `dialog.showErrorBox` uses);
//! other platforms keep their shell helper in `ytm-app` and return `false` here.

/// Shows a modal error box with the given title and text. Returns `true` when the native
/// dialog was actually shown.
pub fn show_error(title: &str, text: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        use windows::core::PCWSTR;

        let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: both wide buffers are NUL-terminated and live for the call; a null owner
        // lets Windows pick the active monitor. MessageBoxW returns 0 when it fails.
        let result = unsafe {
            MessageBoxW(None, PCWSTR(text.as_ptr()), PCWSTR(title.as_ptr()), MB_OK | MB_ICONERROR)
        };
        result.0 != 0
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (title, text);
        false
    }
}

/// The exact pre-ready crash dialog title.
pub const CRASH_TITLE: &str = "Vyro stopped unexpectedly";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_dialog_title_matches_the_original() {
        assert_eq!(CRASH_TITLE, "Vyro stopped unexpectedly");
        #[cfg(not(target_os = "windows"))]
        assert!(!show_error(CRASH_TITLE, "ignored on non-Windows"));
    }
}
