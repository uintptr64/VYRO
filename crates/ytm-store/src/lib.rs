//! `ytm-store` — settings and runtime state persistence for VYRO.
//!
//! The original kept everything in one `conf`-managed `config.json` inside Electron's
//! per-user data directory, wrote it atomically, watched it for external edits and stored
//! two secrets as `safeStorage` ciphertext. This crate reproduces that file and that
//! behaviour, with three explicit differences recorded in `docs/DECISIONS.md`:
//!
//! * secrets go to the OS keyring (encrypted file fallback behind an opt-in environment
//!   variable) instead of `safeStorage` blobs, because Electron's ciphertext cannot be
//!   decrypted outside Electron (`D-005`);
//! * a corrupt file is copied aside and defaults are used instead of the app failing to
//!   start (`D-002`);
//! * every write is atomic, fsynced and preceded (once) by a backup of the file the
//!   Electron app left behind (`D-001`).
//!
//! # Layout
//!
//! ```text
//! <userData>/config.json                      the settings document (same keys as before)
//! <userData>/config.json.pre-rewrite.bak      copy of the Electron file, made once
//! <userData>/config.json.corrupt-<n>          copy of an unparseable file
//! <userData>/config.json.safe-storage-backup  copy holding Electron-encrypted values
//! <userData>/secrets.json                     fallback secret storage (opt-in, mode 0600)
//! <userData>/.first-run                       marker for the one-time old-app import question
//! ```
//!
//! # Example
//!
//! ```
//! use serde_json::json;
//! use ytm_store::{SettingsStore, StorePaths};
//!
//! let dir = std::env::temp_dir().join(format!("ytm-store-doc-{}", std::process::id()));
//! let store = SettingsStore::load(StorePaths::from_user_data(&dir)).unwrap();
//! store.set("appearance.zoom", json!(110)).unwrap();
//! assert_eq!(store.get_number("appearance.zoom"), Some(110));
//! assert!(store.get_bool("playback.continueWhereYouLeftOff").unwrap());
//! # let _ = std::fs::remove_dir_all(&dir);
//! ```

// `unicase` without `unsafe`: the only unsafe in this crate is `std::env::set_var` in two
// tests, which edition 2024 made unsafe because of concurrent reads. Deny rather than
// forbid so those two call sites can carry a scoped, commented allowance.
#![deny(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod atomic;
pub mod document;
pub mod error;
pub mod import_v1;
pub mod migrations;
pub mod paths;
pub mod schema;
pub mod secrets;
pub mod store;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows_acl;

#[cfg(test)]
pub(crate) mod testing;

pub use document::{Document, KeyChange, LoadOutcome, Loaded};
pub use error::StoreError;
pub use import_v1::{ImportSummary, V1Config, V1Import};
pub use paths::{CONFIG_FILE, PRODUCT_DIR, StorePaths};
pub use schema::{KEYS, KeySpec, Kind};
pub use secrets::{KeyringBackend, MemoryKeyring, SecretBackend, SecretCapability, Secrets};
pub use store::{
    CorruptFile, DEFAULT_APP_VERSION, DEFAULT_URL, SettingsStore, StoreEvent, StoreSubscription,
    store_at,
};
