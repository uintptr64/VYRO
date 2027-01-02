//! Windows' installed-apps entry. An in-app update only swaps the files, so the app
//! brings the entry Setup wrote up to date itself. It never creates one, so a portable
//! copy stays out of the list.

use std::path::Path;

/// Whether the entry naming `location` is the one of the install in `directory`: the
/// same folder, which Setup left its uninstaller in.
#[cfg(any(target_os = "windows", test))]
fn owns(location: &str, directory: &Path) -> bool {
    let normal = |path: &str| {
        let path = path.trim_matches('"').replace('/', "\\");
        let path = path.strip_prefix("\\\\?\\").unwrap_or(&path);
        path.trim_end_matches('\\').to_lowercase()
    };
    !location.is_empty()
        && normal(location) == normal(&directory.to_string_lossy())
        && directory.join("uninstall.exe").is_file()
}

/// Writes `version` and the name into the entry of the install in `directory`, if
/// there is one (no-op elsewhere).
pub fn refresh_installed_entry(directory: &Path, version: &str) {
    #[cfg(target_os = "windows")]
    if let Err(error) = windows::refresh(directory, version) {
        ytm_log::warn!("could not update the installed-apps entry: {error}");
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (directory, version);
}

#[cfg(target_os = "windows")]
mod windows {
    use std::path::Path;

    use ::windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ,
        RegCloseKey, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    };
    use ::windows::core::PCWSTR;

    use crate::windows_impl::raw::wide;

    const KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\vyro";

    fn text(key: HKEY, name: &str) -> Option<String> {
        let name = wide(name);
        let mut buffer = vec![0u16; 32_768];
        let mut size = (buffer.len() * 2) as u32;
        // SAFETY: `key` is open, `name` is NUL-terminated and `size` is the byte length
        // of `buffer`.
        let read = unsafe {
            RegGetValueW(
                key,
                PCWSTR::null(),
                PCWSTR(name.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        read.is_ok().then(|| {
            let end = buffer.iter().position(|unit| *unit == 0).unwrap_or(0);
            String::from_utf16_lossy(&buffer[..end])
        })
    }

    fn set(key: HKEY, name: &str, value: &str) -> Result<(), String> {
        let name = wide(name);
        let bytes: Vec<u8> = wide(value).iter().flat_map(|unit| unit.to_le_bytes()).collect();
        // SAFETY: `key` is open for writing; both buffers live across the call.
        unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&bytes)) }
            .ok()
            .map_err(|error| error.to_string())
    }

    pub(super) fn refresh(directory: &Path, version: &str) -> Result<(), String> {
        let path = wide(KEY);
        let mut key = HKEY::default();
        let access = KEY_QUERY_VALUE | KEY_SET_VALUE;
        // SAFETY: `path` is NUL-terminated and `key` is a valid out pointer. Opening
        // never creates the entry.
        let opened = unsafe {
            RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), Some(0), access, &mut key)
        };
        if opened.is_err() {
            return Ok(());
        }
        let mut result = Ok(());
        if text(key, "InstallLocation").is_some_and(|location| super::owns(&location, directory)) {
            for (name, value) in [("DisplayVersion", version), ("DisplayName", "Vyro")] {
                if result.is_ok() && text(key, name).as_deref() != Some(value) {
                    result = set(key, name, value);
                }
            }
        }
        // SAFETY: opened above, closed once.
        unsafe {
            let _ = RegCloseKey(key);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_entry_of_a_setup_install_in_this_folder_is_ours() {
        let dir = std::env::temp_dir().join(format!("vyro-entry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let location = dir.to_string_lossy().into_owned();
        assert!(!owns(&location, &dir), "a portable copy has no uninstaller");
        std::fs::write(dir.join("uninstall.exe"), b"x").unwrap();
        assert!(owns(&location, &dir));
        assert!(owns(&format!("\"{}/\"", location.to_uppercase()), &dir));
        assert!(!owns("", &dir));
        assert!(!owns("C:\\Somewhere\\Else", &dir));
        let _ = std::fs::remove_dir_all(dir);
    }
}
