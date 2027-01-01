//! XDG autostart (`~/.config/autostart/vyro.desktop`).
//!
//! Reads and writes the same desktop entry the desktop environment's own startup editor
//! shows, so the setting is visible and reversible outside the app.

use std::path::Path;

use ytm_core::CoreError;

use crate::autostart::{AutostartState, linux_autostart_file, linux_desktop_entry};

pub(crate) fn state() -> Result<AutostartState, CoreError> {
    let Some(path) = linux_autostart_file() else {
        return Err(CoreError::Unavailable("$HOME is not set, so there is no login item"));
    };
    if !path.is_file() {
        return Ok(AutostartState { enabled: false, executable: None, location: Some(path) });
    }
    let contents = std::fs::read_to_string(&path)
        .map_err(|error| CoreError::Backend(format!("{}: {error}", path.display())))?;
    // `Hidden=true` disables an entry without deleting it (XDG spec); the original never
    // wrote it, but a user may have, and reporting it as enabled would be a lie.
    let hidden = contents.lines().any(|line| line.trim() == "Hidden=true");
    let executable =
        contents.lines().find_map(|line| line.strip_prefix("Exec=")).map(parse_exec).transpose()?;
    Ok(AutostartState { enabled: !hidden, executable, location: Some(path) })
}

/// Unquotes one `Exec=` value (the inverse of `desktop_entry_quote`).
pub(crate) fn unquote_exec(value: &str) -> Result<std::path::PathBuf, CoreError> {
    parse_exec(value)
}

/// Unquotes one `Exec=` value (the inverse of `desktop_entry_quote`).
fn parse_exec(value: &str) -> Result<std::path::PathBuf, CoreError> {
    let value = value.trim();
    let unquoted = value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).unwrap_or(value);
    let mut out = String::with_capacity(unquoted.len());
    let mut chars = unquoted.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    Ok(std::path::PathBuf::from(out))
}

pub(crate) fn set_enabled(enabled: bool, executable: &Path) -> Result<AutostartState, CoreError> {
    let Some(path) = linux_autostart_file() else {
        return Err(CoreError::Unavailable("$HOME is not set, so there is no login item to write"));
    };
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path)
                .map_err(|error| CoreError::Backend(format!("{}: {error}", path.display())))?;
        }
        return Ok(AutostartState { enabled: false, executable: None, location: Some(path) });
    }
    let desired = linux_desktop_entry(executable);
    let current = std::fs::read_to_string(&path).ok();
    if current.as_deref() == Some(desired.as_str()) {
        return Ok(AutostartState {
            enabled: true,
            executable: Some(executable.to_path_buf()),
            location: Some(path),
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| CoreError::Backend(format!("{}: {error}", parent.display())))?;
    }
    crate::autostart::write_atomic(&path, desired.as_bytes())?;
    Ok(AutostartState {
        enabled: true,
        executable: Some(executable.to_path_buf()),
        location: Some(path),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_parsing_is_the_inverse_of_quoting() {
        for original in ["/usr/bin/vyro", "/opt/My App/vyro", "/a/$b/c", "/a/\"q\"/c"] {
            let quoted = crate::autostart::desktop_entry_quote(original);
            let parsed = parse_exec(&quoted).unwrap();
            assert_eq!(parsed, std::path::PathBuf::from(original), "{quoted}");
        }
    }

    #[test]
    fn an_unquoted_exec_is_still_accepted() {
        assert_eq!(parse_exec("/usr/bin/vyro").unwrap(), std::path::PathBuf::from("/usr/bin/vyro"));
    }
}
