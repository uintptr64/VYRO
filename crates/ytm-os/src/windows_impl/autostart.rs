//! The Windows login item: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//!
//! This is what Electron's `setLoginItemSettings({openAtLogin})` writes on Windows: a
//! `REG_SZ` value named after the application, holding the quoted executable path. No
//! admin rights are needed and the entry is visible (and removable) in Task Manager's
//! Startup tab.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::core::PCWSTR;

use crate::autostart::AutostartState;
use crate::windows_impl::raw::wide;
use ytm_core::CoreError;

/// The `Run` key path.
pub const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// The value name, from the single application identity.
pub const VALUE_NAME: &str = ytm_core::identity::WINDOWS_AUTOSTART_VALUE;

/// Reads the current entry.
pub(crate) fn state() -> Result<AutostartState, CoreError> {
    let key_path = wide(RUN_KEY);
    let mut key = HKEY::default();
    // SAFETY: `key_path` is a live, NUL-terminated wide string; `key` is a valid out-param.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_path.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if opened.is_err() {
        return Ok(AutostartState { enabled: false, executable: None, location: None });
    }
    let name = wide(VALUE_NAME);
    let mut size: u32 = 0;
    let mut kind = REG_VALUE_TYPE(0);
    // SAFETY: `key` is open and owned by this function; a NULL buffer asks for the size.
    let queried = unsafe {
        RegQueryValueExW(key, PCWSTR(name.as_ptr()), None, Some(&mut kind), None, Some(&mut size))
    };
    if queried == ERROR_FILE_NOT_FOUND || queried.is_err() || size == 0 || kind != REG_SZ {
        // SAFETY: `key` was opened above and is closed exactly once here.
        unsafe {
            let _ = RegCloseKey(key);
        }
        return Ok(AutostartState { enabled: false, executable: None, location: None });
    }
    let mut buffer = vec![0u8; size as usize];
    let mut read_kind = REG_VALUE_TYPE(0);
    // SAFETY: `buffer` is `size` bytes long, matching the size the API just reported.
    let read = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut read_kind),
            Some(buffer.as_mut_ptr()),
            Some(&mut size),
        )
    };
    // SAFETY: `key` is closed here, once.
    unsafe {
        let _ = RegCloseKey(key);
    }
    if read.is_err() || read_kind != REG_SZ {
        return Ok(AutostartState { enabled: false, executable: None, location: None });
    }
    buffer.truncate(size as usize);
    let mut wide_value: Vec<u16> = buffer
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|code| *code != 0)
        .collect();
    // Preserve the command as UTF-16 (no lossy conversion); trim surrounding quotes.
    let quote = u16::from(b'"');
    if wide_value.first() == Some(&quote) && wide_value.last() == Some(&quote) {
        wide_value.remove(0);
        wide_value.pop();
    }
    let executable = PathBuf::from(OsString::from_wide(&wide_value));
    Ok(AutostartState {
        enabled: true,
        executable: Some(executable),
        location: Some(Path::new(RUN_KEY).to_path_buf()),
    })
}

/// Writes or removes the entry.
pub(crate) fn set_enabled(enabled: bool, executable: &Path) -> Result<AutostartState, CoreError> {
    let key_path = wide(RUN_KEY);
    let mut key = HKEY::default();
    // SAFETY: `key_path` is a live wide string; `key` is an out-param.
    // SAFETY: `key_path` is a live wide string and `key` is a valid out-param. The returned
    // disposition is not needed: an existing key opens, a missing one is created.
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_path.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    }
    .ok()
    .map_err(|error| CoreError::Backend(format!("RegCreateKeyExW: {error}")))?;
    let name = wide(VALUE_NAME);
    let result = if enabled {
        // Keep the path as native UTF-16; `display()`/`to_string_lossy()` can alter
        // non-ASCII or unpaired-surrogate paths. The original Electron app calls
        // setLoginItemSettings({ openAtLogin }) with no arguments/openAsHidden, so the
        // login launch starts normally (visible), matching this Run command.
        let mut value: Vec<u16> = Vec::with_capacity(executable.as_os_str().len() + 3);
        value.push(u16::from(b'"'));
        value.extend(executable.as_os_str().encode_wide());
        value.push(u16::from(b'"'));
        value.push(0);
        // SAFETY: `value` is a live `Vec<u16>`; the slice views its bytes for the duration
        // of the `RegSetValueExW` call below, which only reads them.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                value.as_ptr().cast::<u8>(),
                value.len() * std::mem::size_of::<u16>(),
            )
        };
        // SAFETY: `key` is open for writing; `bytes` points into `value`, which is alive.
        unsafe {
            RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes))
                .ok()
                .map_err(|error| CoreError::Backend(format!("RegSetValueExW: {error}")))
        }
    } else {
        // SAFETY: `key` is open for writing; removing a value that may not exist is fine.
        let removed = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
        if removed.is_err() && removed != ERROR_FILE_NOT_FOUND {
            Err(CoreError::Backend(format!("RegDeleteValueW: {removed:?}")))
        } else {
            Ok(())
        }
    };
    // SAFETY: `key` is closed exactly once, whatever the branch above did.
    unsafe {
        let _ = RegCloseKey(key);
    }
    result?;
    Ok(AutostartState {
        enabled,
        executable: enabled.then(|| executable.to_path_buf()),
        location: Some(Path::new(RUN_KEY).to_path_buf()),
    })
}
