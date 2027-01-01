//! Where the log file lives.
//!
//! The original never overrode `electron-log`'s defaults, so the file landed in the platform's
//! per-user log directory under `main.log` (spec §24, marked `[UNCLEAR]` because the value comes
//! from a dependency). The rewrite resolves the same three places explicitly, so the location is
//! visible in code rather than in a dependency's documentation, and so it can be overridden for
//! tests and for a portable build:
//!
//! | platform | directory |
//! | --- | --- |
//! | Windows | `%APPDATA%\vyro\logs` |
//! | macOS | `~/Library/Logs/vyro` |
//! | Linux | `$XDG_STATE_HOME/vyro/log`, else `~/.local/state/vyro/log` |
//!
//! Linux deliberately uses `XDG_STATE_HOME` (the XDG base-directory spec's home for logs and
//! other state) instead of `~/.config/<product>/logs`: a log is not configuration, and XDG says
//! so. The product directory names match the original (`PRODUCT_DIR` in `ytm-store`, and
//! `productName` in `package.json`) so a support engineer finds both trees in the same place.

use std::path::{Path, PathBuf};

/// The file name inside the log directory, as `electron-log` used.
pub const LOG_FILE: &str = "main.log";

/// Environment variable that overrides the directory entirely (tests, portable builds).
pub const LOG_DIR_ENV: &str = "YTMD_LOG_DIR";

/// Directory name used on Linux, from the single application identity.
pub const LINUX_PRODUCT_DIR: &str = ytm_core::identity::PRODUCT_DIR;

/// Directory name used on Windows and macOS, from the single application identity.
pub const BUNDLE_PRODUCT_NAME: &str = ytm_core::identity::PRODUCT_DIR;

/// The resolved location of the log file and its rotated siblings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPaths {
    directory: PathBuf,
}

impl LogPaths {
    /// Builds paths for an explicit directory (tests, portable builds).
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self { directory: directory.into() }
    }

    /// Builds the platform defaults, honouring [`LOG_DIR_ENV`] first.
    ///
    /// Returns `None` only when the platform has no home directory and no override is set,
    /// which means the app cannot log to a file at all; the logger then falls back to the
    /// console sink and reports [`crate::LogError::NoDirectory`].
    pub fn discover() -> Option<Self> {
        if let Some(dir) = std::env::var_os(LOG_DIR_ENV).filter(|value| !value.is_empty()) {
            return Some(Self::new(PathBuf::from(dir)));
        }
        platform_default_dir().map(Self::new)
    }

    /// The directory holding the log files.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// `<directory>/main.log`, the file that is being written.
    pub fn log_file(&self) -> PathBuf {
        self.directory.join(LOG_FILE)
    }

    /// `<directory>/main.<n>.log`, a rotated file.
    pub fn rotated_file(&self, index: u32) -> PathBuf {
        self.directory.join(format!("main.{index}.log"))
    }

    /// Every file this rotation can produce, oldest index last.
    pub fn files(&self, keep: u32) -> Vec<PathBuf> {
        let mut files = vec![self.log_file()];
        files.extend((1..=keep.max(1)).map(|index| self.rotated_file(index)));
        files
    }
}

/// The per-platform default directory, from the single application identity.
fn platform_default_dir() -> Option<PathBuf> {
    ytm_core::identity::log_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_match_electron_log() {
        let paths = LogPaths::new("/tmp/logs");
        assert_eq!(paths.log_file(), PathBuf::from("/tmp/logs/main.log"));
        assert_eq!(paths.rotated_file(1), PathBuf::from("/tmp/logs/main.1.log"));
        assert_eq!(
            paths.files(2),
            vec![
                PathBuf::from("/tmp/logs/main.log"),
                PathBuf::from("/tmp/logs/main.1.log"),
                PathBuf::from("/tmp/logs/main.2.log"),
            ]
        );
    }

    #[test]
    fn a_rotation_of_zero_still_names_one_rotated_file() {
        let paths = LogPaths::new("/tmp/logs");
        assert_eq!(paths.files(0).len(), 2);
    }
}
