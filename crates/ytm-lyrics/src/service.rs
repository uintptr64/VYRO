//! The controller the app talks to: one fetch at a time, cancellation on track change, a
//! bounded cache and events for whatever renders the lyrics.
//!
//! The original's lyrics code was a set of globals in the page script: a `currentLyricBrowseId`,
//! a `currentTimedLyrics`, and a fetch that was restarted whenever the browse id in the player
//! store changed. Two clicks on different tracks left two requests in flight, and the slower
//! one could overwrite the newer song's lyrics — a race the original had no defence against
//! because `fetch` has no cancellation.
//!
//! [`LyricsService`] makes that race impossible by construction:
//!
//! * every [`LyricsService::request`] takes a **generation** number and cancels the previous
//!   request's [`CancelToken`];
//! * a result is published (current document, cache, event) **only if its generation is still
//!   the current one** — a request that finishes late, even one that finished successfully, is
//!   dropped;
//! * a track change therefore needs one call (`request(new_id)`), and the UI sees exactly one
//!   outcome per generation: [`LyricsEvent::Loaded`], [`LyricsEvent::Failed`] or
//!   [`LyricsEvent::Cancelled`].
//!
//! Fetches run on a short-lived OS thread per request (one thread, at most one live fetch
//! because the previous one is cancelled). There is no async runtime in this workspace and a
//! lyrics fetch is a single blocking HTTP request every few minutes, which is exactly the case
//! a thread is for. [`LyricsService::wait_idle`] exists so tests (and a shutdown path) can
//! join the work without sleeping.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::cache::{CacheLimits, CacheLookup, LyricsCache};
use crate::fetch::{CancelToken, LyricsClient, LyricsConfig, LyricsError};
use crate::model::Lyrics;

/// What happened to one lyrics request.
#[derive(Debug)]
pub enum LyricsEvent {
    /// The request finished. `lyrics` is `None` when the track has no lyrics.
    Loaded {
        /// The request generation that produced this event.
        generation: u64,
        /// The browse id that was requested.
        browse_id: String,
        /// The document, or `None` for "no lyrics".
        lyrics: Option<Lyrics>,
        /// Whether the answer came from the cache (no network request was made).
        from_cache: bool,
    },
    /// The request failed.
    Failed {
        /// The request generation.
        generation: u64,
        /// The browse id that was requested.
        browse_id: String,
        /// Why it failed.
        error: LyricsError,
    },
    /// The request was cancelled before it could publish a result.
    Cancelled {
        /// The request generation.
        generation: u64,
        /// The browse id whose fetch was cancelled.
        browse_id: String,
    },
}

impl LyricsEvent {
    /// The generation this event belongs to.
    pub const fn generation(&self) -> u64 {
        match self {
            LyricsEvent::Loaded { generation, .. }
            | LyricsEvent::Failed { generation, .. }
            | LyricsEvent::Cancelled { generation, .. } => *generation,
        }
    }

    /// The browse id this event belongs to.
    pub fn browse_id(&self) -> &str {
        match self {
            LyricsEvent::Loaded { browse_id, .. }
            | LyricsEvent::Failed { browse_id, .. }
            | LyricsEvent::Cancelled { browse_id, .. } => browse_id,
        }
    }
}

/// A listener registered with [`LyricsService::subscribe`].
pub struct LyricsSubscription {
    service: LyricsService,
    id: u64,
}

impl LyricsSubscription {
    /// Removes the listener. Idempotent.
    pub fn unsubscribe(self) {
        self.service.inner.unsubscribe(self.id);
    }
}

impl Drop for LyricsSubscription {
    fn drop(&mut self) {
        self.service.inner.unsubscribe(self.id);
    }
}

/// The lyrics service: cache, cancellation and delivery.
#[derive(Clone)]
pub struct LyricsService {
    inner: Arc<Inner>,
}

type Listener = Arc<dyn Fn(&LyricsEvent) + Send + Sync>;

struct Inner {
    client: LyricsClient,
    cache: LyricsCache,
    origin: Instant,
    generation: AtomicU64,
    current_browse_id: Mutex<Option<String>>,
    current: Mutex<Option<Lyrics>>,
    token: Mutex<Option<CancelToken>>,
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_listener_id: AtomicU64,
    /// Number of worker threads still running, and a condvar to wait for zero.
    in_flight: Mutex<usize>,
    idle: Condvar,
}

impl std::fmt::Debug for LyricsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LyricsService")
            .field("generation", &self.inner.generation.load(Ordering::SeqCst))
            .field("cache", &self.inner.cache.len())
            .finish_non_exhaustive()
    }
}

impl Inner {
    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    fn emit(&self, event: &LyricsEvent) {
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .map(|listeners| listeners.iter().map(|(_, callback)| Arc::clone(callback)).collect())
            .unwrap_or_default();
        for listener in listeners {
            // A panicking listener must not take down the worker thread that delivered the
            // event; the same isolation rule the event bus uses.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(event)));
        }
    }

    fn unsubscribe(&self, id: u64) {
        if let Ok(mut listeners) = self.listeners.lock() {
            listeners.retain(|(listener_id, _)| *listener_id != id);
        }
    }

    fn finish_work(&self) {
        if let Ok(mut in_flight) = self.in_flight.lock() {
            *in_flight = in_flight.saturating_sub(1);
            if *in_flight == 0 {
                self.idle.notify_all();
            }
        }
    }
}

impl LyricsService {
    /// Builds a service with the default cache limits.
    pub fn new(config: LyricsConfig) -> Result<Self, LyricsError> {
        Self::with_limits(config, CacheLimits::default())
    }

    /// Builds a service with explicit cache limits.
    pub fn with_limits(config: LyricsConfig, limits: CacheLimits) -> Result<Self, LyricsError> {
        let client = LyricsClient::new(config)?;
        Ok(Self {
            inner: Arc::new(Inner {
                client,
                cache: LyricsCache::with_limits(limits),
                origin: Instant::now(),
                generation: AtomicU64::new(0),
                current_browse_id: Mutex::new(None),
                current: Mutex::new(None),
                token: Mutex::new(None),
                listeners: Mutex::new(Vec::new()),
                next_listener_id: AtomicU64::new(1),
                in_flight: Mutex::new(0),
                idle: Condvar::new(),
            }),
        })
    }

    /// The HTTP client configuration.
    pub fn client(&self) -> &LyricsClient {
        &self.inner.client
    }

    /// Fetches synchronously, bypassing the cache and the generation logic.
    ///
    /// `Ok(None)` means the track has no lyrics. Useful for a one-off check or a script; the UI
    /// should use [`LyricsService::request`].
    pub fn fetch_direct(&self, browse_id: &str) -> Result<Option<Lyrics>, LyricsError> {
        self.inner.client.fetch(browse_id, &CancelToken::never())
    }

    /// Requests lyrics for `browse_id`, cancelling any request already in flight.
    ///
    /// Returns the new generation. Exactly one event for this generation follows: `Loaded`
    /// (possibly immediately, from the cache), `Failed`, or `Cancelled` if a later request
    /// supersedes this one. Equal browse ids while a request is in flight are *not* restarted:
    /// the in-flight request's generation is returned and its event carries the answer.
    pub fn request(&self, browse_id: &str) -> u64 {
        let now_ms = self.inner.now_ms();

        // A cache hit is synchronous: no thread, no socket.
        match self.inner.cache.get(browse_id, now_ms) {
            CacheLookup::Hit(lyrics) => {
                let generation = self.new_generation(browse_id, Some(lyrics.clone()), true);
                self.inner.emit(&LyricsEvent::Loaded {
                    generation,
                    browse_id: browse_id.to_owned(),
                    lyrics: Some(lyrics),
                    from_cache: true,
                });
                return generation;
            }
            CacheLookup::KnownEmpty => {
                let generation = self.new_generation(browse_id, None, true);
                self.inner.emit(&LyricsEvent::Loaded {
                    generation,
                    browse_id: browse_id.to_owned(),
                    lyrics: None,
                    from_cache: true,
                });
                return generation;
            }
            CacheLookup::Miss => {}
        }

        let token = CancelToken::new();
        let generation = {
            let previous = {
                let mut token_slot = self.lock_token();
                token_slot.replace(token.clone())
            };
            if let Some(previous) = previous {
                previous.cancel();
            }
            let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
            *self.lock_current() = None;
            *self.lock_current_browse_id() = Some(browse_id.to_owned());
            generation
        };

        let inner = Arc::clone(&self.inner);
        let browse_id_owned = browse_id.to_owned();
        if let Ok(mut in_flight) = self.inner.in_flight.lock() {
            *in_flight += 1;
        }
        let spawn = std::thread::Builder::new().name("ytm-lyrics".to_owned()).spawn({
            let inner = Arc::clone(&inner);
            let token = token.clone();
            let browse_id = browse_id_owned.clone();
            move || {
                let outcome = inner.client.fetch(&browse_id, &token);
                let is_current =
                    inner.generation.load(Ordering::SeqCst) == generation && !token.is_cancelled();
                match outcome {
                    Ok(lyrics) if is_current => {
                        inner.cache.insert(&browse_id, lyrics.clone(), inner.now_ms());
                        *inner.current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            lyrics.clone();
                        inner.emit(&LyricsEvent::Loaded {
                            generation,
                            browse_id: browse_id.clone(),
                            lyrics,
                            from_cache: false,
                        });
                    }
                    Ok(_) => {
                        // Finished after being superseded or cancelled: drop it.
                        inner.emit(&LyricsEvent::Cancelled {
                            generation,
                            browse_id: browse_id.clone(),
                        });
                    }
                    Err(LyricsError::Cancelled) => {
                        inner.emit(&LyricsEvent::Cancelled {
                            generation,
                            browse_id: browse_id.clone(),
                        });
                    }
                    Err(error) if is_current => {
                        inner.emit(&LyricsEvent::Failed {
                            generation,
                            browse_id: browse_id.clone(),
                            error,
                        });
                    }
                    Err(_) => {
                        inner.emit(&LyricsEvent::Cancelled {
                            generation,
                            browse_id: browse_id.clone(),
                        });
                    }
                }
                inner.finish_work();
            }
        });
        if spawn.is_err() {
            // A thread could not be created (resource exhaustion). Report it as a failure on
            // the calling thread rather than pretending a request is in flight forever.
            self.inner.finish_work();
            self.inner.emit(&LyricsEvent::Failed {
                generation,
                browse_id: browse_id_owned,
                error: LyricsError::Http("cannot spawn the lyrics worker thread".to_owned()),
            });
        }
        generation
    }

    /// Cancels the request in flight, if any, and forgets the current lyrics.
    ///
    /// The cancelled request's generation emits [`LyricsEvent::Cancelled`].
    pub fn cancel(&self) {
        if let Some(previous) = self.lock_token().take() {
            previous.cancel();
        }
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        *self.lock_current() = None;
        *self.lock_current_browse_id() = None;
    }

    /// The lyrics currently shown (the newest non-cancelled, successful answer).
    pub fn current(&self) -> Option<Lyrics> {
        self.lock_current().clone()
    }

    /// The browse id of the current lyrics (or of the request in flight).
    pub fn current_browse_id(&self) -> Option<String> {
        self.lock_current_browse_id().clone()
    }

    /// Registers a listener for every event.
    pub fn subscribe<F: Fn(&LyricsEvent) + Send + Sync + 'static>(
        &self,
        callback: F,
    ) -> LyricsSubscription {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut listeners) = self.inner.listeners.lock() {
            listeners.push((id, Arc::new(callback)));
        }
        LyricsSubscription { service: self.clone(), id }
    }

    /// How many listeners are registered.
    pub fn listener_count(&self) -> usize {
        self.inner.listeners.lock().map(|listeners| listeners.len()).unwrap_or(0)
    }

    /// The generation of the newest request.
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    /// Blocks until no fetch is running, or the timeout passes. Returns `true` if idle.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut in_flight =
            self.inner.in_flight.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *in_flight > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, result) = self
                .inner
                .idle
                .wait_timeout(in_flight, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            in_flight = guard;
            if result.timed_out() && *in_flight > 0 {
                return false;
            }
        }
        true
    }

    /// How many entries are in the cache.
    pub fn cache_len(&self) -> usize {
        self.inner.cache.len()
    }

    /// Empties the cache.
    pub fn clear_cache(&self) {
        self.inner.cache.clear();
    }

    /// `(cache hits, cache misses)`.
    pub fn cache_counters(&self) -> (u64, u64) {
        self.inner.cache.counters()
    }

    fn new_generation(&self, browse_id: &str, lyrics: Option<Lyrics>, _from_cache: bool) -> u64 {
        if let Some(previous) = self.lock_token().take() {
            previous.cancel();
        }
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self.lock_current() = lyrics;
        *self.lock_current_browse_id() = Some(browse_id.to_owned());
        generation
    }

    fn lock_token(&self) -> std::sync::MutexGuard<'_, Option<CancelToken>> {
        self.inner.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_current(&self) -> std::sync::MutexGuard<'_, Option<Lyrics>> {
        self.inner.current.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_current_browse_id(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.inner.current_browse_id.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
