//! Opens a URL in the user's default browser.
//!
//! `ShellExecuteW` with the `open` verb, which is exactly what Electron's
//! `shell.openExternal` does on Windows. The URL arrives already checked by
//! [`crate::external::ExternalLinkPolicy`], so only an `http(s)` URL on an allowed host
//! reaches this function; it is passed as a single wide string, never through a shell.

use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;
use ytm_core::CoreError;

use crate::windows_impl::raw::wide;

pub(crate) fn open(url: &str) -> Result<(), CoreError> {
    let operation = wide("open");
    let target = wide(url);
    // Some URL handlers are COM objects and this may be a new thread.
    // SAFETY: no pointers; balanced below when it succeeded.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    // SAFETY: both strings are live, NUL-terminated wide buffers for the whole call; the
    // call takes no other pointers. A return value <= 32 means "failed" for historical
    // reasons, which is what the check below reports.
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if com.is_ok() {
        // SAFETY: pairs with the successful call above, on the same thread.
        unsafe { CoUninitialize() };
    }
    if result.0 as usize <= 32 {
        return Err(CoreError::Unavailable("the default browser (ShellExecuteW failed)"));
    }
    Ok(())
}
