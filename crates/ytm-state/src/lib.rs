//! `ytm-state` — the persisted runtime state and its 30 s debounced write.
//!
//! `StateManager` in the original kept the `state` object of `config.json` in memory: last URL,
//! last track, window bounds, whether the window was maximized, and the miniplayer's bounds.
//! It wrote them after 30 s of quiet (or immediately every 512th update), forced a write on
//! quit and on `powerMonitor:shutdown`, and stopped writing forever after a crash.
//!
//! This crate owns the same state and the same timing, with the crash latch made explicit
//! (`D-010`) and with the one behaviour the original was missing: a saved window position that
//! no longer lands on any monitor is corrected instead of being passed to the window as-is
//! (see [`bounds`]).
//!
//! # Deliberate differences
//!
//! * **No timer thread.** The store exposes [`StateStore::flush_if_due`] and the app calls it
//!   from whatever loop it already runs; `config.json` therefore has exactly one writer, which
//!   is also what `D-001`'s atomic write wants. The debounce is a deadline comparison, so tests
//!   drive it with a [`clock::ManualClock`] instead of sleeping 30 s.
//! * **The crash latch can be cleared.** `block_writes`/`clear_blocked` instead of an
//!   un-nameable `panic()`, because a recovery path must be able to read the last good state
//!   and then write again.
//! * **Updates are idempotent.** Re-saving the bounds the window already has changes nothing
//!   and does not restart the debounce, matching the original's `shallowEqual` guard (which is
//!   what kept a per-frame progress tick from never writing at all).
//!
//! # Example
//!
//! ```
//! use ytm_core::Rect;
//! use ytm_state::{StateStore, StateUpdate};
//! use ytm_store::SettingsStore;
//!
//! let dir = std::env::temp_dir().join("ytm-state-doc");
//! # let _ = std::fs::remove_dir_all(&dir);
//! let settings = SettingsStore::load(ytm_store::StorePaths::from_user_data(&dir)).unwrap();
//! let state = StateStore::load(settings);
//! state.update(StateUpdate::new().window_bounds(Rect { x: 40, y: 40, width: 1280, height: 720 }));
//! assert!(state.is_stale());
//! // On quit:
//! state.flush();
//! # let _ = std::fs::remove_dir_all(&dir);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod bounds;
pub mod clock;
pub mod store;

pub use bounds::{MIN_VISIBLE_HEIGHT, MIN_VISIBLE_WIDTH, Monitor, WindowSpec, is_visible, place};
pub use clock::{Clock, ManualClock, SharedClock, SystemClock, shared};
pub use store::{
    FORCE_WRITE_AFTER_UPDATES, FlushOutcome, RuntimeState, STATE_KEYS, StateStore, StateUpdate,
    WRITE_DELAY_MS, is_music_youtube_url,
};
