//! Cached secret-store facts for the settings view.
//!
//! The settings view renders on the UI thread and must never touch the OS keyring
//! (Windows Credential Manager) there. A background thread reads the values the view
//! needs once, caches them, and refreshes them after changes. The UI only reads the
//! cached snapshot; while the first load is in flight it sees safe defaults.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ytm_companion::load_tokens;
use ytm_store::SettingsStore;

use crate::channel::UiChannel;
use crate::runner::TaskRunner;

/// One authorized companion application in the cached status (without token hashes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionToken {
    /// Client application id.
    pub app_id: String,
    /// Client application name.
    pub app_name: String,
    /// Client application version.
    pub app_version: String,
}

/// The cached secret-store facts shown by the settings view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretStatus {
    /// Whether safe secret storage is available.
    pub safe_storage_available: bool,
    /// Authorized companion applications.
    pub companion_tokens: Vec<CompanionToken>,
}

#[derive(Default)]
struct CacheState {
    snapshot: SecretStatus,
    version: u64,
    in_flight: bool,
    pending: bool,
}

struct CacheInner {
    store: SettingsStore,
    channel: UiChannel,
    runner: Arc<dyn TaskRunner>,
    state: Mutex<CacheState>,
}

/// A coalescing background cache of the secret-store facts used by the settings view.
#[derive(Clone)]
pub struct SecretStatusCache {
    inner: Arc<CacheInner>,
}

impl std::fmt::Debug for SecretStatusCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.inner.state.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("SecretStatusCache")
            .field("loaded", &(state.version > 0))
            .field("version", &state.version)
            .field("in_flight", &state.in_flight)
            .field("pending", &state.pending)
            .finish()
    }
}

impl SecretStatusCache {
    /// Creates an empty cache (safe defaults) bound to the store, UI channel and task
    /// runner used for background reads.
    pub fn new(store: SettingsStore, channel: UiChannel, runner: Arc<dyn TaskRunner>) -> Self {
        Self {
            inner: Arc::new(CacheInner {
                store,
                channel,
                runner,
                state: Mutex::new(CacheState::default()),
            }),
        }
    }

    /// The last loaded snapshot, or safe defaults before the first load completes.
    pub fn snapshot(&self) -> SecretStatus {
        self.inner.state.lock().unwrap_or_else(PoisonError::into_inner).snapshot.clone()
    }

    /// Monotonic counter bumped after every completed load.
    pub fn version(&self) -> u64 {
        self.inner.state.lock().unwrap_or_else(PoisonError::into_inner).version
    }

    /// Requests a background refresh. Concurrent requests while a load is running are
    /// coalesced into one follow-up load.
    pub fn refresh(&self) {
        let spawn = {
            let mut state = self.inner.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.in_flight {
                state.pending = true;
                false
            } else {
                state.in_flight = true;
                true
            }
        };
        if spawn {
            let this = self.clone();
            self.inner.runner.spawn("ytm-secret-status", Box::new(move || this.run()));
        }
    }

    fn run(&self) {
        loop {
            let snapshot = self.load();
            let again = {
                let mut state = self.inner.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.snapshot = snapshot;
                state.version = state.version.wrapping_add(1);
                if state.pending {
                    state.pending = false;
                    true
                } else {
                    state.in_flight = false;
                    false
                }
            };
            self.inner.channel.wake();
            if !again {
                break;
            }
        }
    }

    fn load(&self) -> SecretStatus {
        // Never hold the cache lock across a secret-store call.
        let safe_storage_available = self.inner.store.secrets().is_available();
        let companion_tokens = load_tokens(self.inner.store.secrets())
            .into_iter()
            .map(|token| CompanionToken {
                app_id: token.app_id,
                app_name: token.app_name,
                app_version: token.app_version,
            })
            .collect();
        SecretStatus { safe_storage_available, companion_tokens }
    }

    /// The `(app_id, token id)` pairs currently stored, used to detect a newly created
    /// companion token off the UI thread.
    pub(crate) fn companion_token_ids(&self) -> Vec<(String, String)> {
        load_tokens(self.inner.store.secrets())
            .into_iter()
            .map(|token| (token.app_id, token.id))
            .collect()
    }

    /// Refreshes once the companion server has written the newly approved token.
    ///
    /// The server creates the token after `Authorizer::authorize` returns `true`, so a
    /// background watcher waits for the token list to change before reloading the cache.
    pub(crate) fn refresh_after_companion_approval(
        &self,
        app_id: String,
        baseline: Vec<(String, String)>,
    ) {
        let this = self.clone();
        self.inner.runner.spawn(
            "ytm-secret-token-watch",
            Box::new(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let current = this.companion_token_ids();
                    let changed = current.iter().any(|(id, token_id)| {
                        id == &app_id
                            && !baseline.iter().any(|(base_id, base_token)| {
                                base_id == id && base_token == token_id
                            })
                    });
                    if changed || Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                this.refresh();
            }),
        );
    }
}
