//! The single application-identity definition.
//!
//! VYRO keeps its own desktop entry, single-instance channel, keyring entries,
//! configuration, log and cache directories. Every one of those names is derived
//! from the constants here rather than spelled out in each crate.
//!
//! The companion protocol names (`_ytmdesktop._tcp.local`, `ytmdesktop-ipc`,
//! port 9863, the `ytmd` URL scheme) are contracts with existing remote-control
//! tools and deliberately stay; they are not application identity.

use std::path::PathBuf;

/// The package/binary/desktop identity.
pub const APP_ID: &str = "vyro";

/// The identity of the build before the rename; only the first-start copy, the
/// old single-instance lock and the installer use it.
pub const OLD_APP_ID: &str = "ytmdesktop-rs";

/// The identity of the previous app (Magpi 0.7.x) that existing users have. Its data
/// folder and sign-in entries are copied on first start; the old folder stays as a
/// backup.
pub const LEGACY_APP_ID: &str = "magpi";

/// The previous app's human-readable name, used only in legacy migration messages.
pub const LEGACY_DISPLAY_NAME: &str = "Magpi";

/// The human-readable application name shown in menus, notifications and MPRIS.
pub const DISPLAY_NAME: &str = "VYRO";

/// The desktop entry file name (also used by `ProtocolHandler` on Linux).
pub const DESKTOP_FILE_NAME: &str = "vyro.desktop";

/// The MPRIS bus name (`org.mpris.MediaPlayer2.<identity>`).
pub const MPRIS_SERVICE_NAME: &str = "org.mpris.MediaPlayer2.vyro";

/// The MPRIS object path (fixed by the MPRIS specification).
pub const MPRIS_OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";

/// The keyring service name for secrets.
pub const KEYRING_SERVICE: &str = "vyro";

/// The value name used for the per-user Windows `Run` autostart entry.
pub const WINDOWS_AUTOSTART_VALUE: &str = "vyro";

/// The Windows single-instance mutex (`Local\` keeps it per login session).
pub const WINDOWS_MUTEX_NAME: &str = "Local\\vyro";

/// The Windows single-instance named pipe.
pub const WINDOWS_PIPE_NAME: &str = "\\\\.\\pipe\\vyro";

/// The Windows AppUserModelID (taskbar, toasts, media controls).
pub const WINDOWS_AUMID: &str = "VYRO.Desktop";

/// The macOS bundle identifier and LaunchAgent label.
pub const MACOS_BUNDLE_ID: &str = "app.vyro.desktop";

/// The AppStream/desktop-application id.
pub const APPSTREAM_ID: &str = "app.vyro.desktop";

/// The product string update manifests must carry.
pub const UPDATE_PRODUCT: &str = "vyro";

/// The directory name used for configuration, state and cache subdirectories.
pub const PRODUCT_DIR: &str = if cfg!(any(windows, target_os = "macos")) { "VYRO" } else { APP_ID };

/// The previous app's directory name (Magpi) in the same parent, kept for migration.
pub const LEGACY_PRODUCT_DIR: &str =
    if cfg!(any(windows, target_os = "macos")) { LEGACY_DISPLAY_NAME } else { LEGACY_APP_ID };

fn non_empty_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

#[cfg(unix)]
fn home() -> Option<PathBuf> {
    non_empty_env("HOME")
}

/// The per-user configuration directory for this application.
///
/// Linux: `$XDG_CONFIG_HOME/vyro` (or `~/.config/vyro`).
/// macOS: `~/Library/Application Support/VYRO`.
/// Windows: `%APPDATA%\VYRO`.
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        non_empty_env("APPDATA").map(|root| root.join(PRODUCT_DIR))
    }
    #[cfg(target_os = "macos")]
    {
        home().map(|root| root.join("Library").join("Application Support").join(PRODUCT_DIR))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        non_empty_env("XDG_CONFIG_HOME")
            .or_else(|| home().map(|root| root.join(".config")))
            .map(|root| root.join(PRODUCT_DIR))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        None
    }
}

/// The per-user cache directory for this application.
///
/// Linux: `$XDG_CACHE_HOME/vyro` (or `~/.cache/vyro`).
/// macOS: `~/Library/Caches/VYRO`.
/// Windows: `%LOCALAPPDATA%\VYRO\cache`.
pub fn cache_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        non_empty_env("LOCALAPPDATA").map(|root| root.join(PRODUCT_DIR).join("cache"))
    }
    #[cfg(target_os = "macos")]
    {
        home().map(|root| root.join("Library").join("Caches").join(PRODUCT_DIR))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        non_empty_env("XDG_CACHE_HOME")
            .or_else(|| home().map(|root| root.join(".cache")))
            .map(|root| root.join(PRODUCT_DIR))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        None
    }
}

/// The per-user data directory for this application (webview profile, caches).
///
/// Linux: `$XDG_DATA_HOME/vyro` (or `~/.local/share/vyro`).
/// macOS: `~/Library/Application Support/VYRO`.
/// Windows: `%APPDATA%\VYRO`.
pub fn data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        non_empty_env("APPDATA").map(|root| root.join(PRODUCT_DIR))
    }
    #[cfg(target_os = "macos")]
    {
        home().map(|root| root.join("Library").join("Application Support").join(PRODUCT_DIR))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        non_empty_env("XDG_DATA_HOME")
            .or_else(|| home().map(|root| root.join(".local").join("share")))
            .map(|root| root.join(PRODUCT_DIR))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        None
    }
}

/// The per-user log directory for this application.
///
/// Linux: `$XDG_STATE_HOME/vyro/log` (or `~/.local/state/vyro/log`).
/// macOS: `~/Library/Logs/VYRO`.
/// Windows: `%APPDATA%\VYRO\logs`.
pub fn log_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        non_empty_env("APPDATA").map(|root| root.join(PRODUCT_DIR).join("logs"))
    }
    #[cfg(target_os = "macos")]
    {
        home().map(|root| root.join("Library").join("Logs").join(PRODUCT_DIR))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        non_empty_env("XDG_STATE_HOME")
            .or_else(|| home().map(|root| root.join(".local").join("state")))
            .map(|root| root.join(PRODUCT_DIR).join("log"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_is_defined_once_and_is_consistent() {
        assert_eq!(APP_ID, "vyro");
        assert_ne!(APP_ID, OLD_APP_ID);
        assert_ne!(APP_ID, LEGACY_APP_ID);
        assert!(LEGACY_PRODUCT_DIR.eq_ignore_ascii_case(LEGACY_APP_ID));
        assert!(PRODUCT_DIR.eq_ignore_ascii_case(APP_ID));
        assert_eq!(DESKTOP_FILE_NAME, format!("{APP_ID}.desktop"));
        assert_eq!(MPRIS_SERVICE_NAME, format!("org.mpris.MediaPlayer2.{APP_ID}"));
        assert_eq!(KEYRING_SERVICE, APP_ID);
        assert_eq!(WINDOWS_AUTOSTART_VALUE, APP_ID);
        assert_eq!(WINDOWS_MUTEX_NAME, format!("Local\\{APP_ID}"));
        assert_eq!(WINDOWS_PIPE_NAME, format!("\\\\.\\pipe\\{APP_ID}"));
        assert!(MACOS_BUNDLE_ID.contains(APP_ID));
        assert!(UPDATE_PRODUCT == APP_ID);
    }
}
