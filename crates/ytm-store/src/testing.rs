//! Test-only helpers: a serialised environment lock and a throwaway settings directory.
//!
//! Only some helpers are used by this crate's unit tests; the rest are for the
//! integration tests and for dependent crates.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Serialises tests that mutate process-wide environment variables.
///
/// `std::env::set_var` is unsafe in edition 2024 because another thread could read the
/// variable concurrently; holding this lock in every test that does so makes those reads
/// sequential by construction.
pub fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A temporary directory that removes itself.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Creates `<temp>/vyro-<name>-<pid>` (removing any leftover from an earlier run).
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("vyro-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    /// The directory path.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
