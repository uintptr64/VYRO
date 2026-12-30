//! Atomic file writes.
//!
//! A settings file that is half written after a power cut is a support ticket; a
//! settings file that still has yesterday's content is a non-event. Every write in this
//! crate therefore goes: create a temporary file *in the destination directory*, write,
//! `fsync`, `rename` over the target, `fsync` the directory. On Windows the rename is
//! replace-existing, which is atomic there too as long as the destination is not open
//! for writing by someone else.
//!
//! The temporary file is removed if anything fails, so a failed write leaves no litter
//! and never removes the previous content. Reading a file that is being replaced by
//! another process always sees either the old or the new content, never a mix.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::StoreError;

/// Suffix of the temporary file used during a write.
///
/// Fixed rather than random so an interrupted write can be found and removed at the
/// next startup (`clean_stale_temp`), which is the "interrupted write" recovery path.
pub const TEMP_SUFFIX: &str = ".vyro-tmp";

/// Path of the temporary file used when writing `path`.
pub fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    name.push(TEMP_SUFFIX);
    path.with_file_name(name)
}

/// Removes a leftover temporary file, if any. Returns whether one was removed.
///
/// Called before the first write and at startup: a temp file can only be left behind by
/// a process that died between creating it and renaming it.
pub fn clean_stale_temp(path: &Path) -> Result<bool, StoreError> {
    let temp = temp_path(path);
    match fs::remove_file(&temp) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StoreError::io(temp, error)),
    }
}

/// Writes `bytes` to `path` atomically, creating parent directories as needed.
///
/// Keeps the permissions of an existing file (so a user who `chmod 600`'d their
/// settings keeps that), and creates new files with the platform default.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    write_atomic_with_mode(path, bytes, None)
}

/// Like [`write_atomic`], but forces a Unix mode on the temporary file *before* any bytes
/// are written, so a secret never exists on disk with looser permissions even briefly.
pub fn write_atomic_with_mode(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> Result<(), StoreError> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|error| StoreError::io(parent, error))?;

    let permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    let temp = temp_path(path);

    let result = (|| -> Result<(), StoreError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
            .map_err(|error| StoreError::io(&temp, error))?;
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(|error| StoreError::io(&temp, error))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        #[cfg(target_os = "windows")]
        if mode.is_some() {
            // Restrict the temp file before any secret bytes are written; the ACL moves
            // with the file across the atomic rename.
            crate::windows_acl::restrict_owner_only(&temp)?;
        }
        if mode.is_none()
            && let Some(permissions) = permissions.clone()
        {
            // Best effort: a filesystem that cannot represent these permissions is not
            // a reason to refuse the write.
            let _ = file.set_permissions(permissions);
        }
        file.write_all(bytes).map_err(|error| StoreError::io(&temp, error))?;
        file.flush().map_err(|error| StoreError::io(&temp, error))?;
        // The fsync is what makes the rename meaningful: without it the rename can
        // reach the disk before the data does.
        file.sync_all().map_err(|error| StoreError::io(&temp, error))?;
        drop(file);
        replace_file(&temp, path).map_err(|error| StoreError::io(path, error))?;
        sync_directory(parent);
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Copies `from` to `to` atomically (used for backups, so a backup cannot be partial).
///
/// Streams the source so a large corrupt settings file cannot force a full-size
/// allocation in memory just to preserve it.
pub fn copy_file_atomic(from: &Path, to: &Path) -> Result<(), StoreError> {
    let parent = to.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|error| StoreError::io(parent, error))?;
    let source = File::open(from).map_err(|error| StoreError::io(from, error))?;
    let permissions =
        fs::metadata(to).or_else(|_| source.metadata()).ok().map(|meta| meta.permissions());
    let temp = temp_path(to);
    let result = (|| -> Result<(), StoreError> {
        let mut output = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
            .map_err(|error| StoreError::io(&temp, error))?;
        if let Some(permissions) = permissions.clone() {
            let _ = output.set_permissions(permissions);
        }
        let mut input = source;
        io::copy(&mut input, &mut output).map_err(|error| StoreError::io(from, error))?;
        output.flush().map_err(|error| StoreError::io(&temp, error))?;
        output.sync_all().map_err(|error| StoreError::io(&temp, error))?;
        drop(output);
        replace_file(&temp, to).map_err(|error| StoreError::io(to, error))?;
        sync_directory(parent);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Renames `temp` over `target`, replacing it.
#[cfg(not(target_os = "windows"))]
fn replace_file(temp: &Path, target: &Path) -> io::Result<()> {
    fs::rename(temp, target)
}

/// Renames `temp` over `target`, replacing it.
///
/// `std::fs::rename` already replaces on Windows for files (it uses
/// `MoveFileEx` with `MOVEFILE_REPLACE_EXISTING`), but reading and retrying makes the
/// behaviour explicit and covers the case where a virus scanner briefly holds the
/// destination open.
#[cfg(target_os = "windows")]
fn replace_file(temp: &Path, target: &Path) -> io::Result<()> {
    let mut last = None;
    for _ in 0..5 {
        match fs::rename(temp, target) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                last = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("could not replace file")))
}

/// fsyncs a directory so a completed rename survives a power cut.
///
/// Not all platforms let a directory be opened; failure is ignored on purpose, since the
/// data itself is already durable.
fn sync_directory(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(handle) = File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vyro-atomic-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_create_and_replace() {
        let dir = temp_dir("write");
        let path = dir.join("config.json");
        write_atomic(&path, b"{\"a\":1}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}");
        write_atomic(&path, b"{\"a\":2}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":2}");
        assert!(!temp_path(&path).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writes_create_missing_parent_directories() {
        let dir = temp_dir("parents");
        let path = dir.join("a").join("b").join("config.json");
        write_atomic(&path, b"{}").unwrap();
        assert!(path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stale_temp_file_is_cleaned_up_and_never_read_as_content() {
        let dir = temp_dir("stale");
        let path = dir.join("config.json");
        write_atomic(&path, b"{\"good\":true}").unwrap();
        // Simulate a process that died after creating the temp file.
        fs::write(temp_path(&path), b"{\"half\":").unwrap();
        assert!(clean_stale_temp(&path).unwrap());
        assert!(!clean_stale_temp(&path).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"good\":true}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn existing_permissions_are_kept() {
        let dir = temp_dir("perms");
        let path = dir.join("config.json");
        write_atomic(&path, b"{}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            write_atomic(&path, b"{\"x\":1}").unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_write_leaves_the_previous_content_and_no_temp_file() {
        let dir = temp_dir("failed");
        let path = dir.join("config.json");
        write_atomic(&path, b"{\"keep\":1}").unwrap();
        // Make the directory read-only so creating the temp file fails.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
            let error = write_atomic(&path, b"{\"new\":2}");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(error.is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "{\"keep\":1}");
            assert!(!temp_path(&path).exists());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_file_atomic_does_not_touch_the_source() {
        let dir = temp_dir("copy");
        let from = dir.join("config.json");
        let to = dir.join("config.json.bak");
        fs::write(&from, b"original").unwrap();
        copy_file_atomic(&from, &to).unwrap();
        assert_eq!(fs::read_to_string(&to).unwrap(), "original");
        assert_eq!(fs::read_to_string(&from).unwrap(), "original");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn temp_path_stays_in_the_same_directory() {
        let path = Path::new("/a/b/config.json");
        let temp = temp_path(path);
        assert_eq!(temp.parent(), path.parent());
        assert!(temp.to_string_lossy().ends_with(TEMP_SUFFIX));
    }
}
