//! The throwaway profile of one sign-in, and removing the first build's profile.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Temporary sign-in profiles, below the app's data directory.
const TEMPORARY: &str = "signin-tmp";
/// The app's own sign-in profile, kept until sign-out so it can renew the
/// session. WebView2 and Windows encrypt it.
const PERSISTENT: &str = "signin-profile";
/// Present while a sign-out still has to delete [`PERSISTENT`].
const REMOVE: &str = "signin-profile-remove";
/// The first build's persistent profile, below the app's data directory.
const OLD: &str = "webview";

/// A new, empty profile directory.
pub fn create_temporary(data_dir: &Path) -> io::Result<PathBuf> {
    let parent = data_dir.join(TEMPORARY);
    std::fs::create_dir_all(&parent)?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let path = parent.join(format!("{}-{nanos}", std::process::id()));
    std::fs::create_dir(&path)?;
    Ok(path)
}

/// Removes every temporary profile. Also called at start, after a crash.
pub fn remove_temporary(data_dir: &Path) {
    let _ = remove_child(data_dir, TEMPORARY);
}

/// Removes the temporary profiles other runs left behind. Safe beside a
/// sign-in of this run, whose profiles carry its process id.
pub fn remove_leftovers(data_dir: &Path) {
    let parent = data_dir.join(TEMPORARY);
    let plain = std::fs::symlink_metadata(&parent).is_ok_and(|meta| meta.is_dir())
        && parent.canonicalize().ok()
            == data_dir.canonicalize().ok().map(|dir| dir.join(TEMPORARY));
    let Some(entries) = plain.then(|| std::fs::read_dir(&parent).ok()).flatten() else { return };
    let ours = format!("{}-", std::process::id());
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&ours) {
            let _ = remove_tree(&entry.path());
        }
    }
}

/// Whether a sign-in left a profile that can renew.
pub fn exists(data_dir: &Path) -> bool {
    !data_dir.join(REMOVE).exists() && data_dir.join(PERSISTENT).is_dir()
}

/// The persistent profile, created if missing. Fails while a signed-out one
/// cannot be deleted yet: it is never used again.
pub fn persistent(data_dir: &Path) -> io::Result<PathBuf> {
    finish_removal(data_dir)?;
    let path = data_dir.join(PERSISTENT);
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

/// Sign-out: from now on the profile is gone, at once or at the next start.
pub fn sign_out(data_dir: &Path) {
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(data_dir.join(REMOVE), b"");
    let _ = finish_removal(data_dir);
}

/// Deletes a signed-out profile that is still there.
pub fn finish_removal(data_dir: &Path) -> io::Result<()> {
    let marker = data_dir.join(REMOVE);
    if !marker.exists() {
        return Ok(());
    }
    remove_child(data_dir, PERSISTENT)?;
    std::fs::remove_file(marker)
}

/// Removes the first build's profile without reading it.
pub fn remove_old(data_dir: &Path) -> io::Result<()> {
    remove_child(data_dir, OLD)
}

/// Removes exactly `data_dir/name`, only if it is a real directory there.
fn remove_child(data_dir: &Path, name: &str) -> io::Result<()> {
    let path = data_dir.join(name);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    // A link or junction could point anywhere: leave it alone.
    if !meta.is_dir() || path.canonicalize()? != data_dir.canonicalize()?.join(name) {
        return Err(io::Error::other("not a plain directory of the app"));
    }
    remove_tree(&path)
}

/// Deletes a directory tree. Links inside are removed, never followed.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    std::fs::remove_dir_all(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ytm-signin-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_the_old_profile_is_removed_and_links_are_not_followed() {
        let root = scratch("old");
        let data = root.join("data");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(data.join("webview/EBWebView")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep"), "x").unwrap();
        std::fs::write(data.join("config.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&elsewhere, data.join("webview/link")).unwrap();
        remove_old(&data).unwrap();
        assert!(!data.join("webview").exists());
        assert!(data.join("config.json").exists() && elsewhere.join("keep").exists());

        std::os::unix::fs::symlink(&elsewhere, data.join("webview")).unwrap();
        assert!(remove_old(&data).is_err());
        assert!(elsewhere.join("keep").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
