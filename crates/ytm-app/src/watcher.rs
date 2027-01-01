//! External `config.json` watcher (F112).
//!
//! The settings window writes through `SettingsStore`; a user or script editing
//! `config.json` while the app runs is picked up here and reloaded through
//! `SettingsStore::reload`, which publishes the exact key diffs so integrations and
//! the UI reconcile. A small poll loop is used because the workspace has no file
//! notification dependency; it never wakes the UI unless the file actually changed.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use ytm_store::SettingsStore;

use crate::channel::UiChannel;
use ytm_ui::{Toast, UiEvent};

/// Poll interval for the config file metadata.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(250);

/// Watches a settings file and reloads it on external changes.
pub struct ConfigWatcher {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for ConfigWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigWatcher").field("running", &self.is_running()).finish()
    }
}

impl ConfigWatcher {
    /// Starts watching the store's config file.
    pub fn start(store: SettingsStore, channel: UiChannel, interval: Duration) -> Arc<Self> {
        let path = store.config_file();
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_stop = Arc::clone(&stop);
        let initial = fingerprint(&path);
        let handle = std::thread::Builder::new()
            .name("ytm-config-watch".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut last = initial;
                loop {
                    let (lock, cv) = &*thread_stop;
                    let guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if *guard {
                        break;
                    }
                    let (guard, _) = cv
                        .wait_timeout(guard, interval)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if *guard {
                        break;
                    }
                    drop(guard);
                    let current = fingerprint(&path);
                    if current != last {
                        last = current;
                        match store.reload() {
                            Ok(changes) if !changes.is_empty() => {
                                ytm_log::info!(
                                    "reloaded settings after external edit ({} key(s))",
                                    changes.len()
                                );
                                channel.wake();
                            }
                            Ok(_) => {}
                            Err(error) => {
                                ytm_log::warn!(
                                    "could not reload externally edited settings: {error}"
                                );
                                channel.push(UiEvent::Toast(Toast::error(
                                    "Couldn't reload settings after the file changed.".to_string(),
                                )));
                            }
                        }
                    }
                }
            })
            .ok();
        Arc::new(Self { stop, handle: Mutex::new(handle) })
    }

    /// Whether the watcher thread is still alive.
    pub fn is_running(&self) -> bool {
        self.handle.lock().map(|h| h.is_some()).unwrap_or(false)
    }

    /// Stops and joins the watcher thread.
    pub fn stop(&self) {
        {
            let (lock, cv) = &*self.stop;
            *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            cv.notify_all();
        }
        let handle = self.handle.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn fingerprint(path: &PathBuf) -> Option<(u64, Option<SystemTime>)> {
    fs::metadata(path).ok().map(|meta| (meta.len(), meta.modified().ok()))
}
