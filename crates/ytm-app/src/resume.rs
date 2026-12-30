//! What was playing, saved while it plays so a killed or frozen app can bring it back.
//!
//! Written from player events (never from the UI thread's frame loop): at once when the
//! track or play state changes, otherwise at most every [`SAVE_EVERY`].

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc, mpsc::SyncSender};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ytm_core::volume::volume_for_gain;
use ytm_core::{PlayerState, Queue, Track, VideoState};

/// File name inside the user data directory.
pub const RESUME_FILE: &str = "resume.json";

const SAVE_EVERY: Duration = Duration::from_secs(5);
/// The loudness taper of `ytm_core::volume`.
const VOLUME_SCALE: u8 = 1;
/// Queue entries kept, starting a little before the selected one.
const QUEUE_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Saved {
    volume: u8,
    /// The scale `volume` is on; absent in files of older versions, whose
    /// slider was the gain itself (or its cube).
    #[serde(default)]
    volume_scale: u8,
    muted: bool,
    track: Option<Track>,
    playlist_id: Option<String>,
    position: f64,
    queue: Option<Queue>,
    /// Random per installation, so the owner tags mean nothing elsewhere.
    salt: String,
    /// Salted hashes of the ids of the account this was saved under; empty when
    /// it was saved signed out or by an older version.
    owner: Vec<String>,
}

impl Default for Saved {
    fn default() -> Self {
        // The web player's own default, shown until the user has ever changed it.
        Self {
            volume: 100,
            volume_scale: VOLUME_SCALE,
            muted: false,
            track: None,
            playlist_id: None,
            position: 0.0,
            queue: None,
            salt: String::new(),
            owner: Vec::new(),
        }
    }
}

struct Inner {
    saved: Saved,
    /// The reported queue that `saved.queue` was cut from.
    seen: Option<Queue>,
    play_state: VideoState,
    written_at: Option<Instant>,
    dirty: bool,
}

/// The saved playback position of this installation.
pub struct ResumeStore {
    file: Arc<File>,
    /// Wakes the writer thread; unset while writes happen on the caller.
    background: OnceLock<SyncSender<()>>,
}

/// What the store shares with its writer thread.
struct File {
    path: PathBuf,
    inner: Mutex<Inner>,
    /// Held for the whole of one write, so writes reach the disk in order.
    write: Mutex<()>,
}

impl ResumeStore {
    /// Reads `path`; a missing or damaged file gives the defaults. A volume saved
    /// on the old scale is moved to the same real gain; `old_cubic` is the
    /// former "Ratio volume" setting.
    pub fn load(path: PathBuf, old_cubic: bool) -> Self {
        let mut saved: Saved = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if saved.volume_scale != VOLUME_SCALE {
            let gain = f32::from(saved.volume.min(100)) / 100.0;
            saved.volume = volume_for_gain(if old_cubic { gain * gain * gain } else { gain });
            saved.volume_scale = VOLUME_SCALE;
        }
        let inner = Inner {
            saved,
            seen: None,
            play_state: VideoState::Paused,
            written_at: None,
            dirty: false,
        };
        let file = File { path, inner: Mutex::new(inner), write: Mutex::new(()) };
        Self { file: Arc::new(file), background: OnceLock::new() }
    }

    /// Saves from a writer thread from now on, so no caller waits for the disk.
    /// [`Self::flush`] still writes before it returns.
    pub fn write_in_background(&self) {
        let (wake, woken) = mpsc::sync_channel::<()>(1);
        let file = Arc::clone(&self.file);
        let spawned =
            std::thread::Builder::new().name("ytm-resume-write".to_string()).spawn(move || {
                while woken.recv().is_ok() {
                    file.save();
                }
            });
        if spawned.is_ok() {
            let _ = self.background.set(wake);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.file.lock()
    }

    /// The saved state as a paused [`PlayerState`].
    pub fn player_state(&self, with_track: bool) -> PlayerState {
        let saved = self.lock().saved.clone();
        let mut state = PlayerState {
            volume: saved.volume.min(100),
            muted: saved.muted,
            ..PlayerState::default()
        };
        if with_track && let Some(track) = saved.track {
            state.track_state = VideoState::Paused;
            state.video_progress = saved.position;
            state.track = Some(track);
            state.playlist_id = saved.playlist_id;
            state.queue = saved.queue;
        }
        state
    }

    /// Records a report from a running player. Reports without a track are ignored, so a
    /// loading or crashed player cannot erase what was saved.
    pub fn observe(&self, state: &PlayerState) {
        let Some(track) = state.track.as_ref().filter(|track| !track.id.is_empty()) else {
            return;
        };
        let mut inner = self.lock();
        let changed_track = inner.saved.track.as_ref().is_none_or(|old| old.id != track.id);
        let changed_state = inner.play_state != state.track_state;
        inner.play_state = state.track_state;
        let volume = state.volume.min(100);
        let mut dirty = inner.saved.volume != volume || inner.saved.muted != state.muted;
        inner.saved.volume = volume;
        inner.saved.muted = state.muted;
        let mut changed_queue = false;
        // An advert reports its own position, not the track's.
        if !state.ad_playing {
            let position = state.video_progress.max(0.0);
            dirty |= inner.saved.position != position;
            inner.saved.position = position;
            // Copied only when they changed: this runs on every progress report.
            if inner.saved.track.as_ref() != Some(track) {
                inner.saved.track = Some(track.clone());
                dirty = true;
            }
            if inner.saved.playlist_id != state.playlist_id {
                inner.saved.playlist_id.clone_from(&state.playlist_id);
                dirty = true;
            }
            if inner.saved.queue.is_some() != state.queue.is_some() || inner.seen != state.queue {
                inner.saved.queue = state.queue.as_ref().map(trimmed);
                inner.seen.clone_from(&state.queue);
                dirty = true;
                changed_queue = true;
            }
        }
        inner.dirty |= dirty;
        let due = inner.written_at.is_none_or(|at| at.elapsed() >= SAVE_EVERY);
        if inner.dirty && (changed_track || changed_state || changed_queue || due) {
            self.write(inner);
        }
    }

    /// Remembers a volume chosen before the player was running.
    pub fn set_volume(&self, volume: u8, muted: bool) {
        let mut inner = self.lock();
        inner.saved.volume = volume.min(100);
        inner.saved.muted = muted;
        self.write(inner);
    }

    /// Forgets the track (account change or sign-out). The volume stays.
    pub fn forget_track(&self) {
        let mut inner = self.lock();
        if inner.saved.track.is_none() {
            return;
        }
        let volume = inner.saved.volume;
        let muted = inner.saved.muted;
        let salt = std::mem::take(&mut inner.saved.salt);
        inner.saved = Saved { volume, muted, salt, ..Saved::default() };
        self.write(inner);
    }

    /// Tags what is saved with the signed-in account, known by `ids`. Returns
    /// false, after forgetting the track, when it belonged to another account.
    /// Untagged data goes to the first account that signs in.
    pub fn claim(&self, ids: &[String]) -> bool {
        if ids.is_empty() {
            return true;
        }
        let mut inner = self.lock();
        if inner.saved.salt.is_empty() {
            let mut bytes = [0u8; 16];
            if getrandom::fill(&mut bytes).is_err() {
                return true;
            }
            inner.saved.salt = hex(&bytes);
        }
        let salt = inner.saved.salt.clone();
        let owner: Vec<String> =
            ids.iter().map(|id| hex(&Sha256::digest(format!("{salt}\n{id}").as_bytes()))).collect();
        // One shared id is enough: a response does not always carry all of them.
        let same = inner.saved.owner.is_empty()
            || inner.saved.owner.iter().any(|known| owner.contains(known));
        if !same {
            let saved = &mut inner.saved;
            (saved.track, saved.queue, saved.playlist_id, saved.position) = (None, None, None, 0.0);
        }
        if inner.saved.owner != owner {
            inner.saved.owner = owner;
            self.write(inner);
        }
        same
    }

    /// Writes anything not yet on disk, before returning.
    pub fn flush(&self) {
        self.file.save();
    }

    /// Saves what `inner` holds, here or on the writer thread. Releases it first.
    fn write(&self, mut inner: MutexGuard<'_, Inner>) {
        inner.written_at = Some(Instant::now());
        inner.dirty = true;
        drop(inner);
        match self.background.get() {
            // A full queue already holds a wake-up, which will see this change.
            Some(wake) => {
                let _ = wake.try_send(());
            }
            None => self.file.save(),
        }
    }
}

impl File {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Copies what is saved, then writes it without holding up readers.
    fn save(&self) {
        let _write = self.write.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = {
            let mut inner = self.lock();
            if !inner.dirty {
                return;
            }
            inner.dirty = false;
            serde_json::to_vec(&inner.saved)
        };
        let result = bytes.map_err(|error| error.to_string()).and_then(|bytes| {
            ytm_store::atomic::write_atomic(&self.path, &bytes).map_err(|error| error.to_string())
        });
        if let Err(error) = result {
            // Tried again with the next report or at quit.
            self.lock().dirty = true;
            ytm_log::warn!("could not save the playback position: {error}");
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn trimmed(queue: &Queue) -> Queue {
    let selected = queue.selected_item_index;
    let start = selected.saturating_sub(10);
    let mut kept = queue.clone();
    kept.automix_items.clear();
    kept.items = queue.items.iter().skip(start).take(QUEUE_LIMIT).cloned().collect::<Vec<_>>();
    kept.selected_item_index = selected - start.min(selected);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_saved_on_the_old_scale_keeps_its_gain_once() {
        let dir = std::env::temp_dir().join(format!("ytm-resume-volume-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(RESUME_FILE);
        let volume = |cubic| ResumeStore::load(path.clone(), cubic).player_state(false).volume;
        std::fs::write(&path, r#"{"volume":50,"muted":false}"#).unwrap();
        // Half gain is -6 dB; the cube of a half is -18 dB.
        assert_eq!((volume(false), volume(true)), (66, 29));
        let store = ResumeStore::load(path.clone(), false);
        store.set_volume(store.player_state(false).volume, false);
        assert_eq!((volume(false), volume(true)), (66, 66), "converted only once");
        // Nothing saved yet: full volume, as before.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(volume(false), 100);
        let _ = std::fs::remove_dir_all(dir);
    }
}
