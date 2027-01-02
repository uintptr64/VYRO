//! The persisted runtime state and its 30 s debounced write (spec §8, F115–F117, D-010).
//!
//! The original `StateManager` kept `StoreSchema["state"]` in memory, applied a partial update,
//! marked itself stale and started (or restarted) a 30 s `setTimeout` that wrote the `state`
//! object into `config.json`. Every 512th update wrote immediately instead. On quit,
//! `powerMonitor:shutdown` and the crash callback it wrote immediately; after a crash a
//! `panic()` latch made every later write a no-op.
//!
//! This crate keeps the observable rules and makes the latch honest (`D-010`):
//!
//! * **Debounce 30 s** — each accepted update pushes the deadline forward; the write happens
//!   when [`StateStore::flush_if_due`] is called at or after the deadline. The store never
//!   owns a thread: the app already has a loop (a winit event loop, a Tauri runtime, a tick),
//!   and a background thread that writes `config.json` behind the settings store's back is a
//!   second writer. `flush_if_due` is one atomic load when nothing is pending.
//! * **512 updates** — a burst of updates writes immediately and resets the counter, which is
//!   what stops a long session from losing an hour of window moves.
//! * **Force write** — [`StateStore::flush`] writes now, cancelling the deadline.
//! * **Crash latch** — [`StateStore::block_writes`] is set by the app's crash path (it is the
//!   `StateManager.panic()` callback of F345). Unlike the original it has an un-set:
//!   [`clear_blocked`](StateStore::clear_blocked) for a recovery path that has read the last
//!   good state and wants to write again. `read` is never blocked, which is what makes crash
//!   recovery possible at all.
//! * **Bounds correction** — a saved `windowBounds` that no longer intersects a monitor is
//!   corrected here (`bounds::place`), not passed to the window as-is.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use ytm_core::Rect;
use ytm_store::{SettingsStore, StoreError};

use crate::bounds::{Monitor, WindowSpec, place};
use crate::clock::{SharedClock, SystemClock};

/// How long an update waits before it is written, as the original's `30 * 1000`.
pub const WRITE_DELAY_MS: u64 = 30_000;

/// How many updates in a row force an immediate write, as the original's `512`.
pub const FORCE_WRITE_AFTER_UPDATES: u64 = 512;

/// The `state` object as it appears in `config.json` (spec §6.1).
///
/// Field names and defaults are the original's, so an existing file loads unchanged and a
/// downgrade still understands what the rewrite wrote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeState {
    /// Last URL the YTM view reported on `music.youtube.com` (F218).
    pub last_url: String,
    /// Last playlist id the player reported (F415).
    pub last_playlist_id: String,
    /// Last video id the player reported (F415, used by resume, F208).
    pub last_video_id: String,
    /// Main window bounds, as saved.
    pub window_bounds: Option<Rect>,
    /// Whether the main window was maximized.
    pub window_maximized: bool,
    /// Miniplayer bounds, as saved.
    pub miniplayer_window_bounds: Option<Rect>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            last_url: ytm_store::DEFAULT_URL.to_owned(),
            last_playlist_id: String::new(),
            last_video_id: String::new(),
            window_bounds: None,
            window_maximized: false,
            miniplayer_window_bounds: None,
        }
    }
}

/// A change to one or more state fields.
///
/// `None` means "leave this field alone"; there is deliberately no way to set a field back to
/// `None` other than [`StateStore::set_window_bounds`] with `None`, because the original's
/// `updateState({...this.currentState, ...partial})` could not do that either.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StateUpdate {
    /// New last URL.
    pub last_url: Option<String>,
    /// New last playlist id.
    pub last_playlist_id: Option<String>,
    /// New last video id.
    pub last_video_id: Option<String>,
    /// New main window bounds.
    pub window_bounds: Option<Rect>,
    /// New maximized flag.
    pub window_maximized: Option<bool>,
    /// New miniplayer bounds.
    pub miniplayer_window_bounds: Option<Rect>,
}

impl StateUpdate {
    /// An empty update, which changes nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the last URL.
    pub fn last_url(mut self, url: impl Into<String>) -> Self {
        self.last_url = Some(url.into());
        self
    }

    /// Sets the last track's ids.
    pub fn last_track(
        mut self,
        video_id: impl Into<String>,
        playlist_id: impl Into<String>,
    ) -> Self {
        self.last_video_id = Some(video_id.into());
        self.last_playlist_id = Some(playlist_id.into());
        self
    }

    /// Sets the main window bounds.
    pub fn window_bounds(mut self, bounds: Rect) -> Self {
        self.window_bounds = Some(bounds);
        self
    }

    /// Sets the maximized flag.
    pub fn window_maximized(mut self, maximized: bool) -> Self {
        self.window_maximized = Some(maximized);
        self
    }

    /// Sets the miniplayer bounds.
    pub fn miniplayer_window_bounds(mut self, bounds: Rect) -> Self {
        self.miniplayer_window_bounds = Some(bounds);
        self
    }
}

/// What [`StateStore::flush_if_due`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushOutcome {
    /// Nothing was stale; nothing was written.
    Clean,
    /// A write was due and succeeded.
    Written,
    /// Updates are waiting but the deadline has not passed.
    Waiting {
        /// Milliseconds left, as far as the clock can tell.
        remaining_ms: u64,
    },
    /// Writes are blocked (the process crashed, or the app called [`StateStore::block_writes`]).
    Blocked,
    /// The write was attempted and the settings store rejected it.
    Failed,
}

impl FlushOutcome {
    /// `true` when state on disk matches memory.
    pub const fn is_clean(self) -> bool {
        matches!(self, FlushOutcome::Clean)
    }
}

/// The persisted runtime state.
///
/// Cloning shares the same state, so every window manager, the player hook and the app hold
/// one handle rather than passing updates through a channel.
#[derive(Debug, Clone)]
pub struct StateStore {
    inner: Arc<Inner>,
}

struct Inner {
    settings: SettingsStore,
    clock: SharedClock,
    current: Mutex<RuntimeState>,
    pending: AtomicBool,
    updates: AtomicU64,
    deadline_ms: AtomicU64,
    blocked: AtomicBool,
    writes: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("pending", &self.pending)
            .field("updates", &self.updates)
            .field("blocked", &self.blocked)
            .field("writes", &self.writes)
            .finish_non_exhaustive()
    }
}

impl StateStore {
    /// Loads `state.*` from the settings store and starts with nothing pending.
    ///
    /// A missing or malformed `state` object yields [`RuntimeState::default`]: the settings
    /// store has already quarantined an unparseable file (`D-002`), so this crate must not
    /// turn a partly-broken document into a refusal to start.
    pub fn load(settings: SettingsStore) -> Self {
        Self::with_clock(settings, Arc::new(SystemClock::new()))
    }

    /// [`StateStore::load`] with an explicit clock, which is how tests control the debounce.
    pub fn with_clock(settings: SettingsStore, clock: SharedClock) -> Self {
        let current = read_state(&settings);
        Self {
            inner: Arc::new(Inner {
                settings,
                clock,
                current: Mutex::new(current),
                pending: AtomicBool::new(false),
                updates: AtomicU64::new(0),
                deadline_ms: AtomicU64::new(0),
                blocked: AtomicBool::new(false),
                writes: AtomicU64::new(0),
                last_error: Mutex::new(None),
            }),
        }
    }

    /// The state as it is in memory.
    pub fn read(&self) -> RuntimeState {
        self.lock().clone()
    }

    /// The settings store this state is persisted into.
    pub fn settings(&self) -> &SettingsStore {
        &self.inner.settings
    }

    /// Whether an update is waiting to be written.
    pub fn is_stale(&self) -> bool {
        self.inner.pending.load(Ordering::SeqCst)
    }

    /// Whether writes are blocked.
    pub fn is_blocked(&self) -> bool {
        self.inner.blocked.load(Ordering::SeqCst)
    }

    /// How many updates have been accepted since the last write.
    pub fn pending_updates(&self) -> u64 {
        self.inner.updates.load(Ordering::SeqCst)
    }

    /// How many successful writes this handle has performed.
    pub fn writes(&self) -> u64 {
        self.inner.writes.load(Ordering::SeqCst)
    }

    /// The last write failure, if the previous write failed.
    pub fn last_error(&self) -> Option<String> {
        self.inner.last_error.lock().ok().and_then(|error| error.clone())
    }

    /// Applies a partial update.
    ///
    /// Returns `true` when anything actually changed. Equal values are ignored, exactly as the
    /// original's `shallowEqual` check ignored them — that is what stops a progress tick from
    /// restarting the debounce 30 times a second.
    pub fn update(&self, update: StateUpdate) -> bool {
        if self.is_blocked() {
            return false;
        }
        let mut current = self.lock();
        let mut next = current.clone();
        if let Some(url) = update.last_url {
            next.last_url = url;
        }
        if let Some(video_id) = update.last_video_id {
            next.last_video_id = video_id;
        }
        if let Some(playlist_id) = update.last_playlist_id {
            next.last_playlist_id = playlist_id;
        }
        if let Some(bounds) = update.window_bounds {
            next.window_bounds = Some(bounds);
        }
        if let Some(maximized) = update.window_maximized {
            next.window_maximized = maximized;
        }
        if let Some(bounds) = update.miniplayer_window_bounds {
            next.miniplayer_window_bounds = Some(bounds);
        }
        if next == *current {
            return false;
        }
        *current = next;
        drop(current);

        self.inner.pending.store(true, Ordering::SeqCst);
        let updates = self.inner.updates.fetch_add(1, Ordering::SeqCst) + 1;
        if updates >= FORCE_WRITE_AFTER_UPDATES {
            // A burst this large means something is churning; write now rather than lose it to
            // a crash before the deadline.
            let _ = self.flush();
        } else {
            let now = self.inner.clock.now_ms();
            self.inner.deadline_ms.store(now.saturating_add(WRITE_DELAY_MS), Ordering::SeqCst);
        }
        true
    }

    /// Records the last URL, ignoring anything that is not a `music.youtube.com` page (F218).
    ///
    /// The original only wrote `lastUrl` from `did-navigate`/`did-navigate-in-page` when the
    /// host was `music.youtube.com`; the check lives here so every caller gets it.
    pub fn set_last_url(&self, url: &str) -> bool {
        if !is_music_youtube_url(url) {
            return false;
        }
        self.update(StateUpdate::new().last_url(url))
    }

    /// Records the last track (`state.lastVideoId`, `state.lastPlaylistId`, F415).
    pub fn set_last_track(&self, video_id: &str, playlist_id: &str) -> bool {
        self.update(StateUpdate::new().last_track(video_id, playlist_id))
    }

    /// Records the main window bounds.
    pub fn set_window_bounds(&self, bounds: Rect) -> bool {
        self.update(StateUpdate::new().window_bounds(bounds))
    }

    /// Records whether the main window is maximized.
    pub fn set_window_maximized(&self, maximized: bool) -> bool {
        self.update(StateUpdate::new().window_maximized(maximized))
    }

    /// Records the miniplayer bounds.
    pub fn set_miniplayer_bounds(&self, bounds: Rect) -> bool {
        self.update(StateUpdate::new().miniplayer_window_bounds(bounds))
    }

    /// Writes now, whatever the deadline says. This is the quit/shutdown path (F117, F018).
    pub fn flush(&self) -> FlushOutcome {
        if self.is_blocked() {
            return FlushOutcome::Blocked;
        }
        if !self.is_stale() {
            return FlushOutcome::Clean;
        }
        self.write_now()
    }

    /// Writes if the deadline has passed. Call it from the app's tick.
    pub fn flush_if_due(&self) -> FlushOutcome {
        if !self.is_stale() {
            return FlushOutcome::Clean;
        }
        if self.is_blocked() {
            return FlushOutcome::Blocked;
        }
        let now = self.inner.clock.now_ms();
        let deadline = self.inner.deadline_ms.load(Ordering::SeqCst);
        if now < deadline {
            return FlushOutcome::Waiting { remaining_ms: deadline - now };
        }
        self.write_now()
    }

    /// Milliseconds until the next write would be due, if one is pending.
    pub fn next_write_in_ms(&self) -> Option<u64> {
        if !self.is_stale() {
            return None;
        }
        let now = self.inner.clock.now_ms();
        let deadline = self.inner.deadline_ms.load(Ordering::SeqCst);
        Some(deadline.saturating_sub(now))
    }

    /// The state as one JSON object, for a caller (a settings export, a support bundle) that
    /// wants to look at it. The store itself writes the six schema keys individually.
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self.read()).unwrap_or(serde_json::Value::Null)
    }

    /// Stops every future write (the original's `panic()`, F345).
    ///
    /// The queued write is cancelled, so the file keeps the last good state. Memory is left
    /// alone — the original did the same — which means `read()` can still differ from disk
    /// until the caller re-syncs with [`StateStore::reload`]. Reads keep working either way,
    /// which is the difference from the original's un-nameable latch (`D-010`).
    pub fn block_writes(&self) {
        self.inner.blocked.store(true, Ordering::SeqCst);
        self.inner.pending.store(false, Ordering::SeqCst);
    }

    /// Allows writes again after a crash, for a recovery path that has read the last state.
    pub fn clear_blocked(&self) {
        self.inner.blocked.store(false, Ordering::SeqCst);
    }

    /// Re-reads `state.*` from the settings store, discarding unsaved changes.
    ///
    /// Used after another writer (the settings window) changed the file.
    pub fn reload(&self) -> RuntimeState {
        let reloaded = read_state(&self.inner.settings);
        let mut current = self.lock();
        *current = reloaded.clone();
        drop(current);
        self.inner.pending.store(false, Ordering::SeqCst);
        self.inner.updates.store(0, Ordering::SeqCst);
        reloaded
    }

    /// Where the main window should be created, given the saved bounds and today's monitors.
    pub fn main_window_bounds(&self, monitors: &[Monitor]) -> Rect {
        place(self.read().window_bounds, monitors, WindowSpec::main_window())
    }

    /// Where the miniplayer should be created, given the saved bounds and today's monitors.
    pub fn miniplayer_bounds(&self, monitors: &[Monitor]) -> Rect {
        place(self.read().miniplayer_window_bounds, monitors, WindowSpec::miniplayer())
    }

    /// The URL the view should start at (F212): `state.lastUrl` when resuming is enabled and
    /// it is a YouTube Music URL, otherwise the music home page.
    pub fn start_url(&self, continue_where_left_off: bool) -> String {
        if continue_where_left_off {
            let state = self.read();
            if is_music_youtube_url(&state.last_url) {
                return state.last_url;
            }
        }
        ytm_store::DEFAULT_URL.to_owned()
    }

    /// The track to resume (F208), when resuming is enabled and something was saved.
    pub fn resume_track(&self, continue_where_left_off: bool) -> Option<(String, String)> {
        if !continue_where_left_off {
            return None;
        }
        let state = self.read();
        if state.last_video_id.is_empty() {
            return None;
        }
        Some((state.last_video_id, state.last_playlist_id))
    }

    fn lock(&self) -> MutexGuard<'_, RuntimeState> {
        self.inner.current.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes every `state.*` key in one atomic settings write.
    fn write_now(&self) -> FlushOutcome {
        let state = self.read();
        // One `set_many` so a reader never sees a half-applied state, and so the schema
        // validates each key exactly as it would for any other writer (`D-015`).
        let entries = serialised(&state);
        match self.inner.settings.set_many(&entries) {
            Ok(()) => {
                self.inner.pending.store(false, Ordering::SeqCst);
                self.inner.updates.store(0, Ordering::SeqCst);
                self.inner.writes.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut error) = self.inner.last_error.lock() {
                    *error = None;
                }
                FlushOutcome::Written
            }
            Err(error) => {
                // Keep the changes pending: the next tick retries, and a failed disk write
                // must not silently drop the user's window position.
                if let Ok(mut last) = self.inner.last_error.lock() {
                    *last = Some(describe(&error));
                }
                FlushOutcome::Failed
            }
        }
    }
}

/// The settings keys the state is made of, in the schema's spelling (spec §6.1).
pub const STATE_KEYS: [&str; 6] = [
    "state.lastUrl",
    "state.lastPlaylistId",
    "state.lastVideoId",
    "state.windowBounds",
    "state.windowMaximized",
    "state.miniplayerWindowBounds",
];

/// Turns a state into `(key, value)` pairs the settings store validates.
///
/// Every value is built by hand: `Rect`'s own `serde` output has the right field names, and
/// going through `serde_json::to_value` for the two rects keeps that one definition of the
/// wire shape rather than repeating `x`/`y`/`width`/`height` here.
fn serialised(state: &RuntimeState) -> Vec<(&'static str, serde_json::Value)> {
    let rect = |bounds: Option<Rect>| -> serde_json::Value {
        match bounds {
            Some(bounds) => serde_json::to_value(bounds).unwrap_or(serde_json::Value::Null),
            None => serde_json::Value::Null,
        }
    };
    vec![
        ("state.lastUrl", serde_json::Value::String(state.last_url.clone())),
        ("state.lastPlaylistId", serde_json::Value::String(state.last_playlist_id.clone())),
        ("state.lastVideoId", serde_json::Value::String(state.last_video_id.clone())),
        ("state.windowBounds", rect(state.window_bounds)),
        ("state.windowMaximized", serde_json::Value::Bool(state.window_maximized)),
        ("state.miniplayerWindowBounds", rect(state.miniplayer_window_bounds)),
    ]
}

/// Reads `state.*` out of the settings store, falling back per key.
///
/// A hand-edited file can carry a field of the wrong type. The settings store validates what
/// it *writes*, not what it reads, so each field is decoded on its own and a bad one keeps its
/// default instead of taking the whole state (and the window position) down with it.
fn read_state(settings: &SettingsStore) -> RuntimeState {
    let default = RuntimeState::default();
    let rect = |key: &str| -> Option<Rect> {
        settings.get(key).and_then(|value| serde_json::from_value(value).ok())
    };
    RuntimeState {
        last_url: settings.get_string("state.lastUrl").unwrap_or_else(|| default.last_url.clone()),
        last_playlist_id: settings.get_string("state.lastPlaylistId").unwrap_or_default(),
        last_video_id: settings.get_string("state.lastVideoId").unwrap_or_default(),
        window_bounds: rect("state.windowBounds"),
        window_maximized: settings.get_bool("state.windowMaximized").unwrap_or_default(),
        miniplayer_window_bounds: rect("state.miniplayerWindowBounds"),
    }
}

/// Whether `url` is a `music.youtube.com` page, as F218's `did-navigate` check required.
pub fn is_music_youtube_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else {
        return false;
    };
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    let host = host.split('@').next_back().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    host.eq_ignore_ascii_case("music.youtube.com")
}

/// A short description of a store error, for `last_error`.
fn describe(error: &StoreError) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    /// A real store in a throwaway directory: `SettingsStore::in_memory` documents that it
    /// never touches disk but its write path still calls `save_document`, so a test that
    /// writes has to give it a directory that exists.
    struct TempStore {
        dir: std::path::PathBuf,
    }

    impl TempStore {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("vyro-state-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            // Fail early if the directory cannot hold a settings file.
            SettingsStore::load(ytm_store::StorePaths::from_user_data(&dir))
                .expect("load settings");
            Self { dir }
        }

        fn reopen(&self) -> SettingsStore {
            SettingsStore::load(ytm_store::StorePaths::from_user_data(&self.dir))
                .expect("reload settings")
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A store over a throwaway directory. The [`TempStore`] is returned so the directory
    /// outlives the test.
    fn store(name: &str) -> (StateStore, ManualClock, TempStore) {
        let clock = ManualClock::new();
        let temp = TempStore::new(name);
        let store = StateStore::with_clock(temp.reopen(), Arc::new(clock.clone()));
        (store, clock, temp)
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn defaults_match_the_original_state_object() {
        let state = RuntimeState::default();
        assert_eq!(state.last_url, "https://music.youtube.com/");
        assert_eq!(state.last_playlist_id, "");
        assert_eq!(state.last_video_id, "");
        assert_eq!(state.window_bounds, None);
        assert!(!state.window_maximized);
        assert_eq!(state.miniplayer_window_bounds, None);
    }

    #[test]
    fn an_update_marks_the_state_stale_and_waits_thirty_seconds() {
        let (store, clock, _temp) = store("t1");
        assert!(store.update(StateUpdate::new().window_bounds(rect(1, 2, 800, 600))));
        assert!(store.is_stale());
        assert_eq!(store.pending_updates(), 1);
        assert_eq!(store.next_write_in_ms(), Some(WRITE_DELAY_MS));
        assert_eq!(store.flush_if_due(), FlushOutcome::Waiting { remaining_ms: WRITE_DELAY_MS });
        assert_eq!(store.writes(), 0);
        clock.advance(WRITE_DELAY_MS - 1);
        assert!(matches!(store.flush_if_due(), FlushOutcome::Waiting { .. }));
        clock.advance(1);
        assert_eq!(store.flush_if_due(), FlushOutcome::Written, "err: {:?}", store.last_error());
        assert_eq!(store.writes(), 1);
        assert!(!store.is_stale());
        assert_eq!(store.flush_if_due(), FlushOutcome::Clean);
    }

    #[test]
    fn every_update_restarts_the_debounce() {
        let (store, clock, _temp) = store("t2");
        for index in 0..5i32 {
            clock.advance(20_000);
            store.update(StateUpdate::new().window_bounds(rect(index, 0, 800, 600)));
        }
        // 100 s of activity but never 30 s of quiet.
        assert_eq!(store.writes(), 0);
        clock.advance(29_999);
        assert!(matches!(store.flush_if_due(), FlushOutcome::Waiting { .. }));
        clock.advance(1);
        assert_eq!(store.flush_if_due(), FlushOutcome::Written);
    }

    #[test]
    fn an_unchanged_update_is_ignored_and_does_not_restart_the_debounce() {
        let (store, clock, _temp) = store("t3");
        let bounds = rect(10, 10, 800, 600);
        assert!(store.update(StateUpdate::new().window_bounds(bounds)));
        clock.advance(WRITE_DELAY_MS);
        assert_eq!(store.flush_if_due(), FlushOutcome::Written);
        assert!(!store.update(StateUpdate::new().window_bounds(bounds)));
        assert!(!store.is_stale());
        assert_eq!(store.flush_if_due(), FlushOutcome::Clean);
    }

    #[test]
    fn a_burst_of_512_updates_writes_immediately() {
        let (store, _clock, _temp) = store("t4");
        for index in 0..FORCE_WRITE_AFTER_UPDATES {
            store.set_window_bounds(rect(index as i32, 0, 800, 600));
        }
        assert_eq!(store.writes(), 1, "the 512th update forces a write");
        assert!(!store.is_stale());
        assert_eq!(store.pending_updates(), 0);
    }

    #[test]
    fn a_force_write_writes_at_once_and_cancels_the_deadline() {
        let (store, _clock, _temp) = store("t5");
        store.set_window_bounds(rect(5, 5, 800, 600));
        assert_eq!(store.flush(), FlushOutcome::Written);
        assert_eq!(store.next_write_in_ms(), None);
        assert_eq!(store.flush(), FlushOutcome::Clean);
    }

    #[test]
    fn a_blocked_store_neither_writes_nor_updates_but_still_reads() {
        let (store, _clock, _temp) = store("t6");
        store.set_last_track("video1", "playlist1");
        store.flush();
        store.block_writes();
        assert!(!store.update(StateUpdate::new().window_bounds(rect(1, 1, 800, 600))));
        assert_eq!(store.flush(), FlushOutcome::Blocked);
        assert_eq!(store.flush_if_due(), FlushOutcome::Clean, "nothing is pending");
        // Reads still work, which is what makes crash recovery possible.
        assert_eq!(store.read().last_video_id, "video1");
        store.clear_blocked();
        assert!(store.update(StateUpdate::new().window_bounds(rect(1, 1, 800, 600))));
        assert_eq!(store.flush(), FlushOutcome::Written);
    }

    #[test]
    fn state_round_trips_through_the_settings_store() {
        let temp = TempStore::new("roundtrip");
        let store = StateStore::with_clock(temp.reopen(), Arc::new(ManualClock::new()));
        store.set_last_url("https://music.youtube.com/watch?v=abc&list=PL2");
        store.set_last_track("abc", "PL2");
        store.set_window_bounds(rect(100, 50, 1280, 720));
        store.set_window_maximized(true);
        store.set_miniplayer_bounds(rect(20, 30, 600, 400));
        assert_eq!(store.flush(), FlushOutcome::Written);

        // A second store over the same file sees the same state.
        let reopened = StateStore::with_clock(temp.reopen(), Arc::new(ManualClock::new()));
        let state = reopened.read();
        assert_eq!(state.last_url, "https://music.youtube.com/watch?v=abc&list=PL2");
        assert_eq!(state.last_video_id, "abc");
        assert_eq!(state.last_playlist_id, "PL2");
        assert_eq!(state.window_bounds, Some(rect(100, 50, 1280, 720)));
        assert!(state.window_maximized);
        assert_eq!(state.miniplayer_window_bounds, Some(rect(20, 30, 600, 400)));
    }

    #[test]
    fn only_music_youtube_urls_become_the_last_url() {
        let (store, _clock, _temp) = store("t7");
        assert!(!store.set_last_url("https://www.youtube.com/watch?v=abc"));
        assert!(!store.set_last_url("https://accounts.google.com/signin"));
        assert!(!store.set_last_url("not a url"));
        assert_eq!(store.read().last_url, "https://music.youtube.com/");
        assert!(store.set_last_url("https://music.youtube.com/watch?v=abc"));
        assert_eq!(store.read().last_url, "https://music.youtube.com/watch?v=abc");
        assert!(is_music_youtube_url("http://music.youtube.com/"));
        assert!(is_music_youtube_url("https://MUSIC.YOUTUBE.COM/explore"));
        assert!(is_music_youtube_url("https://user@music.youtube.com:443/"));
        assert!(!is_music_youtube_url("https://music.youtube.com.evil.test/"));
    }

    #[test]
    fn a_reload_discards_unsaved_changes() {
        let (store, _clock, _temp) = store("t8");
        store.set_window_bounds(rect(1, 1, 800, 600));
        store.flush();
        store.set_window_bounds(rect(2, 2, 800, 600));
        assert!(store.is_stale());
        let reloaded = store.reload();
        assert_eq!(reloaded.window_bounds, Some(rect(1, 1, 800, 600)));
        assert!(!store.is_stale());
    }

    #[test]
    fn the_start_url_follows_continue_where_you_left_off() {
        let (store, _clock, _temp) = store("t9");
        store.set_last_url("https://music.youtube.com/watch?v=abc");
        store.flush();
        assert_eq!(store.start_url(false), "https://music.youtube.com/");
        assert_eq!(store.start_url(true), "https://music.youtube.com/watch?v=abc");
    }

    #[test]
    fn the_resume_track_needs_a_video_id_and_the_setting() {
        let (store, _clock, _temp) = store("t10");
        assert_eq!(store.resume_track(true), None);
        store.set_last_track("abc", "PL9");
        store.flush();
        assert_eq!(store.resume_track(true), Some(("abc".into(), "PL9".into())));
        assert_eq!(store.resume_track(false), None);
    }

    #[test]
    fn window_bounds_are_corrected_when_their_monitor_is_gone() {
        let temp = TempStore::new("monitors");
        let settings = temp.reopen();
        settings
            .set(
                "state.windowBounds",
                serde_json::json!({ "x": 5000, "y": 100, "width": 1000, "height": 700 }),
            )
            .unwrap();
        let store = StateStore::with_clock(settings, Arc::new(ManualClock::new()));
        let monitors = [Monitor::new(rect(0, 0, 1920, 1080))];
        let placed = store.main_window_bounds(&monitors);
        assert_eq!(placed.width, 1000);
        assert_eq!(placed.x, (1920 - 1000) / 2);
        // The saved value itself is untouched: the correction is a decision at window-creation
        // time, not a silent rewrite of the user's file.
        assert_eq!(store.read().window_bounds, Some(rect(5000, 100, 1000, 700)));
    }

    #[test]
    fn a_missing_or_foreign_field_falls_back_per_key() {
        let temp = TempStore::new("missing");
        let settings = temp.reopen();
        settings.set("state.lastVideoId", serde_json::json!("abc")).unwrap();
        let store = StateStore::with_clock(settings, Arc::new(ManualClock::new()));
        let state = store.read();
        assert_eq!(state.last_video_id, "abc");
        assert_eq!(state.window_bounds, None);
        assert_eq!(state.last_url, "https://music.youtube.com/");
        assert!(!state.window_maximized);
    }

    #[test]
    fn every_state_key_is_one_the_schema_knows() {
        // `D-015`: the store rejects unknown keys, so a typo in one of these would turn every
        // state write into a failure the moment the schema is tightened.
        for key in STATE_KEYS {
            assert!(ytm_store::schema::spec(key).is_some(), "{key} is not in the schema");
        }
    }
}
