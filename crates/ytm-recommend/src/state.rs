//! The complete engine state: candidates, trends, taste maps, co-occurrence, model,
//! feedback rules and all bounded stores.

use crate::cooccur::Cooccurrence;
use crate::features::{self, StaticFeatures};
use crate::learner::{Affinity, OnlineModel};
use crate::model::{Event, Feedback, ListenSignal, SongRef, Source, album_key, artist_key};
use crate::rng::DEFAULT_SEED;
use crate::trend::{self, ChartDay, TrendInfo};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const MAX_CANDIDATES: usize = 5_000;
/// Estimated metadata bytes budget for candidates (bounds the file and memory).
const MAX_CANDIDATE_BYTES: usize = 1_800_000;
const MAX_ARTISTS: usize = 1_200;
const MAX_ALBUMS: usize = 800;
const MAX_SOURCES: usize = 400;
const MAX_SEEDS: usize = 400;
const MAX_SONGS: usize = 1_500;
const MAX_POSITIVE_SEEDS: usize = 120;
const MAX_LAST_HEARD: usize = 5_000;
const MAX_DISREGARDED: usize = 5_000;
const MAX_ARTIST_DISREGARDS: usize = 1_000;
const MAX_DISREGARD_TIMES: usize = 4;
const MAX_SONG_STATS: usize = 1_500;
const MAX_ARTIST_RETURNS: usize = 600;
const DAY_SECS: u64 = 86_400;
const SESSION_GAP_SECS: u64 = 2 * 3_600;
const SESSION_REPEAT_CAP: u32 = 6;
const SKIP_RUN_WINDOW_SECS: u64 = 300;
const SKIP_RUN_FREE: u32 = 2;
const RETURN_BONUS_SONG: f32 = 0.60;
const RETURN_BONUS_ARTIST: f32 = 0.35;

/// A stored candidate with its metadata and local trend info.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Candidate {
    pub song: SongRef,
    pub source: Source,
    pub last_seen: u64,
    pub seen: u32,
    pub trend: TrendInfo,
    #[serde(skip)]
    pub features: StaticFeatures,
}

/// A song remembered as a positive seed, with the SongRef needed by `seeds()`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SeedEntry {
    pub song: SongRef,
    pub affinity: Affinity,
}

/// Bounded per-song listen history: plays, finishes, skips, repeats, returns,
/// early skips, session repeats, last heard time and rest end time.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SongStats {
    pub plays: u32,
    pub finishes: u32,
    pub skips: u32,
    pub repeats: u32,
    pub returns: u32,
    pub early_skips: u32,
    pub session_repeats: u32,
    pub last_heard: u64,
    pub rest_until: u64,
}

/// Per-artist return counter for "You keep coming back to ..." and affinity.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ArtistReturn {
    pub count: u32,
    pub last_positive: u64,
}

/// All recommendation state. `State` is a plain value so the engine can keep a
/// snapshot and replay the feedback log exactly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct State {
    pub candidates: BTreeMap<String, Candidate>,
    #[serde(skip)]
    pub seen_order: BTreeSet<(u64, String)>,
    #[serde(skip)]
    pub meta_bytes: usize,
    pub chart_days: BTreeMap<u64, ChartDay>,
    pub artists: BTreeMap<String, Affinity>,
    pub albums: BTreeMap<String, Affinity>,
    pub sources: BTreeMap<String, Affinity>,
    pub seeds: BTreeMap<String, Affinity>,
    pub songs: BTreeMap<String, Affinity>,
    pub positive_seeds: BTreeMap<String, SeedEntry>,
    pub cooccur: Cooccurrence,
    pub model: OnlineModel,
    pub last_heard: BTreeMap<String, u64>,
    pub disregarded: BTreeMap<String, u64>,
    pub artist_disregards: BTreeMap<String, Vec<u64>>,
    #[serde(default)]
    pub song_stats: BTreeMap<String, SongStats>,
    #[serde(default)]
    pub artist_returns: BTreeMap<String, ArtistReturn>,
    #[serde(default)]
    pub skip_streak: u32,
    #[serde(default)]
    pub last_skip_time: u64,
    pub events_seen: u64,
    pub next_event_id: u64,
    pub rng_seed: u64,
}

impl State {
    pub(crate) fn new(now: u64) -> Self {
        Self {
            candidates: BTreeMap::new(),
            seen_order: BTreeSet::new(),
            meta_bytes: 0,
            chart_days: BTreeMap::new(),
            artists: BTreeMap::new(),
            albums: BTreeMap::new(),
            sources: BTreeMap::new(),
            seeds: BTreeMap::new(),
            songs: BTreeMap::new(),
            positive_seeds: BTreeMap::new(),
            cooccur: Cooccurrence::default(),
            model: OnlineModel::new(now),
            last_heard: BTreeMap::new(),
            disregarded: BTreeMap::new(),
            artist_disregards: BTreeMap::new(),
            song_stats: BTreeMap::new(),
            artist_returns: BTreeMap::new(),
            skip_streak: 0,
            last_skip_time: 0,
            events_seen: 0,
            next_event_id: 1,
            rng_seed: DEFAULT_SEED,
        }
    }

    /// Rebuild the skipped caches after loading from disk.
    pub(crate) fn rebuild_caches(&mut self) {
        for c in self.candidates.values_mut() {
            let feats = features::static_features(&c.song, &c.source);
            c.features = feats;
        }
        self.seen_order = self.candidates.iter().map(|(id, c)| (c.last_seen, id.clone())).collect();
        self.meta_bytes = self.candidates.values().map(|c| estimate_candidate_bytes(&c.song)).sum();
        self.cooccur.rebuild_edge_count();
    }

    /// Observe a batch of candidates. Related and Radio entries in the same call
    /// form one list for co-occurrence.
    pub(crate) fn observe_candidates(&mut self, items: &[(SongRef, Source)], now: u64) {
        let mut groups: BTreeMap<(u8, String), Vec<String>> = BTreeMap::new();
        for (song, source) in items {
            self.observe_song(song, source, now);
            match source {
                Source::Related { seed } => {
                    groups.entry((0, seed.clone())).or_default().push(song.video_id.clone())
                }
                Source::Radio { seed } => {
                    groups.entry((1, seed.clone())).or_default().push(song.video_id.clone())
                }
                _ => {}
            }
        }
        for (_, ids) in groups {
            self.cooccur.observe_list(&ids);
        }
    }

    fn observe_song(&mut self, song: &SongRef, source: &Source, now: u64) {
        let id = song.video_id.clone();
        let new_bytes = estimate_candidate_bytes(song);
        let new_features = features::static_features(song, source);
        let existing =
            self.candidates.get(&id).map(|c| (estimate_candidate_bytes(&c.song), c.last_seen));
        if let Some((old_bytes, old_last_seen)) = existing {
            self.seen_order.remove(&(old_last_seen, id.clone()));
            if new_bytes > MAX_CANDIDATE_BYTES {
                if self.candidates.remove(&id).is_some() {
                    self.meta_bytes = self.meta_bytes.saturating_sub(old_bytes);
                }
                return;
            }
            self.meta_bytes = self.meta_bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
            if let Some(c) = self.candidates.get_mut(&id) {
                c.song = song.clone();
                c.source = source.clone();
                c.last_seen = now;
                c.seen = c.seen.saturating_add(1);
                c.features = new_features;
                if matches!(source, Source::NewRelease) {
                    c.trend.new_release = true;
                }
            }
            // The updated song is temporarily out of seen_order, so the budget loop
            // evicts other candidates first and can never pick it as a victim.
            while self.meta_bytes > MAX_CANDIDATE_BYTES {
                let Some((_, victim)) = self.seen_order.pop_first() else {
                    break;
                };
                if let Some(c) = self.candidates.remove(&victim) {
                    self.meta_bytes =
                        self.meta_bytes.saturating_sub(estimate_candidate_bytes(&c.song));
                }
            }
            if self.meta_bytes > MAX_CANDIDATE_BYTES {
                // Even alone, the re-observed metadata is larger than the budget.
                if let Some(c) = self.candidates.remove(&id) {
                    self.meta_bytes =
                        self.meta_bytes.saturating_sub(estimate_candidate_bytes(&c.song));
                }
                return;
            }
            self.seen_order.insert((now, id.clone()));
        } else {
            if new_bytes > MAX_CANDIDATE_BYTES {
                return;
            }
            while !self.candidates.is_empty()
                && (self.candidates.len() >= MAX_CANDIDATES
                    || self.meta_bytes.saturating_add(new_bytes) > MAX_CANDIDATE_BYTES)
            {
                self.evict_oldest_candidate();
            }
            if self.meta_bytes.saturating_add(new_bytes) > MAX_CANDIDATE_BYTES {
                return;
            }
            let mut candidate = Candidate {
                song: song.clone(),
                source: source.clone(),
                last_seen: now,
                seen: 1,
                trend: TrendInfo { first_seen: now, ..TrendInfo::default() },
                features: new_features,
            };
            if matches!(source, Source::NewRelease) {
                candidate.trend.new_release = true;
            }
            self.candidates.insert(id.clone(), candidate);
            self.seen_order.insert((now, id.clone()));
            self.meta_bytes = self.meta_bytes.saturating_add(new_bytes);
        }

        if let Source::Chart { rank, .. } = source {
            let chart_days = &mut self.chart_days;
            if let Some(c) = self.candidates.get_mut(&id) {
                trend::observe_chart_for(chart_days, &mut c.trend, &id, now, *rank);
            }
        }
    }

    fn evict_oldest_candidate(&mut self) {
        let Some((_, id)) = self.seen_order.pop_first() else {
            return;
        };
        if let Some(c) = self.candidates.remove(&id) {
            self.meta_bytes = self.meta_bytes.saturating_sub(estimate_candidate_bytes(&c.song));
        }
    }

    /// Source and trend bucket for a feedback event on `video_id` at `now`.
    pub(crate) fn feedback_context(&self, video_id: &str, now: u64) -> (Source, u8) {
        match self.candidates.get(video_id) {
            Some(c) => (c.source.clone(), trend::trend_bucket(trend::trend_score(&c.trend, now))),
            None => (Source::Library, 0),
        }
    }

    /// Apply one feedback event. Used both live and during log replay, so it must
    /// only depend on the event and the state (never on wall clock or observations).
    pub(crate) fn apply_event(&mut self, ev: &Event) {
        self.events_seen = self.events_seen.saturating_add(1);
        self.next_event_id = self.next_event_id.max(ev.id.0.saturating_add(1));

        match ev.feedback {
            Feedback::Disregard => self.mark_disregarded(&ev.song, ev.now),
            Feedback::NotInterested { on: true } => self.mark_disregarded(&ev.song, ev.now),
            Feedback::NotInterested { on: false } => {
                self.disregarded.remove(&ev.song.video_id);
            }
            _ => {}
        }

        if let Some(mut sig) = ev.feedback.listen_signal() {
            self.apply_listen_signal(ev, &mut sig);
        } else {
            self.skip_streak = 0;
            self.last_skip_time = 0;
            if let Some((target, weight)) = ev.feedback.direct_signal() {
                let signed = (2.0 * target - 1.0) * weight;
                self.apply_signal(ev, target, weight, signed);
            }
        }
    }

    fn apply_signal(&mut self, ev: &Event, target: f32, weight: f32, signed: f32) {
        let target = if target.is_finite() { target.clamp(0.0, 1.0) } else { 0.5 };
        let weight = if weight.is_finite() { weight.max(0.0) } else { 0.0 };
        let signed = if signed.is_finite() { signed } else { 0.0 };

        if signed != 0.0 {
            add_affinity(&mut self.songs, &ev.song.video_id, signed * 0.8, ev.now, MAX_SONGS);
            if signed > 0.2 {
                self.update_seed(&ev.song, signed, ev.now);
            } else if signed < -0.2 {
                self.penalize_seed(&ev.song.video_id, signed, ev.now);
            }
            for artist in &ev.song.artists {
                add_affinity(&mut self.artists, artist_key(artist), signed, ev.now, MAX_ARTISTS);
            }
            if let Some(album) = &ev.song.album {
                add_affinity(&mut self.albums, album_key(album), signed * 0.6, ev.now, MAX_ALBUMS);
            }
            add_affinity(
                &mut self.sources,
                ev.source.kind_str(),
                signed * 0.4,
                ev.now,
                MAX_SOURCES,
            );
            if let Some(seed) = ev.source.seed_key() {
                add_affinity(&mut self.seeds, seed, signed * 0.3, ev.now, MAX_SEEDS);
            }
        }
        if weight > 0.0 {
            let features = features::candidate_features(&ev.song, &ev.source, ev.trend_bucket);
            self.model.update(&features, target, weight, ev.now);
        }
    }

    fn apply_listen_signal(&mut self, ev: &Event, sig: &mut ListenSignal) {
        if sig.skip {
            if self.last_skip_time > 0
                && ev.now >= self.last_skip_time
                && ev.now - self.last_skip_time <= SKIP_RUN_WINDOW_SECS
            {
                self.skip_streak = self.skip_streak.saturating_add(1).max(1);
            } else {
                self.skip_streak = 1;
            }
            self.last_skip_time = ev.now;
            let run = skip_run_factor(self.skip_streak);
            sig.signed *= run;
            sig.target = crate::model::skip_target(sig.signed);
            sig.weight = crate::model::skip_weight(sig.signed);
        } else {
            self.skip_streak = 0;
            self.last_skip_time = 0;
        }

        let prev = self.song_stats.get(&ev.song.video_id).cloned().unwrap_or_default();
        let prev_last = prev.last_heard;
        let gap = ev.now.saturating_sub(prev_last);
        let later_day = prev_last > 0
            && ev.now > prev_last
            && gap >= 6 * 3_600
            && (ev.now / DAY_SECS) > (prev_last / DAY_SECS);
        let positive = !sig.skip && sig.signed > 0.0;
        let song_return = positive && later_day;

        let mut artist_return = false;
        if positive {
            for artist in &ev.song.artists {
                if self.record_artist_positive(artist_key(artist), ev.now) {
                    artist_return = true;
                }
            }
            if song_return {
                sig.signed += RETURN_BONUS_SONG;
                sig.weight = (sig.weight + 0.25).min(1.5);
                sig.target = (sig.target + 0.05).min(1.0);
            } else if artist_return {
                sig.signed += RETURN_BONUS_ARTIST;
                sig.weight = (sig.weight + 0.15).min(1.5);
                sig.target = (sig.target + 0.03).min(1.0);
            }
        }

        let same_session = positive
            && prev_last > 0
            && ev.now >= prev_last
            && ev.now.saturating_sub(prev_last) <= SESSION_GAP_SECS;
        let mut session_repeat_count = prev.session_repeats;
        if positive {
            if same_session {
                session_repeat_count = session_repeat_count.saturating_add(1);
                let factor = if session_repeat_count > SESSION_REPEAT_CAP {
                    0.0
                } else {
                    1.0 / (1.0 + 0.6 * session_repeat_count as f32)
                };
                sig.signed *= factor;
                sig.weight *= factor;
            } else {
                session_repeat_count = 0;
            }
        }

        if sig.signed < 0.0 {
            let damp = self.history_dampen(&ev.song, ev.now);
            sig.signed *= damp;
            if sig.skip {
                sig.target = crate::model::skip_target(sig.signed);
                sig.weight = crate::model::skip_weight(sig.signed);
            } else {
                sig.weight *= damp;
            }
        }

        if sig.heard {
            self.set_last_heard(&ev.song.video_id, ev.now);
        }
        {
            let stats = self.song_stats_entry_mut(&ev.song.video_id);
            stats.plays = stats.plays.saturating_add(1);
            if sig.finish {
                stats.finishes = stats.finishes.saturating_add(1);
            }
            if sig.skip {
                stats.skips = stats.skips.saturating_add(1);
            }
            stats.repeats = stats.repeats.saturating_add(u32::from(sig.repeats));
            if same_session && positive {
                stats.repeats = stats.repeats.saturating_add(1);
            }
            if song_return {
                stats.returns = stats.returns.saturating_add(1);
            }
            if positive {
                stats.session_repeats = session_repeat_count;
            }
            if sig.heard {
                stats.last_heard = ev.now;
            }
            if sig.early_skip {
                stats.early_skips = stats.early_skips.saturating_add(1);
                let rest = rest_secs(stats.early_skips);
                stats.rest_until = stats.rest_until.max(ev.now.saturating_add(rest));
            }
            if sig.finish || (!sig.skip && sig.signed > 0.3) {
                stats.early_skips = 0;
                stats.rest_until = 0;
            }
        }
        self.apply_signal(ev, sig.target, sig.weight, sig.signed);
    }

    fn history_dampen(&self, song: &SongRef, now: u64) -> f32 {
        let mut history = self.songs.get(&song.video_id).map_or(0.0, |a| a.decayed(now).max(0.0));
        for artist in &song.artists {
            let value =
                self.artists.get(artist_key(artist)).map_or(0.0, |a| a.decayed(now).max(0.0));
            if value > history {
                history = value;
            }
        }
        if history <= 0.0 { 1.0 } else { (1.0 / (1.0 + 0.8 * history)).clamp(0.12, 1.0) }
    }

    fn song_stats_entry_mut(&mut self, video_id: &str) -> &mut SongStats {
        if !self.song_stats.contains_key(video_id) && self.song_stats.len() >= MAX_SONG_STATS {
            if let Some(first) = self.song_stats.keys().next().cloned() {
                self.song_stats.remove(&first);
            }
        }
        self.song_stats.entry(video_id.to_string()).or_default()
    }

    fn record_artist_positive(&mut self, key: &str, now: u64) -> bool {
        if !self.artist_returns.contains_key(key) && self.artist_returns.len() >= MAX_ARTIST_RETURNS
        {
            if let Some(first) = self.artist_returns.keys().next().cloned() {
                self.artist_returns.remove(&first);
            }
        }
        let entry = self.artist_returns.entry(key.to_string()).or_default();
        let prev = entry.last_positive;
        let returned = prev > 0
            && now > prev
            && now.saturating_sub(prev) >= 6 * 3_600
            && (now / DAY_SECS) > (prev / DAY_SECS);
        if returned {
            entry.count = entry.count.saturating_add(1);
        }
        entry.last_positive = now;
        returned
    }

    fn set_last_heard(&mut self, video_id: &str, now: u64) {
        if let Some(t) = self.last_heard.get_mut(video_id) {
            *t = now;
            return;
        }
        if self.last_heard.len() >= MAX_LAST_HEARD {
            if let Some(first) = self.last_heard.keys().next().cloned() {
                self.last_heard.remove(&first);
            }
        }
        self.last_heard.insert(video_id.to_string(), now);
    }

    fn mark_disregarded(&mut self, song: &SongRef, now: u64) {
        if !self.disregarded.contains_key(&song.video_id) {
            if self.disregarded.len() >= MAX_DISREGARDED {
                if let Some(first) = self.disregarded.keys().next().cloned() {
                    self.disregarded.remove(&first);
                }
            }
            self.disregarded.insert(song.video_id.clone(), now);
        }
        let mut seen_keys: Vec<&str> = Vec::with_capacity(song.artists.len());
        for artist in &song.artists {
            let key = artist_key(artist);
            if seen_keys.contains(&key) {
                continue;
            }
            seen_keys.push(key);
            if !self.artist_disregards.contains_key(key)
                && self.artist_disregards.len() >= MAX_ARTIST_DISREGARDS
            {
                if let Some(first) = self.artist_disregards.keys().next().cloned() {
                    self.artist_disregards.remove(&first);
                }
            }
            let times = self.artist_disregards.entry(key.to_string()).or_default();
            times.push(now);
            if times.len() > MAX_DISREGARD_TIMES {
                let drop = times.len() - MAX_DISREGARD_TIMES;
                times.drain(..drop);
            }
        }
    }

    fn update_seed(&mut self, song: &SongRef, signed: f32, now: u64) {
        if let Some(seed) = self.positive_seeds.get_mut(&song.video_id) {
            seed.song = song.clone();
            seed.affinity.add(signed, now);
            return;
        }
        if self.positive_seeds.len() >= MAX_POSITIVE_SEEDS {
            let weakest = self
                .positive_seeds
                .iter()
                .min_by(|(ia, a), (ib, b)| {
                    a.affinity
                        .decayed(now)
                        .total_cmp(&b.affinity.decayed(now))
                        .then_with(|| ia.as_str().cmp(ib.as_str()))
                })
                .map(|(k, _)| k.clone());
            if let Some(key) = weakest {
                self.positive_seeds.remove(&key);
            }
        }
        self.positive_seeds.insert(
            song.video_id.clone(),
            SeedEntry { song: song.clone(), affinity: Affinity::new(signed, now) },
        );
    }

    fn penalize_seed(&mut self, video_id: &str, signed: f32, now: u64) {
        let remove = if let Some(seed) = self.positive_seeds.get_mut(video_id) {
            seed.affinity.add(signed, now);
            seed.affinity.decayed(now) <= 0.05
        } else {
            false
        };
        if remove {
            self.positive_seeds.remove(video_id);
        }
    }

    /// Remove a slice of observation data for the save-size guard. Returns false
    /// when nothing more can be trimmed. Feedback state is never trimmed.
    pub(crate) fn trim_for_size(&mut self) -> bool {
        let mut changed = false;
        let drop_candidates = (self.candidates.len() / 10).max(1);
        for _ in 0..drop_candidates {
            if self.candidates.is_empty() {
                break;
            }
            self.evict_oldest_candidate();
            changed = true;
        }
        let edges = self.cooccur.edge_count;
        if edges > 0 {
            self.cooccur.trim_edges((edges / 5).max(1));
            changed = true;
        }
        if self.chart_days.len() > 1
            && let Some(oldest) = self.chart_days.keys().next().copied()
        {
            self.chart_days.remove(&oldest);
            changed = true;
        }
        changed
    }
}

fn skip_run_factor(streak: u32) -> f32 {
    if streak <= SKIP_RUN_FREE { 1.0 } else { 1.0 / (1.0 + 0.5 * (streak - SKIP_RUN_FREE) as f32) }
}

fn rest_secs(early_skips: u32) -> u64 {
    match early_skips {
        0 => 0,
        1 => DAY_SECS,
        2 => 2 * DAY_SECS,
        3 => 4 * DAY_SECS,
        _ => 7 * DAY_SECS,
    }
}

fn estimate_candidate_bytes(song: &SongRef) -> usize {
    let mut n = 96 + song.video_id.len() + song.title.len();
    for (id, name) in &song.artists {
        n += 16 + id.as_ref().map_or(0, String::len) + name.len();
    }
    if let Some((id, name)) = &song.album {
        n += 12 + id.as_ref().map_or(0, String::len) + name.len();
    }
    n + song.artwork_url.as_ref().map_or(0, String::len)
}

fn add_affinity(map: &mut BTreeMap<String, Affinity>, key: &str, delta: f32, now: u64, cap: usize) {
    if delta == 0.0 || !delta.is_finite() {
        return;
    }
    match map.get_mut(key) {
        Some(a) => {
            a.add(delta, now);
            let remove = a.decayed(now).abs() < 1e-4;
            if remove {
                map.remove(key);
            }
        }
        None => {
            if map.len() >= cap {
                if let Some(first) = map.keys().next().cloned() {
                    map.remove(&first);
                }
            }
            map.insert(key.to_string(), Affinity::new(delta, now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Event, EventId, Feedback, ListenEnd, SongRef, Source};

    fn ev(id: u64, song: &SongRef, feedback: Feedback, now: u64) -> Event {
        Event {
            id: EventId(id),
            song: song.clone(),
            feedback,
            now,
            source: Source::Library,
            trend_bucket: 0,
        }
    }

    #[test]
    fn song_stats_counts_rest_and_bounds() {
        let mut state = State::new(1_000);
        let song = SongRef::new("s1", "Song", "Artist");
        state.apply_event(&ev(
            1,
            &song,
            Feedback::Listened {
                heard_secs: 200.0,
                duration_secs: 200.0,
                position: 1.0,
                repeats: 2,
                chosen: false,
                end: ListenEnd::Finished,
            },
            1_000,
        ));
        let stats = state.song_stats.get("s1").unwrap();
        assert_eq!(stats.plays, 1);
        assert_eq!(stats.finishes, 1);
        assert_eq!(stats.skips, 0);
        assert_eq!(stats.repeats, 2);
        assert_eq!(stats.last_heard, 1_000);

        state.apply_event(&ev(
            2,
            &song,
            Feedback::Listened {
                heard_secs: 5.0,
                duration_secs: 200.0,
                position: 0.025,
                repeats: 0,
                chosen: false,
                end: ListenEnd::Skipped,
            },
            1_010,
        ));
        let stats = state.song_stats.get("s1").unwrap();
        assert_eq!(stats.plays, 2);
        assert_eq!(stats.skips, 1);
        assert_eq!(stats.early_skips, 1);
        assert!(stats.rest_until > 1_010);

        // A later-day positive listen increments artist returns and resets rest.
        state.apply_event(&ev(
            3,
            &song,
            Feedback::Listened {
                heard_secs: 200.0,
                duration_secs: 200.0,
                position: 1.0,
                repeats: 0,
                chosen: false,
                end: ListenEnd::Finished,
            },
            1_010 + DAY_SECS,
        ));
        let stats = state.song_stats.get("s1").unwrap();
        assert_eq!(stats.finishes, 2);
        assert_eq!(stats.returns, 1);
        assert_eq!(stats.early_skips, 0);
        assert_eq!(stats.rest_until, 0);
        assert_eq!(state.artist_returns.get("Artist").unwrap().count, 1);

        for i in 0..(MAX_SONG_STATS as u64 + 25) {
            let other = SongRef::new(format!("x{i}"), "X", "Artist");
            state.apply_event(&ev(
                10 + i,
                &other,
                Feedback::Listened {
                    heard_secs: 1.0,
                    duration_secs: 100.0,
                    position: 0.01,
                    repeats: 0,
                    chosen: false,
                    end: ListenEnd::Skipped,
                },
                2_000 + i,
            ));
        }
        assert!(state.song_stats.len() <= MAX_SONG_STATS);
    }
}
