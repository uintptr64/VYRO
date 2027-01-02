//! Discord IPC endpoint discovery (spec §14.1, F281).
//!
//! Discord listens on `discord-ipc-0` … `discord-ipc-9`. On POSIX the directory is the
//! first non-empty of `XDG_RUNTIME_DIR`, `TMPDIR`, `TMP`, `TEMP`, else `/tmp`, with one
//! trailing slash stripped. Snap and Flatpak installs move the socket into well-known
//! subdirectories that are checked in that order. On Windows the endpoint is the named
//! pipe `\\?\pipe\discord-ipc-<n>`.

use std::path::PathBuf;

/// How many ids Discord tries: `0..=9`.
pub const ID_RANGE: std::ops::RangeInclusive<u8> = 0..=9;

/// Resolves the base directory that contains Discord's sockets on POSIX.
///
/// Empty values are treated as unset, exactly like JavaScript's `||` chain in the
/// original. A single trailing `/` is stripped (`replace(/\/$/, "")`).
pub fn resolve_prefix(
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    tmpdir: Option<&std::ffi::OsStr>,
    tmp: Option<&std::ffi::OsStr>,
    temp: Option<&std::ffi::OsStr>,
) -> String {
    let chosen =
        [xdg_runtime_dir, tmpdir, tmp, temp].into_iter().flatten().find(|value| !value.is_empty());
    let prefix = match chosen {
        Some(value) => value.to_string_lossy().into_owned(),
        None => "/tmp".to_string(),
    };
    prefix.strip_suffix('/').unwrap_or(&prefix).to_string()
}

/// The base directory from the current process environment.
pub fn prefix_from_env() -> String {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR");
    let tmpdir = std::env::var_os("TMPDIR");
    let tmp = std::env::var_os("TMP");
    let temp = std::env::var_os("TEMP");
    resolve_prefix(xdg.as_deref(), tmpdir.as_deref(), tmp.as_deref(), temp.as_deref())
}

/// Builds the socket path for `id` under `prefix` on POSIX.
///
/// Snap's directory wins over Flatpak's, and the Flatpak socket lives under an `app/`
/// subdirectory even though the probe checks `com.discordapp.Discord` directly —
/// both quirks are in the original and are reproduced verbatim.
#[cfg(unix)]
pub fn ipc_path_for(id: u8, prefix: &str) -> PathBuf {
    let snap = format!("{prefix}/snap.discord");
    if std::path::Path::new(&snap).is_dir() {
        return PathBuf::from(format!("{snap}/discord-ipc-{id}"));
    }
    let flatpak = format!("{prefix}/com.discordapp.Discord");
    if std::path::Path::new(&flatpak).is_dir() {
        return PathBuf::from(format!("{prefix}/app/com.discordapp.Discord/discord-ipc-{id}"));
    }
    PathBuf::from(format!("{prefix}/discord-ipc-{id}"))
}

/// Builds the socket path for `id` under an explicit prefix (POSIX).
#[cfg(not(unix))]
pub fn ipc_path_for(id: u8, _prefix: &str) -> PathBuf {
    PathBuf::from(format!("\\\\?\\pipe\\discord-ipc-{id}"))
}

/// The socket path Discord would use for `id` right now.
pub fn ipc_path(id: u8) -> PathBuf {
    ipc_path_for(id, &prefix_from_env())
}

/// All ten candidate paths, in the order they are tried.
pub fn candidate_paths(prefix_override: Option<&str>) -> Vec<PathBuf> {
    let prefix = match prefix_override {
        Some(prefix) => prefix.to_string(),
        None => prefix_from_env(),
    };
    ID_RANGE.map(|id| ipc_path_for(id, &prefix)).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::Path;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("vyro-discord-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn prefix_precedence_matches_the_original_chain() {
        assert_eq!(
            resolve_prefix(Some(OsStr::new("/xdg")), Some(OsStr::new("/t")), None, None),
            "/xdg"
        );
        assert_eq!(resolve_prefix(Some(OsStr::new("")), Some(OsStr::new("/t")), None, None), "/t");
        assert_eq!(
            resolve_prefix(None, Some(OsStr::new("")), Some(OsStr::new("/tmpdir")), None),
            "/tmpdir"
        );
        assert_eq!(resolve_prefix(Some(OsStr::new("")), Some(OsStr::new("")), None, None), "/tmp");
        assert_eq!(resolve_prefix(None, None, None, None), "/tmp");
        assert_eq!(
            resolve_prefix(Some(OsStr::new("/run/user/1000/")), None, None, None),
            "/run/user/1000"
        );
        // Only one trailing slash is stripped, like `replace(/\/$/, "")`.
        assert_eq!(resolve_prefix(Some(OsStr::new("/run//")), None, None, None), "/run/");
    }

    #[test]
    fn socket_paths_use_snap_then_flatpak_then_plain() {
        let dir = temp_dir("discovery");
        let prefix = dir.to_string_lossy().into_owned();
        assert_eq!(ipc_path_for(3, &prefix), dir.join("discord-ipc-3"));

        std::fs::create_dir_all(dir.join("com.discordapp.Discord")).unwrap();
        assert_eq!(ipc_path_for(0, &prefix), dir.join("app/com.discordapp.Discord/discord-ipc-0"));

        std::fs::create_dir_all(dir.join("snap.discord")).unwrap();
        assert_eq!(ipc_path_for(9, &prefix), dir.join("snap.discord/discord-ipc-9"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn candidates_cover_ids_zero_through_nine_under_the_prefix() {
        let dir = temp_dir("candidates");
        let prefix = dir.to_string_lossy().into_owned();
        let paths = candidate_paths(Some(&prefix));
        assert_eq!(paths.len(), 10);
        for (id, path) in paths.iter().enumerate() {
            assert_eq!(path, &Path::new(&prefix).join(format!("discord-ipc-{id}")));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trailing_slash_in_prefix_does_not_double_the_separator() {
        let dir = temp_dir("slash");
        let with_slash = format!("{}/", dir.to_string_lossy());
        let prefix = resolve_prefix(Some(OsStr::new(&with_slash)), None, None, None);
        assert_eq!(ipc_path_for(0, &prefix), dir.join("discord-ipc-0"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
