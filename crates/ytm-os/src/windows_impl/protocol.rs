//! The `ytmd://` handler on Windows: `HKCU\Software\Classes\ytmd`.
//!
//! This is exactly what Electron's `setAsDefaultProtocolClient` writes for a user-level
//! registration, and what Windows looks up when a `ytmd://` link is opened:
//!
//! ```text
//! HKCU\Software\Classes\ytmd
//!     (Default)            = "URL:ytmd protocol"
//!     URL Protocol         = ""
//!     shell\open\command
//!         (Default)        = "\"<exe>\" \"%1\""
//! ```
//!
//! No administrator rights are needed; the per-user `Classes` key takes precedence over
//! `HKLM`. Unregistering deletes the key.

use std::path::Path;

use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::core::PCWSTR;

use ytm_core::CoreError;

use crate::protocol::{
    ProtocolDecision, ProtocolState, UninstallDecision, protocol_command, registration_decision,
    uninstall_decision,
};
use crate::windows_impl::raw::wide;

/// The registry key this application owns.
pub(crate) const KEY_PATH: &str = "Software\\Classes\\ytmd";
/// Where we remember a previous foreign handler so uninstall can restore it.
pub(crate) const PREVIOUS_KEY: &str = "Software\\vyro";
pub(crate) const PREVIOUS_VALUE: &str = "PreviousProtocolCommand";

/// Opens (or creates) the key under `HKCU`.
fn open_key(path: &str, create: bool) -> Result<Option<HKEY>, CoreError> {
    let path = wide(path);
    let mut key = HKEY::default();
    if create {
        // SAFETY: `path` is a live wide string and `key` is a valid out-param.
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(path.as_ptr()),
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
        return Ok(Some(key));
    }
    // SAFETY: as above, but opening only.
    let opened = unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), Some(0), KEY_QUERY_VALUE, &mut key)
    };
    if opened.is_err() {
        return Ok(None);
    }
    Ok(Some(key))
}

/// Writes one `REG_SZ` value under `key`.
fn set_string(key: HKEY, name: &str, value: &str) -> Result<(), CoreError> {
    let name = wide(name);
    let value = wide(value);
    // SAFETY: `key` is open for writing, and `value` is a live wide buffer for the call.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            value.as_ptr().cast::<u8>(),
            value.len() * std::mem::size_of::<u16>(),
        )
    };
    // SAFETY: `bytes` views `value`, which outlives the call.
    unsafe {
        RegSetValueExW(
            key,
            if name.len() > 1 { PCWSTR(name.as_ptr()) } else { PCWSTR::null() },
            None,
            REG_SZ,
            Some(bytes),
        )
    }
    .ok()
    .map_err(|error| CoreError::Backend(format!("RegSetValueExW: {error}")))
}

/// Reads one `REG_SZ` value under `key`.
fn get_string(key: HKEY, name: &str) -> Result<Option<String>, CoreError> {
    let name = wide(name);
    let mut size: u32 = 0;
    let mut kind = REG_VALUE_TYPE(0);
    // SAFETY: `key` is open; a NULL buffer asks for the size and `kind` is an out-param.
    let queried = unsafe {
        RegQueryValueExW(
            key,
            if name.len() > 1 { PCWSTR(name.as_ptr()) } else { PCWSTR::null() },
            None,
            Some(&mut kind),
            None,
            Some(&mut size),
        )
    };
    if queried == ERROR_FILE_NOT_FOUND || queried.is_err() || size == 0 || kind != REG_SZ {
        return Ok(None);
    }
    let mut buffer = vec![0u8; size as usize];
    let mut read_kind = REG_VALUE_TYPE(0);
    // SAFETY: `buffer` is `size` bytes, the size the API just reported.
    let read = unsafe {
        RegQueryValueExW(
            key,
            if name.len() > 1 { PCWSTR(name.as_ptr()) } else { PCWSTR::null() },
            None,
            Some(&mut read_kind),
            Some(buffer.as_mut_ptr()),
            Some(&mut size),
        )
    };
    if read.is_err() || read_kind != REG_SZ {
        return Ok(None);
    }
    buffer.truncate(size as usize);
    let wide_value: Vec<u16> = buffer
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|code| *code != 0)
        .collect();
    Ok(Some(String::from_utf16_lossy(&wide_value)))
}

fn read_command() -> Result<Option<String>, CoreError> {
    let path = format!("{KEY_PATH}\\shell\\open\\command");
    match open_key(&path, false)? {
        Some(key) => {
            let value = get_string(key, "")?;
            // SAFETY: `key` was opened above and is closed exactly once here.
            unsafe {
                let _ = RegCloseKey(key);
            }
            Ok(value)
        }
        None => Ok(None),
    }
}

pub(crate) fn state() -> Result<ProtocolState, CoreError> {
    let Some(key) = open_key(KEY_PATH, false)? else {
        return Ok(ProtocolState::unsupported());
    };
    let is_url_protocol = get_string(key, "URL Protocol")?;
    // SAFETY: `key` was opened above and is closed exactly once here.
    unsafe {
        let _ = RegCloseKey(key);
    }
    let command = read_command()?;
    let executable = command.as_deref().and_then(crate::protocol::command_executable);
    Ok(ProtocolState {
        registered: is_url_protocol.is_some(),
        executable,
        location: Some(Path::new(KEY_PATH).to_path_buf()),
    })
}

pub(crate) fn register(executable: &Path) -> Result<ProtocolState, CoreError> {
    let command = protocol_command(executable)?;
    // Read the existing handler so a foreign one (the Electron original) is remembered
    // and can be restored by uninstall.
    let existing_command = read_command()?;
    let decision = registration_decision(existing_command.as_deref(), executable);
    if let ProtocolDecision::NeedsUserConsent { .. } = decision
        && let Some(previous) = existing_command.as_deref()
    {
        let previous_key = open_key(PREVIOUS_KEY, true)?.expect("created");
        let written = set_string(previous_key, PREVIOUS_VALUE, previous);
        // SAFETY: `previous_key` was opened above and is closed once.
        unsafe {
            let _ = RegCloseKey(previous_key);
        }
        written?;
    }
    let key = open_key(KEY_PATH, true)?.expect("creating a key returns a handle");
    let setup =
        set_string(key, "", "URL:ytmd protocol").and_then(|_| set_string(key, "URL Protocol", ""));
    // SAFETY: `key` was created above and is closed exactly once here, even on error.
    unsafe {
        let _ = RegCloseKey(key);
    }
    setup?;
    let command_key_path = format!("{KEY_PATH}\\shell\\open\\command");
    let command_key = open_key(&command_key_path, true)?.expect("created");
    let written = set_string(command_key, "", &command);
    // SAFETY: `command_key` was opened above and is closed exactly once.
    unsafe {
        let _ = RegCloseKey(command_key);
    }
    written?;
    Ok(ProtocolState {
        registered: true,
        executable: Some(executable.to_path_buf()),
        location: Some(Path::new(KEY_PATH).to_path_buf()),
    })
}

pub(crate) fn unregister() -> Result<ProtocolState, CoreError> {
    let executable =
        std::env::current_exe().unwrap_or_else(|_| Path::new("vyro.exe").to_path_buf());
    let existing = state()?;
    let existing_command = read_command()?;
    match uninstall_decision(existing_command.as_deref(), &executable) {
        UninstallDecision::Absent => {
            return Ok(ProtocolState::unsupported());
        }
        UninstallDecision::Foreign(_) => {
            // Another app (Electron original) owns the handler; never delete it.
            return Ok(existing);
        }
        UninstallDecision::Ours => {}
    }
    // Restore a handler we replaced with the user's consent, otherwise remove our key.
    let previous = match open_key(PREVIOUS_KEY, false)? {
        Some(key) => {
            let value = get_string(key, PREVIOUS_VALUE)?;
            // SAFETY: key opened above, closed once.
            unsafe {
                let _ = RegCloseKey(key);
            }
            value.filter(|value| !value.trim().is_empty())
        }
        None => None,
    };
    if let Some(previous) = previous {
        let command_key_path = format!("{KEY_PATH}\\shell\\open\\command");
        let key = open_key(KEY_PATH, true)?.expect("created");
        set_string(key, "", "URL:ytmd protocol")?;
        set_string(key, "URL Protocol", "")?;
        // SAFETY: key opened above, closed once.
        unsafe {
            let _ = RegCloseKey(key);
        }
        let command_key = open_key(&command_key_path, true)?.expect("created");
        let written = set_string(command_key, "", &previous);
        // SAFETY: command_key opened above, closed once.
        unsafe {
            let _ = RegCloseKey(command_key);
        }
        written?;
    } else {
        let path = wide(KEY_PATH);
        // SAFETY: deleting the per-user key this application owns; a missing key is fine.
        let deleted = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr())) };
        if deleted.is_err() && deleted != ERROR_FILE_NOT_FOUND {
            return Err(CoreError::Backend(format!("RegDeleteTreeW: {deleted:?}")));
        }
    }
    // Drop the remembered previous value; keep the identity key for normal settings
    // uninstall only deletes it when the app is removed.
    if let Some(key) = open_key(PREVIOUS_KEY, false)? {
        let _ = set_string(key, PREVIOUS_VALUE, "");
        // SAFETY: key opened above, closed once.
        unsafe {
            let _ = RegCloseKey(key);
        }
    }
    Ok(ProtocolState {
        registered: false,
        executable: None,
        location: Some(Path::new(KEY_PATH).to_path_buf()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_the_per_user_classes_key() {
        assert_eq!(KEY_PATH, "Software\\Classes\\ytmd");
        assert!(KEY_PATH.starts_with("Software\\Classes\\"));
    }
}
