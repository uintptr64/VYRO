//! The settings store: the one object the rest of the app talks to.
//!
//! Responsibilities, in the order they matter:
//!
//! 1. **Same file, same keys.** `<userData>/config.json`, the schema from §6.1. Loading
//!    an existing Electron file must produce the same values the original would
//!    (`document::Document::fill_missing_defaults`), and writing must keep every key the
//!    rewrite does not model.
//! 2. **Never overwrite what we did not write, unasked.** Before the rewrite writes to an
//!    existing file for the first time it copies it to `config.json.pre-rewrite.bak`;
//!    a file it cannot parse is copied aside and defaults are used, so a corrupt file is
//!    never silently destroyed.
//! 3. **Atomic, durable writes.** See `atomic`.
//! 4. **Change notification.** Every successful write publishes one
//!    [`StoreEvent::Changed`] with the exact per-key diffs, which is what the original's
//!    `onDidAnyChange` broadcast did — but without its habit of re-running every
//!    reconcile on every keystroke.
//! 5. **Concurrency.** The store is `Send + Sync`; writers of the file are serialised by
//!    their own mutex, so it can never interleave two partial writes. The document's
//!    mutex is never held during a write.
//! 6. **Slow disks.** After [`SettingsStore::write_in_background`] a change applies in
//!    memory at once and a writer thread saves it; [`SettingsStore::flush`] still
//!    writes before it returns.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::atomic;
use crate::document::{self, Document, KeyChange, LoadOutcome};
use crate::error::StoreError;
use crate::migrations;
use crate::paths::StorePaths;
use crate::schema;
use crate::secrets::Secrets;

/// The product version: the workspace Cargo version, the one source of the number.
pub const DEFAULT_APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Notifications published by the store.
#[derive(Debug, Clone, PartialEq)]
pub enum StoreEvent {
    /// One or more keys changed and were written.
    Changed {
        /// The exact keys that differ from the previous committed document.
        changes: Vec<KeyChange>,
        /// The whole document afterwards, as JSON, for subscribers that just want to
        /// re-read everything (the settings window did exactly that).
        state: Value,
    },
    /// The file could not be parsed and was backed up; defaults are in use.
    Corrupt {
        /// Where the unreadable file was copied.
        backup: PathBuf,
        /// Parser message.
        reason: String,
    },
}

/// A settings store.
///
/// Cloning is cheap: clones share one document and one subscriber list.
#[derive(Clone)]
pub struct SettingsStore {
    inner: Arc<Inner>,
}

struct Inner {
    paths: StorePaths,
    /// The document. Locked for every read and write; never held while a subscriber runs.
    state: Mutex<State>,
    /// Subscribers, in their own lock so that a callback may read or write the store.
    subscribers: Mutex<Subscribers>,
    secrets: Secrets,
    /// Corrupt/oversized file information from loading, when any.
    corrupt: Option<CorruptFile>,
    /// Set by [`SettingsStore::in_memory`]: nothing is ever written.
    memory_only: bool,
    /// Held for the whole of one write, so writes reach the disk in order.
    write: Mutex<()>,
    /// Wakes the writer thread; unset while writes happen on the caller.
    background: OnceLock<SyncSender<()>>,
    /// Stands in for the file write in tests.
    writer: OnceLock<Writer>,
}

/// Writes the settings file's text.
pub type Writer = Arc<dyn Fn(&Path, &[u8]) -> Result<(), StoreError> + Send + Sync>;

/// Longest wait before a failed background write is tried again.
const MAX_RETRY: Duration = Duration::from_secs(30);

/// A store subscriber callback.
pub type StoreListener = Arc<dyn Fn(&StoreEvent) + Send + Sync>;

/// Details of a corrupt (including oversized) settings file that was copied aside at
/// load time; the original file was left in place and defaults are in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorruptFile {
    /// Where the unreadable file was copied.
    pub backup: PathBuf,
    /// Why the file could not be loaded.
    pub reason: String,
}

#[derive(Default)]
struct Subscribers {
    next_id: usize,
    entries: Vec<(usize, StoreListener)>,
}

struct State {
    document: Document,
    /// Set once the pre-rewrite backup has been considered, so it happens only once per
    /// process and never overwrites an existing backup.
    backed_up: bool,
    /// Set after a failed write, so callers can retry without losing the edit.
    pending_write: bool,
    /// Counts edits, and which of them is on disk.
    generation: u64,
    written: u64,
}

impl std::fmt::Debug for SettingsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsStore")
            .field("config", &self.inner.paths.config_file())
            .field("subscribers", &self.subscriber_count())
            .field("dirty", &self.is_dirty())
            .finish()
    }
}

impl SettingsStore {
    /// Loads the settings from `paths`, creating nothing on disk yet.
    ///
    /// * A missing file yields defaults ([`LoadOutcome::Missing`]) and no write; the file
    ///   appears on the first real change.
    /// * A corrupt file is copied to `config.json.corrupt-<n>` and defaults are used, with
    ///   a [`StoreEvent::Corrupt`] notification.
    pub fn load(paths: StorePaths) -> Result<Self, StoreError> {
        Self::load_with_version(paths, DEFAULT_APP_VERSION)
    }

    /// Like [`SettingsStore::load`], with an explicit application version for
    /// `metadata.appVersion`.
    pub fn load_with_version(paths: StorePaths, app_version: &str) -> Result<Self, StoreError> {
        Self::load_internal(paths, app_version, false)
    }

    /// Like [`SettingsStore::load_with_version`], but the OS keyring probe is deferred
    /// until the first secret operation. Startup uses this to stay within the window
    /// mapping budget; the deferred startup thread resolves secrets before integrations
    /// enable.
    pub fn load_with_version_lazy_secrets(
        paths: StorePaths,
        app_version: &str,
    ) -> Result<Self, StoreError> {
        Self::load_internal(paths, app_version, true)
    }

    fn load_internal(
        paths: StorePaths,
        app_version: &str,
        lazy_secrets: bool,
    ) -> Result<Self, StoreError> {
        let loaded = document::load_document(&paths.config_file(), app_version)?;
        let secrets = if lazy_secrets {
            Secrets::discover_lazy(paths.secrets_file())
        } else {
            Secrets::discover(paths.secrets_file())
        };

        // A leftover temp file means a previous run died mid-write; the real file is
        // intact, so the temp file is simply removed.
        atomic::clean_stale_temp(&paths.config_file())?;

        let mut document = loaded.document;

        migrations::apply_premium_default(&mut document);
        migrations::drop_removed_settings(&mut document);

        let corrupt = match &loaded.outcome {
            LoadOutcome::Corrupt { backup, reason } => {
                Some(CorruptFile { backup: backup.clone(), reason: reason.clone() })
            }
            LoadOutcome::Missing | LoadOutcome::Loaded => None,
        };
        let store = Self {
            inner: Arc::new(Inner {
                paths,
                state: Mutex::new(State {
                    document,
                    backed_up: false,
                    pending_write: false,
                    generation: 0,
                    written: 0,
                }),
                subscribers: Mutex::new(Subscribers::default()),
                secrets,
                corrupt,
                memory_only: false,
                write: Mutex::new(()),
                background: OnceLock::new(),
                writer: OnceLock::new(),
            }),
        };

        if let Some(corrupt) = &store.inner.corrupt {
            store.publish(&StoreEvent::Corrupt {
                backup: corrupt.backup.clone(),
                reason: corrupt.reason.clone(),
            });
        }

        Ok(store)
    }

    /// Builds an in-memory store that never touches the disk. For tests and `--check`.
    pub fn in_memory(app_version: &str) -> Self {
        Self {
            inner: Arc::new(Inner {
                paths: StorePaths::from_user_data(std::env::temp_dir().join("vyro-memory-store")),
                state: Mutex::new(State {
                    document: Document::defaults(app_version),
                    backed_up: true,
                    pending_write: false,
                    generation: 0,
                    written: 0,
                }),
                subscribers: Mutex::new(Subscribers::default()),
                secrets: Secrets::in_memory(),
                corrupt: None,
                memory_only: true,
                write: Mutex::new(()),
                background: OnceLock::new(),
                writer: OnceLock::new(),
            }),
        }
    }

    /// Details of a corrupt/oversized config file copied aside at load time, if any.
    ///
    /// The original file is still in place and the store is using defaults; callers
    /// should tell the user where the backup is instead of silently discarding it.
    pub fn corrupt_file(&self) -> Option<&CorruptFile> {
        self.inner.corrupt.as_ref()
    }

    /// The resolved paths.
    pub fn paths(&self) -> &StorePaths {
        &self.inner.paths
    }

    /// The settings file.
    pub fn config_file(&self) -> PathBuf {
        self.inner.paths.config_file()
    }

    /// Secret storage.
    pub fn secrets(&self) -> &Secrets {
        &self.inner.secrets
    }

    /// Reads one dotted key.
    pub fn get(&self, key: &str) -> Option<Value> {
        self.lock().document.get(key).cloned()
    }

    /// Reads one dotted key, `None` for missing *and* `null`.
    pub fn get_non_null(&self, key: &str) -> Option<Value> {
        self.lock().document.get_non_null(key).cloned()
    }

    /// Typed readers for the common cases.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key)?.as_bool()
    }

    /// A number, accepting both integers and floats stored by hand.
    pub fn get_number(&self, key: &str) -> Option<i64> {
        let value = self.get(key)?;
        value.as_i64().or_else(|| value.as_f64().map(|number| number as i64))
    }

    /// A floating-point number (integers read as their value); `None` when
    /// missing or not a number.
    pub fn get_f64(&self, key: &str) -> Option<f64> {
        self.get(key)?.as_f64()
    }

    /// A string.
    pub fn get_string(&self, key: &str) -> Option<String> {
        Some(self.get(key)?.as_str()?.to_string())
    }

    /// Saves from a writer thread from now on. A change applies in memory and is
    /// published at once; the thread writes the newest document, so changes made
    /// during a write share the next one. `failed` hears of the first failure of a
    /// run of them; the thread keeps trying.
    pub fn write_in_background(&self, failed: impl Fn(&StoreError) + Send + 'static) {
        if self.inner.background.get().is_some() {
            return;
        }
        let (wake, woken) = mpsc::sync_channel::<()>(1);
        let weak = Arc::downgrade(&self.inner);
        let spawned =
            std::thread::Builder::new().name("ytm-store-write".to_string()).spawn(move || {
                let mut retry = None;
                loop {
                    let woke = match retry {
                        None => woken.recv().map_err(|_| RecvTimeoutError::Disconnected),
                        Some(delay) => woken.recv_timeout(delay),
                    };
                    if woke == Err(RecvTimeoutError::Disconnected) {
                        break;
                    }
                    let Some(inner) = weak.upgrade() else { break };
                    match (Self { inner }).write_now() {
                        Ok(()) => retry = None,
                        Err(error) => {
                            if retry.is_none() {
                                failed(&error);
                            }
                            let next = retry.map_or(Duration::from_secs(1), |d: Duration| d * 2);
                            retry = Some(next.min(MAX_RETRY));
                        }
                    }
                }
            });
        // Without the thread, writes stay on the caller.
        if spawned.is_ok() {
            let _ = self.inner.background.set(wake);
        }
    }

    /// Whether [`SettingsStore::write_in_background`] is in effect.
    pub fn writes_in_background(&self) -> bool {
        self.inner.background.get().is_some()
    }

    /// Replaces the file write (tests of slow and failing disks).
    #[doc(hidden)]
    pub fn set_writer(&self, writer: Writer) {
        let _ = self.inner.writer.set(writer);
    }

    /// Writes one key and saves.
    ///
    /// Unknown keys and invalid values are rejected before anything touches the disk. A
    /// write that fails to persist leaves the in-memory value in place and the store
    /// dirty, so the caller can retry ([`SettingsStore::flush`]).
    pub fn set(&self, key: &str, value: Value) -> Result<(), StoreError> {
        self.set_many(&[(key, value)])
    }

    /// Writes several keys and saves once, publishing one combined notification.
    ///
    /// All-or-nothing: if any key is rejected, none is written.
    pub fn set_many(&self, entries: &[(&str, Value)]) -> Result<(), StoreError> {
        let mut state = self.lock();
        let before = state.document.clone();
        for (key, value) in entries {
            if let Err(error) = state.document.set(key, value.clone()) {
                state.document = before;
                return Err(error);
            }
        }
        let changes = if self.inner.background.get().is_some() {
            // The file may lag behind: only what this call changed is news.
            state.document.diff_against(before.value())
        } else {
            state.document.changes()
        };
        if changes.is_empty() {
            return Ok(());
        }
        state.generation += 1;
        drop(state);
        self.persist_pending(changes)
    }

    /// Removes a key from the document (unknown keys too, for cleaning up).
    pub fn remove(&self, key: &str) -> Result<(), StoreError> {
        let mut state = self.lock();
        let before = state.document.value().clone();
        if !state.document.remove(key) {
            return Ok(());
        }
        let changes = if self.inner.background.get().is_some() {
            state.document.diff_against(&before)
        } else {
            state.document.changes()
        };
        state.generation += 1;
        drop(state);
        self.persist_pending(changes)
    }

    /// Copies settings from the old Electron v1 app into this store.
    ///
    /// The old file is only read. Imported keys are saved atomically and published as
    /// one [`StoreEvent::Changed`]. The caller owns the one-time marker and asks the
    /// user before calling this.
    pub fn apply_v1_import(
        &self,
        config: &crate::import_v1::V1Config,
    ) -> Result<crate::import_v1::ImportSummary, StoreError> {
        let mut state = self.lock();
        let mut document = state.document.clone();
        let summary = crate::import_v1::V1Import::new(self.inner.paths.clone())
            .apply(&mut document, config)?;
        let changes = document.changes();
        if changes.is_empty() {
            state.document = document;
            return Ok(summary);
        }
        state.document = document;
        state.generation += 1;
        drop(state);
        self.persist_pending(changes)?;
        Ok(summary)
    }

    /// Writes the document if it differs from what is on disk, before returning.
    pub fn flush(&self) -> Result<(), StoreError> {
        if self.inner.background.get().is_some() {
            return self.write_now();
        }
        let state = self.lock();
        if !state.document.is_dirty() && !state.pending_write {
            return Ok(());
        }
        let changes = state.document.changes();
        drop(state);
        self.persist_pending(changes)
    }

    /// Whether there are unsaved changes.
    pub fn is_dirty(&self) -> bool {
        let state = self.lock();
        state.document.is_dirty() || state.pending_write
    }

    /// A copy of the whole document, for broadcast and for the settings window.
    pub fn snapshot(&self) -> Value {
        self.lock().document.value().clone()
    }

    /// The keys that differ from the last successful write.
    pub fn pending_changes(&self) -> Vec<KeyChange> {
        self.lock().document.changes()
    }

    /// Re-reads the file, replacing the in-memory document.
    ///
    /// This is the replacement for the original's `watch: true` hot reload, but explicit:
    /// a file watcher lives in the app crate, where it can decide whether to prompt or to
    /// reload silently.
    pub fn reload(&self) -> Result<Vec<KeyChange>, StoreError> {
        // Not while a write is on its way: the file would be older than memory.
        let write = self.inner.write.lock().unwrap_or_else(PoisonError::into_inner);
        let loaded = document::load_document(&self.inner.paths.config_file(), DEFAULT_APP_VERSION)?;
        if let LoadOutcome::Corrupt { backup, reason } = &loaded.outcome {
            // Never replace live settings with defaults because an external edit made the
            // file unreadable; keep the in-memory document and let the caller warn.
            return Err(StoreError::Corrupt {
                path: self.inner.paths.config_file(),
                message: format!("{reason} (backup: {})", backup.display()),
            });
        }
        let mut state = self.lock();
        if state.generation != state.written {
            // Edits still to be saved are newer than anything read.
            return Ok(Vec::new());
        }
        let before = state.document.value().clone();
        let mut document = loaded.document;
        migrations::drop_removed_settings(&mut document);
        let changes = document.diff_against(&before);
        state.document = document;
        let after = state.document.value().clone();
        state.document.commit();
        drop(state);
        drop(write);
        if !changes.is_empty() {
            self.publish(&StoreEvent::Changed { changes: changes.clone(), state: after });
        }
        Ok(changes)
    }

    /// Copies an existing Electron settings file aside, before the first write.
    ///
    /// Returns the backup path when one was made. Doing this before the first write is
    /// what makes "the rewrite upgraded my settings and I want the old ones back"
    /// answerable.
    fn backup_before_overwrite(&self) -> Result<Option<PathBuf>, StoreError> {
        let path = self.inner.paths.config_file();
        if !path.exists() {
            return Ok(None);
        }
        let backup = self.inner.paths.pre_rewrite_backup();
        if !backup.exists() {
            atomic::copy_file_atomic(&path, &backup)?;
        }
        Ok(Some(backup))
    }

    /// Saves the newest document. The document is copied, then written with only
    /// the write lock held: reads and edits carry on meanwhile.
    fn write_now(&self) -> Result<(), StoreError> {
        let _write = self.inner.write.lock().unwrap_or_else(PoisonError::into_inner);
        let (text, value, generation, back_up) = {
            let mut state = self.lock();
            if !state.document.is_dirty() && !state.pending_write {
                state.written = state.generation;
                return Ok(());
            }
            (
                state.document.to_pretty_json(),
                state.document.value().clone(),
                state.generation,
                !state.backed_up,
            )
        };
        if !self.inner.memory_only {
            // A failed backup must not block the write: the settings the user just
            // changed matter more than the copy.
            if back_up && self.backup_before_overwrite().is_ok() {
                self.lock().backed_up = true;
            }
            let path = self.inner.paths.config_file();
            let written = match self.inner.writer.get() {
                Some(writer) => writer(&path, text.as_bytes()),
                None => atomic::write_atomic(&path, text.as_bytes()),
            };
            if let Err(error) = written {
                self.lock().pending_write = true;
                return Err(error);
            }
        }
        let mut state = self.lock();
        state.document.commit_written(value);
        state.written = generation;
        state.pending_write = false;
        Ok(())
    }

    /// Saves (or asks the writer thread to), then notifies subscribers.
    fn persist_pending(&self, changes: Vec<KeyChange>) -> Result<(), StoreError> {
        match self.inner.background.get() {
            // A full queue already holds a wake-up, which will see this edit.
            Some(wake) => {
                let _ = wake.try_send(());
            }
            None => self.write_now()?,
        }
        let state = self.snapshot();
        self.publish(&StoreEvent::Changed { changes, state });
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Change notification.
///
/// Subscribers live behind their own mutex inside the store, so a callback may read from
/// or write to the same store without deadlocking, and a panicking callback cannot take
/// the store down (it is contained and the remaining subscribers still run).
impl SettingsStore {
    /// Subscribes to change notifications.
    pub fn subscribe<F>(&self, callback: F) -> StoreSubscription
    where
        F: Fn(&StoreEvent) + Send + Sync + 'static,
    {
        let mut subscribers =
            self.inner.subscribers.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = subscribers.next_id;
        subscribers.next_id += 1;
        subscribers.entries.push((id, Arc::new(callback)));
        drop(subscribers);
        StoreSubscription { inner: Arc::clone(&self.inner), id }
    }

    /// Number of live subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.inner.subscribers.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).entries.len()
    }

    fn publish(&self, event: &StoreEvent) {
        let snapshot: Vec<StoreListener> = {
            let subscribers =
                self.inner.subscribers.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            subscribers.entries.iter().map(|(_, callback)| Arc::clone(callback)).collect()
        };
        for callback in snapshot {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(event)));
        }
    }
}

/// Handle for a store subscription; dropping it unsubscribes.
pub struct StoreSubscription {
    inner: Arc<Inner>,
    id: usize,
}

impl std::fmt::Debug for StoreSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreSubscription").field("id", &self.id).finish()
    }
}

impl StoreSubscription {
    /// Removes the subscription. Idempotent.
    pub fn unsubscribe(&self) {
        let mut subscribers =
            self.inner.subscribers.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        subscribers.entries.retain(|(id, _)| *id != self.id);
    }

    /// Whether this subscription is still delivering.
    pub fn is_active(&self) -> bool {
        self.inner
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .iter()
            .any(|(id, _)| *id == self.id)
    }
}

impl Drop for StoreSubscription {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

/// Re-exported so callers do not need to import `schema` for the common constants.
pub use schema::DEFAULT_URL;

/// Convenience for tests and the app: resolve paths from an explicit directory.
pub fn store_at(dir: impl AsRef<Path>, app_version: &str) -> Result<SettingsStore, StoreError> {
    SettingsStore::load_with_version(StorePaths::from_user_data(dir.as_ref()), app_version)
}
