//! "Open VYRO at sign-in" (spec §6.1 `general.startOnBoot`, F068, F106).
//!
//! The original called `app.setLoginItemSettings({ openAtLogin })` on **every** config
//! change, not only when `general.startOnBoot` changed (F106). That is why this module has
//! a `set_enabled` that is cheap and idempotent, and a separate [`Autostart::state`] so the
//! settings UI can show what the OS actually has rather than what the file says.
//!
//! What "the login item" is differs per platform, and each backend writes exactly what the
//! platform documents:
//!
//! | Platform | Mechanism | Written by |
//! | --- | --- | --- |
//! | Linux | `~/.config/autostart/<app>.desktop`, XDG autostart spec | [`crate::linux::autostart`] |
//! | Windows | `HKCU\…\CurrentVersion\Run` value `vyro` | [`crate::windows_impl::autostart`] |
//! | macOS | a LaunchAgent plist in `~/Library/LaunchAgents` | [`crate::macos::autostart`] |
//!
//! # Tests must not touch the real account
//!
//! Every path here is derived from `$HOME` (or `$XDG_CONFIG_HOME`) *at call time*, and the
//! tests in `crates/ytm-os/tests/` set `HOME` to a temporary directory before touching
//! anything. Nothing in this crate writes to a fixed absolute path.

use std::path::{Path, PathBuf};

use ytm_core::CoreError;

/// The desktop-entry / registry-value / label name. Used for the file name, so it is part
/// of the user's profile contract: changing it orphans an existing entry.
pub const ENTRY_NAME: &str = ytm_core::identity::APP_ID;

/// The `Name=` shown by the desktop's own startup editor.
pub const DISPLAY_NAME: &str = ytm_core::identity::DISPLAY_NAME;

/// What the OS currently has on record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartState {
    /// Whether the login item exists.
    pub enabled: bool,
    /// The executable it launches, when it could be read back.
    pub executable: Option<PathBuf>,
    /// Where the entry lives, for logs and for a "reveal in folder" button.
    pub location: Option<PathBuf>,
}

impl AutostartState {
    /// The state of a platform that has no login item at all.
    pub const fn unsupported() -> Self {
        Self { enabled: false, executable: None, location: None }
    }
}

/// The login-item backend for this platform.
#[derive(Debug, Clone, Copy, Default)]
pub struct Autostart;

impl Autostart {
    /// A backend handle. Touches nothing until a method is called.
    pub const fn new() -> Self {
        Self
    }

    /// Reads the current state without changing it.
    pub fn state(&self) -> Result<AutostartState, CoreError> {
        #[cfg(target_os = "linux")]
        {
            crate::linux::autostart::state()
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows_impl::autostart::state()
        }
        #[cfg(target_os = "macos")]
        {
            crate::macos::autostart::state()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            Err(CoreError::Unavailable("login item"))
        }
    }

    /// Enables or disables the login item so that it launches `executable`.
    ///
    /// Idempotent: enabling an already-correct entry rewrites it only when its contents
    /// differ, so calling this on every config change (as the original did) does not churn
    /// the user's `~/.config` or registry on every keystroke in the settings window.
    pub fn set_enabled(
        &self,
        enabled: bool,
        executable: &Path,
    ) -> Result<AutostartState, CoreError> {
        if enabled && executable.as_os_str().is_empty() {
            return Err(CoreError::InvalidArgument(
                "cannot register a login item without an executable path".into(),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            crate::linux::autostart::set_enabled(enabled, executable)
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows_impl::autostart::set_enabled(enabled, executable)
        }
        #[cfg(target_os = "macos")]
        {
            crate::macos::autostart::set_enabled(enabled, executable)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            let _ = (enabled, executable);
            Err(CoreError::Unavailable("login item"))
        }
    }
}

/// The Linux desktop-entry file, as a string.
///
/// Pure so it can be tested without a filesystem, and so a user can be shown exactly what
/// would be written. Follows the XDG Desktop Entry specification's `[Desktop Entry]`
/// group, with `Type=Application` (a `StartupNotify`-less background launcher) and
/// `X-GNOME-Autostart-enabled=true` (GNOME ignores entries without it in some versions,
/// and other desktops ignore the key).
///
/// `executable` is quoted with the desktop entry spec's own escaping: arguments were
/// quoted with `"`, and `\`, `"`, `` ` ``, `$` are escaped, which is what makes a path with
/// a space launch correctly.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_desktop_entry(executable: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.5\n\
         Name={DISPLAY_NAME}\n\
         Comment=YouTube Music player\n\
         Exec={}\n\
         Terminal=false\n\
         StartupNotify=false\n\
         X-GNOME-Autostart-enabled=true\n\
         X-GNOME-Autostart-Delay=3\n",
        desktop_entry_quote(&executable.to_string_lossy())
    )
}

/// Quotes one `Exec` argument as the desktop entry specification requires.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn desktop_entry_quote(argument: &str) -> String {
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    for ch in argument.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// Writes `bytes` to `path` atomically: a sibling temp file, `fsync`, then `rename`.
///
/// The same technique `ytm-store` uses; repeated here rather than depending on the store
/// crate, because `ytm-os` must not pull the settings schema in just to write a desktop
/// entry. On Windows the `rename` is `MoveFileEx`-equivalent (`std::fs::rename` replaces
/// an existing file there since Rust 1.80), which is what the registry-free macOS/Linux
/// paths need.
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(|| {
        CoreError::InvalidArgument(format!("{} has no parent directory", path.display()))
    })?;
    let temp = parent.join(format!(
        ".{}.vyro-tmp-{}",
        path.file_name().and_then(|name| name.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        CoreError::Backend(format!("{}: {error}", path.display()))
    })
}

/// `$XDG_CONFIG_HOME`, or `$HOME/.config` when unset (XDG Base Directory specification).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn xdg_config_home() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("XDG_CONFIG_HOME")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".config"))
}

/// The `~/.config/autostart/vyro.desktop` path.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_autostart_file() -> Option<PathBuf> {
    xdg_config_home().map(|config| config.join("autostart").join(format!("{ENTRY_NAME}.desktop")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_entry_is_the_one_the_desktop_editor_shows() {
        let entry = linux_desktop_entry(Path::new("/usr/bin/vyro"));
        assert!(entry.starts_with("[Desktop Entry]\n"), "{entry}");
        assert!(entry.contains("Type=Application\n"));
        assert!(entry.contains("Name=VYRO\n"));
        assert!(entry.contains("Exec=\"/usr/bin/vyro\"\n"), "{entry}");
        assert!(entry.contains("Terminal=false\n"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true\n"));
        // Every line is either the group header, a comment-free key=value, or blank.
        for line in entry.lines() {
            assert!(
                line.is_empty() || line.starts_with('[') || line.contains('='),
                "unexpected line: {line}"
            );
        }
        assert!(entry.ends_with('\n'));
    }

    #[test]
    fn a_path_with_spaces_and_quotes_is_escaped() {
        let entry = linux_desktop_entry(Path::new("/opt/My App/ytm$(id)\"`.sh"));
        assert!(
            entry.contains(r#"Exec="/opt/My App/ytm\$(id)\"\`".sh""#)
                || entry.contains(r#"Exec="/opt/My App/ytm\$(id)\"\`.sh""#),
            "{entry}"
        );
        // The whole argument is inside one pair of outer quotes.
        let exec = entry.lines().find(|line| line.starts_with("Exec=")).unwrap();
        assert_eq!(exec.matches('"').count() % 2, 1, "{exec}");
    }

    #[test]
    fn quoting_escapes_the_reserved_characters() {
        assert_eq!(desktop_entry_quote("plain"), "\"plain\"");
        assert_eq!(desktop_entry_quote("a b"), "\"a b\"");
        assert_eq!(desktop_entry_quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(desktop_entry_quote("a$b"), "\"a\\$b\"");
        assert_eq!(desktop_entry_quote("a`b"), "\"a\\`b\"");
        assert_eq!(desktop_entry_quote("a\\b"), "\"a\\\\b\"");
    }

    #[test]
    fn the_entry_name_is_stable_and_matches_the_file_name() {
        assert_eq!(ENTRY_NAME, "vyro");
        assert_eq!(DISPLAY_NAME, "VYRO");
        let file = linux_autostart_file().expect("HOME is set in tests");
        assert!(file.ends_with("autostart/vyro.desktop"), "{}", file.display());
    }

    #[test]
    fn xdg_config_home_wins_over_home() {
        // Pure function of the environment; the test suite sets both to temporary dirs.
        let expected = std::env::var("XDG_CONFIG_HOME").ok().filter(|dir| !dir.is_empty());
        let actual = xdg_config_home();
        match expected {
            Some(dir) => assert_eq!(actual, Some(PathBuf::from(dir))),
            None => {
                let home = std::env::var("HOME").unwrap();
                assert_eq!(actual, Some(PathBuf::from(home).join(".config")));
            }
        }
    }

    #[test]
    fn an_empty_executable_is_refused_before_anything_is_written() {
        let error = Autostart::new().set_enabled(true, Path::new("")).unwrap_err();
        assert!(matches!(error, CoreError::InvalidArgument(_)), "{error:?}");
    }
}
