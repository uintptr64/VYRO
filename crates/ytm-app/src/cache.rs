//! Bounded, fail-open home-page snapshot for the first frame.
//!
//! The real cache lives in `ytm_api::cache` (versioned envelope, account-keyed
//! SHA-256, atomic write, 4 MiB cap). This module only fixes the app's file name.

pub use ytm_api::cache::{
    CACHE_VERSION, CacheError, HomeCache, MAX_CACHE_BYTES, MAX_CACHE_BYTES as MAX_SNAPSHOT_BYTES,
};

/// File name under the user-data directory.
pub const CACHE_FILE: &str = "home-cache.json";
