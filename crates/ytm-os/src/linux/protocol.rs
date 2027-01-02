//! The `ytmd://` handler on Linux: an XDG desktop entry plus `xdg-mime`.
//!
//! Two steps, both reversible: write `~/.local/share/applications/<app>.desktop` declaring
//! `MimeType=x-scheme-handler/ytmd;`, then make it the default handler with
//! `xdg-mime default <entry> x-scheme-handler/ytmd`. Writing the file alone is not enough:
//! most desktops only honour a *default* association for a scheme.
//!
//! `xdg-mime` is invoked with fixed arguments only — never with anything derived from a URL
//! — and its absence is reported rather than ignored.

use std::path::Path;

use ytm_core::CoreError;

use crate::protocol::{ProtocolState, linux_desktop_entry, linux_desktop_file};

/// The `xdg-mime` argument that names the scheme.
pub(crate) const MIME_TYPE: &str = "x-scheme-handler/ytmd";

pub(crate) fn state() -> Result<ProtocolState, CoreError> {
    let Some(path) = linux_desktop_file() else {
        return Err(CoreError::Unavailable("$HOME is not set, so there is no protocol handler"));
    };
    if !path.is_file() {
        return Ok(ProtocolState { registered: false, executable: None, location: Some(path) });
    }
    let contents = std::fs::read_to_string(&path)
        .map_err(|error| CoreError::Backend(format!("{}: {error}", path.display())))?;
    let declares = contents
        .lines()
        .any(|line| line.trim_start().starts_with("MimeType=") && line.contains(MIME_TYPE));
    let executable = contents
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))
        .map(|value| {
            let value = value.trim();
            // Drop the ` %u` field code and unquote, the inverse of the entry writer.
            let value = value.strip_suffix(" %u").unwrap_or(value);
            crate::linux::autostart::unquote_exec(value)
        })
        .transpose()?;
    let is_default = default_is(&path);
    Ok(ProtocolState { registered: declares && is_default, executable, location: Some(path) })
}

/// Whether `xdg-mime` reports `path`'s file name as the scheme's default.
fn default_is(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Ok(output) =
        std::process::Command::new("xdg-mime").args(["query", "default", MIME_TYPE]).output()
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout).trim() == name
}

pub(crate) fn register(executable: &Path) -> Result<ProtocolState, CoreError> {
    let Some(path) = linux_desktop_file() else {
        return Err(CoreError::Unavailable("$HOME is not set, so there is no handler to write"));
    };
    let desired = linux_desktop_entry(executable);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(desired.as_str()) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| CoreError::Backend(format!("{}: {error}", parent.display())))?;
        }
        crate::autostart::write_atomic(&path, desired.as_bytes())?;
    }
    make_default(&path)?;
    Ok(ProtocolState {
        registered: true,
        executable: Some(executable.to_path_buf()),
        location: Some(path),
    })
}

/// Runs `xdg-mime default` for the entry.
fn make_default(path: &Path) -> Result<(), CoreError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CoreError::InvalidArgument("the desktop entry has no file name".into()))?;
    let output = std::process::Command::new("xdg-mime")
        .args(["default", name, MIME_TYPE])
        .output()
        .map_err(|_| CoreError::Unavailable("xdg-mime (xdg-utils) is not installed"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(CoreError::Backend(format!(
            "xdg-mime default failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

pub(crate) fn unregister() -> Result<ProtocolState, CoreError> {
    let Some(path) = linux_desktop_file() else {
        return Err(CoreError::Unavailable("$HOME is not set, so there is no handler to remove"));
    };
    if path.exists() {
        std::fs::remove_file(&path)
            .map_err(|error| CoreError::Backend(format!("{}: {error}", path.display())))?;
    }
    Ok(ProtocolState { registered: false, executable: None, location: Some(path) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mime_type_is_the_scheme_handler_one() {
        assert_eq!(MIME_TYPE, "x-scheme-handler/ytmd");
    }

    #[test]
    fn unregistering_without_a_registration_is_a_no_op() {
        // The child-process tests cover the real path; here we only need "does not panic
        // when there is nothing to remove" without touching the real account.
        let Some(path) = linux_desktop_file() else {
            return;
        };
        if path.exists() {
            // Never delete a real user's handler from a unit test.
            return;
        }
        let state = unregister().expect("unregister is idempotent");
        assert!(!state.registered);
    }
}
