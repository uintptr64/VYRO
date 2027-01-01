//! The public engine: snapshot + replay log, exact undo, bounded persistence.

use crate::model::{
    Event, EventId, Feedback, Recommendation, SongRef, Source, Stats, UndoCheckpoint,
};
use crate::rank;
use crate::state::State;
use crate::store;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

/// Feedback events kept in the log before it is compacted into the snapshot.
const COMPACT_AT: usize = 128;
/// Hard bound of the replay log; beyond this the latest decision becomes a checkpoint.
const MAX_LOG: usize = 512;

/// The recommendation engine. Pure, synchronous, local and deterministic.
pub struct Engine {
    dir: PathBuf,
    snapshot: State,
    log: Vec<Event>,
    state: State,
    checkpoint: Option<UndoCheckpoint>,
    last_now: u64,
}

impl Engine {
    /// Open the engine in `dir`. A missing file starts empty; a corrupt or
    /// unsupported file is kept as `recommend.json.bad` and starts empty.
    pub fn open(dir: &Path, now: u64) -> Engine {
        let loaded = store::load(dir, now);
        let mut snapshot = loaded.snapshot;
        snapshot.rebuild_caches();
        let mut state = snapshot.clone();
        for event in &loaded.log {
            state.apply_event(event);
        }
        let mut checkpoint = loaded.checkpoint;
        if let Some(cp) = checkpoint.as_mut() {
            cp.state.rebuild_caches();
        }
        Engine {
            dir: dir.to_path_buf(),
            snapshot,
            log: loaded.log,
            state,
            checkpoint,
            last_now: now,
        }
    }

    /// Observe candidates from related/radio lists, charts, new releases and shelves.
    pub fn observe_candidates(&mut self, items: Vec<(SongRef, Source)>, now: u64) {
        self.last_now = now;
        if items.is_empty() {
            return;
        }
        self.state.observe_candidates(&items, now);
        self.snapshot.observe_candidates(&items, now);
        if let Some(cp) = self.checkpoint.as_mut() {
            cp.state.observe_candidates(&items, now);
        }
    }

    /// Record feedback on a song and return the event id.
    pub fn feedback(&mut self, song: &SongRef, feedback: Feedback, now: u64) -> EventId {
        self.last_now = now;
        let feedback = feedback.sanitized();
        let (source, trend_bucket) = self.state.feedback_context(&song.video_id, now);
        let id = EventId(self.state.next_event_id);
        let event = Event { id, song: song.clone(), feedback, now, source, trend_bucket };
        if event.feedback.is_decision() {
            // A newer decision supersedes any older checkpoint.
            self.checkpoint = None;
            self.log.push(event.clone());
            self.state.apply_event(&event);
            self.maybe_compact();
        } else if self.checkpoint.is_some() {
            // Checkpoint mode keeps the log empty: the live state and the
            // state-without-latest-decision both receive later events directly.
            self.state.apply_event(&event);
            self.snapshot.apply_event(&event);
            if let Some(cp) = self.checkpoint.as_mut() {
                let mut shifted = event.clone();
                shifted.id = EventId(shifted.id.0.saturating_sub(1));
                cp.state.apply_event(&shifted);
            }
        } else {
            self.log.push(event.clone());
            self.state.apply_event(&event);
            self.maybe_compact();
        }
        id
    }

    /// True when the id was permanently disregarded (bounded list).
    pub fn is_banned(&self, video_id: &str) -> bool {
        self.state.disregarded.contains_key(video_id)
    }

    /// All permanently disregarded ids, bounded as today.
    pub fn banned(&self) -> impl Iterator<Item = &str> + '_ {
        self.state.disregarded.keys().map(String::as_str)
    }

    /// Revert the last Approve/Disregard exactly as if that decision had never
    /// happened: only that event is removed and every later event is replayed.
    /// When the log was compressed into a checkpoint (more than `MAX_LOG` events
    /// after the decision), the checkpoint holds the precomputed state without
    /// that decision including all later events; earlier decisions already
    /// compacted into it are not undoable.
    pub fn undo(&mut self) -> Option<(SongRef, Feedback)> {
        if let Some(cp) = self.checkpoint.take() {
            self.snapshot = cp.state;
            self.snapshot.rebuild_caches();
            self.state = self.snapshot.clone();
            self.log.clear();
            return Some((cp.song, cp.feedback));
        }
        let idx = self.log.iter().rposition(|e| e.feedback.is_decision())?;
        let event = self.remove_event(idx);
        Some((event.song, event.feedback))
    }

    /// Revert the latest decision about one song, as if it had never happened.
    /// Returns whether there was one to revert. A decision already compacted
    /// into the snapshot stays.
    pub fn retract(&mut self, video_id: &str) -> bool {
        if self.checkpoint.as_ref().is_some_and(|cp| cp.song.video_id == video_id) {
            return self.undo().is_some();
        }
        let Some(idx) =
            self.log.iter().rposition(|e| e.feedback.is_decision() && e.song.video_id == video_id)
        else {
            return false;
        };
        self.remove_event(idx);
        true
    }

    /// Takes one event out of the log and replays the rest.
    fn remove_event(&mut self, idx: usize) -> Event {
        let event = self.log.remove(idx);
        // Renumber later events as if this one had never been assigned an id.
        for later in &mut self.log[idx..] {
            later.id = EventId(later.id.0.saturating_sub(1));
        }
        let mut restored = self.snapshot.clone();
        for remaining in &self.log {
            restored.apply_event(remaining);
        }
        self.state = restored;
        event
    }

    /// Recommend up to `n` songs, skipping ids in `exclude`. Deterministic.
    pub fn recommend(
        &mut self,
        n: usize,
        exclude: &HashSet<String>,
        now: u64,
    ) -> Vec<Recommendation> {
        self.last_now = now;
        rank::recommend(&self.state, n, exclude, now)
    }

    /// Songs the app should ask related/radio for: strongest positive seeds first,
    /// then top trend candidates during cold start.
    pub fn seeds(&self, n: usize) -> Vec<SongRef> {
        rank::seeds(&self.state, n, self.last_now)
    }

    /// Bounded counters for diagnostics and tests.
    pub fn stats(&self) -> Stats {
        let mut affinities = 0;
        affinities += self.state.artists.len();
        affinities += self.state.albums.len();
        affinities += self.state.sources.len();
        affinities += self.state.seeds.len();
        affinities += self.state.songs.len();
        Stats {
            events_seen: self.state.events_seen,
            events_logged: self.log.len(),
            candidates: self.state.candidates.len(),
            chart_days: self.state.chart_days.len(),
            chart_entries: self.state.chart_days.values().map(|d| d.entries.len()).sum(),
            affinities,
            cooccur_edges: self.state.cooccur.edge_count,
            positive_seeds: self.state.positive_seeds.len(),
            disregarded: self.state.disregarded.len(),
            model_updates: self.state.model.updates,
            can_undo: self.checkpoint.is_some()
                || self.log.iter().any(|e| e.feedback.is_decision()),
        }
    }

    /// Clear all learned state, candidates, trends and the log.
    pub fn reset(&mut self) {
        let now = self.last_now;
        self.snapshot = State::new(now);
        self.state = self.snapshot.clone();
        self.log.clear();
        self.checkpoint = None;
    }

    /// Save atomically. If the encoded state would exceed the 5 MB bound, old
    /// observation data is trimmed and the log is compacted (keeping exact undo)
    /// on a copy; if it still does not fit, the save is refused and the live state
    /// is left untouched.
    pub fn save(&mut self) -> io::Result<()> {
        let bytes = store::encode(&self.snapshot, &self.log, self.checkpoint.as_ref())?;
        if bytes.len() <= store::MAX_FILE_BYTES {
            return store::write_atomic(&self.dir, &bytes);
        }

        let mut snapshot = self.snapshot.clone();
        let mut log = self.log.clone();
        let mut checkpoint = self.checkpoint.clone();
        loop {
            let bytes = store::encode(&snapshot, &log, checkpoint.as_ref())?;
            if bytes.len() <= store::MAX_FILE_BYTES {
                let mut state = snapshot.clone();
                for event in &log {
                    state.apply_event(event);
                }
                self.snapshot = snapshot;
                self.log = log;
                self.checkpoint = checkpoint;
                self.state = state;
                return store::write_atomic(&self.dir, &bytes);
            }
            let mut changed = snapshot.trim_for_size();
            if let Some(cp) = checkpoint.as_mut() {
                changed |= cp.state.trim_for_size();
            }
            if changed {
                continue;
            }
            if compact_log(&mut snapshot, &mut log, &mut checkpoint) {
                continue;
            }
            return Err(io::Error::other("recommendation state exceeds the 5 MB file limit"));
        }
    }

    fn maybe_compact(&mut self) {
        if self.log.len() <= COMPACT_AT {
            return;
        }
        if self.checkpoint.is_some() {
            return;
        }
        let Some(last) = self.log.iter().rposition(|e| e.feedback.is_decision()) else {
            let log = std::mem::take(&mut self.log);
            for event in &log {
                self.snapshot.apply_event(event);
            }
            return;
        };
        let prev = self.log[..last].iter().rposition(|e| e.feedback.is_decision());
        let cut = prev.unwrap_or(last);
        if cut > 0 {
            for event in &self.log[..cut] {
                self.snapshot.apply_event(event);
            }
            self.log.drain(..cut);
        }
        if self.log.len() > MAX_LOG {
            // Keep the state without the latest decision, including later events.
            let latest = self.log.iter().rposition(|e| e.feedback.is_decision()).unwrap_or(0);
            let first = self.log[latest].clone();
            let has_later = latest + 1 < self.log.len();
            let mut without = self.snapshot.clone();
            for (i, event) in self.log.iter().enumerate() {
                if i != latest {
                    without.apply_event(event);
                }
            }
            if has_later {
                without.next_event_id = without.next_event_id.saturating_sub(1);
            }
            self.checkpoint = Some(UndoCheckpoint {
                song: first.song.clone(),
                feedback: first.feedback.clone(),
                state: without,
            });
            self.snapshot = self.state.clone();
            self.log.clear();
        }
    }
}

/// Fold as much of the log into the snapshot as possible without losing the
/// latest decision's exact undo. Returns false when nothing more can be folded.
fn compact_log(
    snapshot: &mut State,
    log: &mut Vec<Event>,
    checkpoint: &mut Option<UndoCheckpoint>,
) -> bool {
    if log.is_empty() {
        return false;
    }
    if checkpoint.is_some() {
        // Defensive: in checkpoint mode logged events are later non-decision
        // events and must reach both the live and without-decision states.
        let events = std::mem::take(log);
        for event in &events {
            snapshot.apply_event(event);
            if let Some(cp) = checkpoint.as_mut() {
                let mut shifted = event.clone();
                shifted.id = EventId(shifted.id.0.saturating_sub(1));
                cp.state.apply_event(&shifted);
            }
        }
        return true;
    }
    let Some(latest) = log.iter().rposition(|e| e.feedback.is_decision()) else {
        let events = std::mem::take(log);
        for event in &events {
            snapshot.apply_event(event);
        }
        return true;
    };
    let prev = log[..latest].iter().rposition(|e| e.feedback.is_decision());
    let cut = prev.unwrap_or(latest);
    if cut > 0 {
        for event in &log[..cut] {
            snapshot.apply_event(event);
        }
        log.drain(..cut);
        return true;
    }
    if log.len() > 1 {
        let latest = log.iter().rposition(|e| e.feedback.is_decision()).unwrap_or(0);
        let first = log[latest].clone();
        let has_later = latest + 1 < log.len();
        let mut without = snapshot.clone();
        for (i, event) in log.iter().enumerate() {
            if i != latest {
                without.apply_event(event);
            }
        }
        if has_later {
            without.next_event_id = without.next_event_id.saturating_sub(1);
        }
        let mut live = snapshot.clone();
        for event in log.iter() {
            live.apply_event(event);
        }
        *checkpoint = Some(UndoCheckpoint {
            song: first.song.clone(),
            feedback: first.feedback.clone(),
            state: without,
        });
        *snapshot = live;
        log.clear();
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::Engine;
    use crate::model::{Event, EventId, Feedback, ListenEnd, SongRef, Source};
    use std::fs;
    use std::path::PathBuf;

    fn test_dir(name: &str) -> PathBuf {
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("tmp-ytm/v2-recommend/unit-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("create unit test dir");
        base
    }

    fn songs(n: usize) -> Vec<SongRef> {
        (0..n)
            .map(|i| {
                let mut s = SongRef::new(
                    format!("u{i}"),
                    format!("Unit Song {i}"),
                    format!("Artist {}", i % 4),
                );
                s.album = Some((None, format!("Album {}", i % 3)));
                s
            })
            .collect()
    }

    fn observe(engine: &mut Engine, songs: &[SongRef], now: u64) {
        let items: Vec<(SongRef, Source)> = songs
            .iter()
            .enumerate()
            .map(|(i, s)| (s.clone(), Source::Chart { list: "top".into(), rank: i as u32 + 1 }))
            .collect();
        engine.observe_candidates(items, now);
    }

    fn finished() -> Feedback {
        Feedback::Listened {
            heard_secs: 190.0,
            duration_secs: 210.0,
            position: 1.0,
            repeats: 0,
            chosen: false,
            end: ListenEnd::Finished,
        }
    }

    fn early_skip() -> Feedback {
        Feedback::Listened {
            heard_secs: 8.0,
            duration_secs: 210.0,
            position: 0.05,
            repeats: 0,
            chosen: false,
            end: ListenEnd::Skipped,
        }
    }

    #[test]
    fn undo_restores_full_state_before_and_after_save_load() {
        let dir = test_dir("undo-full");
        let now = 1_700_000_000;
        let songs = songs(10);
        let mut engine = Engine::open(&dir, now);
        observe(&mut engine, &songs, now);
        engine.feedback(&songs[0], Feedback::Approve, now + 10);
        engine.feedback(&songs[1], finished(), now + 20);
        engine.save().expect("save");

        let before_state = engine.state.clone();
        let before_snapshot = engine.snapshot.clone();
        let before_log = engine.log.clone();
        let before_checkpoint = engine.checkpoint.clone();

        engine.feedback(&songs[2], Feedback::Approve, now + 30);
        let undone = engine.undo().expect("undo");
        assert_eq!(undone.0.video_id, songs[2].video_id);
        assert_eq!(undone.1, Feedback::Approve);
        assert_eq!(engine.state, before_state);
        assert_eq!(engine.snapshot, before_snapshot);
        assert_eq!(engine.log, before_log);
        assert_eq!(engine.checkpoint, before_checkpoint);

        engine.save().expect("save after undo");
        let mut loaded = Engine::open(&dir, now + 40);
        assert_eq!(loaded.state, before_state);
        assert_eq!(loaded.snapshot, before_snapshot);
        assert_eq!(loaded.log, before_log);

        let before_state = loaded.state.clone();
        let before_snapshot = loaded.snapshot.clone();
        let before_log = loaded.log.clone();
        loaded.feedback(&songs[3], Feedback::Disregard, now + 50);
        loaded.save().expect("save decision");
        let mut reloaded = Engine::open(&dir, now + 60);
        let undone = reloaded.undo().expect("undo after load");
        assert_eq!(undone.0.video_id, songs[3].video_id);
        assert_eq!(undone.1, Feedback::Disregard);
        assert_eq!(reloaded.state, before_state);
        assert_eq!(reloaded.snapshot, before_snapshot);
        assert_eq!(reloaded.log, before_log);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_removes_only_decision_and_keeps_later_events() {
        let now = 1_700_000_000;
        let songs = songs(8);
        let dir_a = test_dir("undo-later-a");
        let dir_b = test_dir("undo-later-b");
        let mut a = Engine::open(&dir_a, now);
        let mut b = Engine::open(&dir_b, now);
        observe(&mut a, &songs, now);
        observe(&mut b, &songs, now);

        a.feedback(&songs[0], finished(), now + 10);
        b.feedback(&songs[0], finished(), now + 10);
        a.feedback(&songs[1], Feedback::Approve, now + 20);
        for engine in [&mut a, &mut b] {
            engine.feedback(&songs[2], finished(), now + 30);
            engine.feedback(&songs[3], early_skip(), now + 40);
            engine.feedback(&songs[4], Feedback::Like, now + 50);
        }
        let undone = a.undo().expect("undo decision");
        assert_eq!(undone.0.video_id, songs[1].video_id);
        assert_eq!(undone.1, Feedback::Approve);
        assert_eq!(a.state, b.state);
        assert_eq!(a.snapshot, b.snapshot);
        assert_eq!(a.log, b.log);
        assert_eq!(a.stats(), b.stats());
        assert_eq!(
            a.recommend(10, &std::collections::HashSet::new(), now + 60),
            b.recommend(10, &std::collections::HashSet::new(), now + 60)
        );
        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn two_undos_in_a_row_keep_listens_and_banned_state() {
        let now = 1_700_000_000;
        let songs = songs(8);
        let dir_a = test_dir("undo-two-a");
        let dir_b1 = test_dir("undo-two-b1");
        let dir_b2 = test_dir("undo-two-b2");
        let mut a = Engine::open(&dir_a, now);
        let mut b1 = Engine::open(&dir_b1, now);
        let mut b2 = Engine::open(&dir_b2, now);
        for engine in [&mut a, &mut b1, &mut b2] {
            observe(engine, &songs, now);
            engine.feedback(&songs[0], finished(), now + 10);
        }
        a.feedback(&songs[1], Feedback::Disregard, now + 20);
        b1.feedback(&songs[1], Feedback::Disregard, now + 20);
        for engine in [&mut a, &mut b1, &mut b2] {
            engine.feedback(&songs[2], finished(), now + 30);
            engine.feedback(&songs[3], Feedback::Like, now + 40);
        }
        a.feedback(&songs[4], Feedback::Approve, now + 50);
        for engine in [&mut a, &mut b1, &mut b2] {
            engine.feedback(&songs[5], finished(), now + 60);
            engine.feedback(&songs[6], Feedback::Like, now + 70);
        }
        assert!(a.is_banned("u1"));
        assert_eq!(a.banned().collect::<Vec<_>>(), vec!["u1"]);
        let undone = a.undo().expect("first undo");
        assert_eq!(undone.1, Feedback::Approve);
        assert_eq!(a.state, b1.state);
        assert_eq!(a.snapshot, b1.snapshot);
        assert_eq!(a.log, b1.log);
        assert!(a.is_banned("u1"));
        assert!(!a.is_banned("u4"));
        let undone = a.undo().expect("second undo");
        assert_eq!(undone.1, Feedback::Disregard);
        assert_eq!(a.state, b2.state);
        assert_eq!(a.snapshot, b2.snapshot);
        assert_eq!(a.log, b2.log);
        assert!(!a.is_banned("u1"));
        assert_eq!(a.banned().count(), 0);
        assert!(a.undo().is_none());
        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b1);
        let _ = fs::remove_dir_all(&dir_b2);
    }

    #[test]
    fn compaction_keeps_later_events_on_undo() {
        let dir = test_dir("undo-compaction");
        let now = 1_700_000_000;
        let songs = songs(6);
        let mut engine = Engine::open(&dir, now);
        observe(&mut engine, &songs, now);

        // No decision: the log folds completely into the snapshot.
        for i in 0..150u64 {
            engine.feedback(
                &songs[(i as usize) % songs.len()],
                Feedback::Play { listened: 0.5 },
                now + 100 + i,
            );
        }
        assert!(engine.log.len() <= 128);
        let before_state = engine.state.clone();
        let before_snapshot = engine.snapshot.clone();
        let before_log = engine.log.clone();
        engine.feedback(&songs[0], Feedback::Approve, now + 1_000);
        let undone = engine.undo().expect("undo after compaction");
        assert_eq!(undone.0.video_id, songs[0].video_id);
        assert_eq!(undone.1, Feedback::Approve);
        assert_eq!(engine.state, before_state);
        assert_eq!(engine.snapshot, before_snapshot);
        assert_eq!(engine.log, before_log);

        // A decision followed by events: undo removes only the decision.
        for i in 0..100u64 {
            engine.feedback(
                &songs[(i as usize) % songs.len()],
                Feedback::Play { listened: 0.4 },
                now + 2_000 + i,
            );
        }
        let before_state = engine.state.clone();
        engine.feedback(&songs[1], Feedback::Disregard, now + 3_000);
        for i in 0..40u64 {
            engine.feedback(
                &songs[(i as usize) % songs.len()],
                Feedback::Play { listened: 0.4 },
                now + 3_100 + i,
            );
        }
        assert!(engine.log.len() <= 128);
        let decision_idx = engine.log.iter().rposition(|e| e.feedback.is_decision()).unwrap();
        let later: Vec<Event> = engine.log[decision_idx + 1..].to_vec();
        let mut expected = before_state.clone();
        for event in &later {
            let mut shifted = event.clone();
            shifted.id = EventId(shifted.id.0.saturating_sub(1));
            expected.apply_event(&shifted);
        }
        let undone = engine.undo().expect("undo latest decision in log");
        assert_eq!(undone.0.video_id, songs[1].video_id);
        assert_eq!(undone.1, Feedback::Disregard);
        assert_eq!(engine.state, expected);
        assert!(engine.log.iter().all(|e| !e.feedback.is_decision()));

        // More than MAX_LOG events after a decision: checkpoint keeps later events.
        let before_decision = engine.state.clone();
        engine.feedback(&songs[2], Feedback::Approve, now + 4_000);
        for i in 0..600u64 {
            engine.feedback(
                &songs[(i as usize) % songs.len()],
                Feedback::Play { listened: 0.4 },
                now + 4_100 + i,
            );
        }
        assert!(engine.log.is_empty());
        assert!(engine.checkpoint.is_some());
        let expected = engine.checkpoint.as_ref().unwrap().state.clone();
        assert_eq!(expected.events_seen, before_decision.events_seen + 600);
        let undone = engine.undo().expect("undo via checkpoint");
        assert_eq!(undone.0.video_id, songs[2].video_id);
        assert_eq!(undone.1, Feedback::Approve);
        assert_eq!(engine.state, expected);
        assert!(engine.checkpoint.is_none());
        assert!(engine.log.is_empty());

        // The checkpoint path also survives save/load.
        let before_decision = engine.state.clone();
        engine.feedback(&songs[3], Feedback::Disregard, now + 5_000);
        for i in 0..600u64 {
            engine.feedback(
                &songs[(i as usize) % songs.len()],
                Feedback::Play { listened: 0.4 },
                now + 5_100 + i,
            );
        }
        assert!(engine.checkpoint.is_some());
        engine.save().expect("save checkpoint");
        let mut loaded = Engine::open(&dir, now + 7_000);
        assert_eq!(loaded.state, engine.state);
        assert_eq!(loaded.snapshot, engine.snapshot);
        assert_eq!(loaded.log, engine.log);
        assert_eq!(loaded.checkpoint, engine.checkpoint);
        let expected = loaded.checkpoint.as_ref().unwrap().state.clone();
        assert_eq!(expected.events_seen, before_decision.events_seen + 600);
        let undone = loaded.undo().expect("undo checkpoint after load");
        assert_eq!(undone.0.video_id, songs[3].video_id);
        assert_eq!(undone.1, Feedback::Disregard);
        assert_eq!(loaded.state, expected);
        assert!(loaded.checkpoint.is_none());
        assert!(loaded.log.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod retract_tests {
    use super::*;

    #[test]
    fn retracting_one_song_keeps_the_other_decisions() {
        let song = |id: &str| SongRef {
            video_id: id.to_owned(),
            title: id.to_owned(),
            artists: Vec::new(),
            album: None,
            duration_secs: None,
            artwork_url: None,
            explicit: false,
        };
        let dir = std::env::temp_dir().join(format!("ytm-retract-{}", std::process::id()));
        let mut engine = Engine::open(&dir, 1_000);
        engine.feedback(&song("a"), Feedback::Disregard, 1_010);
        engine.feedback(&song("b"), Feedback::Disregard, 1_020);
        assert!(engine.retract("a"));
        assert!(!engine.is_banned("a") && engine.is_banned("b"));
        assert!(!engine.retract("a"));
    }
}
