//! The hard limit on discovery requests, kept on disk next to the learning
//! data so that a restart does not forget it. One file for all accounts: the
//! limit is about this PC's traffic.
//!
//! Requests age only by time the app has measured itself while running, never
//! by the system clock: setting the clock cannot free the allowance.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

/// Most discovery requests in any rolling hour.
pub const PER_HOUR: usize = 30;
const HOUR: u64 = 60 * 60;
/// How much ageing may be unsaved.
const SAVE_EVERY: u64 = 60;
const FILE: &str = "requests.json";

/// Seconds that only move forward, from any fixed start.
pub type Uptime = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// How many seconds ago each request of the last hour was sent.
    ages: Vec<u64>,
}

struct State {
    saved: Saved,
    at: u64,
    unsaved: u64,
}

/// The persisted rolling-hour request allowance.
pub struct Limits {
    path: PathBuf,
    uptime: Uptime,
    state: Mutex<State>,
}

impl Limits {
    /// Opens (or creates) the limit file in `dir`; a damaged file blocks for an hour.
    pub fn open(dir: &Path, uptime: Uptime) -> Self {
        let path = dir.join(FILE);
        let (saved, damaged) = match std::fs::read(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Saved::default(), false),
            read => match read.ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()) {
                Some(saved) => (saved, false),
                // Unreadable: the limit counts as used up for the next hour.
                None => (Saved { ages: vec![0; PER_HOUR] }, true),
            },
        };
        let at = uptime();
        let limits = Self { path, uptime, state: Mutex::new(State { saved, at, unsaved: 0 }) };
        if damaged {
            // Written now, so that the hour runs out across restarts too.
            limits.save();
        }
        limits
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let now = (self.uptime)();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let passed = now.saturating_sub(state.at);
        state.at = now.max(state.at);
        state.unsaved = state.unsaved.saturating_add(passed);
        for age in &mut state.saved.ages {
            *age = age.saturating_add(passed);
        }
        state.saved.ages.retain(|age| *age <= HOUR);
        f(&mut state)
    }

    fn write(&self, state: &mut State) -> bool {
        let written =
            serde_json::to_vec(&state.saved).map_err(std::io::Error::other).and_then(|bytes| {
                if let Some(dir) = self.path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                ytm_store::atomic::write_atomic(&self.path, &bytes).map_err(std::io::Error::other)
            });
        if let Err(error) = &written {
            ytm_log::warn!("could not save the request limit: {error}");
        } else {
            state.unsaved = 0;
        }
        written.is_ok()
    }

    /// Whether at least one request may be sent now.
    pub fn has_room(&self) -> bool {
        self.with(|state| {
            if state.unsaved >= SAVE_EVERY && !state.saved.ages.is_empty() {
                self.write(state);
            }
            state.saved.ages.len() < PER_HOUR
        })
    }

    /// Records `cost` requests about to be sent. `false`: do not send them,
    /// also when they could not be recorded.
    pub fn take(&self, cost: u32) -> bool {
        self.with(|state| {
            let cost = cost as usize;
            if state.saved.ages.len() + cost > PER_HOUR {
                return false;
            }
            state.saved.ages.extend(std::iter::repeat_n(0, cost));
            self.write(state)
        })
    }

    /// Writes the ages; called when the app quits.
    pub fn save(&self) {
        self.with(|state| {
            self.write(state);
        });
    }
}
