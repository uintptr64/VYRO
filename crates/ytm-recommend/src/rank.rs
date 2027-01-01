//! Candidate scoring, mix, MMR diversity, caps, cooldowns and exploration.

use crate::learner::{Affinity, decay_factor, sigmoid};
use crate::model::{Reason, Recommendation, SongRef, artist_key};
use crate::rng::{FastMap, FastSet, Rng, mix64};
use crate::state::{Candidate, State};
use crate::trend;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub(crate) const HEARD_WINDOW_SECS: u64 = 86_400;
pub(crate) const ARTIST_COOLDOWN_SECS: u64 = 7 * 86_400;
const MAX_ARTIST_PER_10: usize = 2;
const MMR_LAMBDA: f32 = 0.35;
const EXPLORE_FRACTION: f32 = 0.20;
const EXPLORE_WEIGHT: f32 = 0.06;
const SEED_LIMIT: usize = 12;
/// Greedy MMR/caps only need to consider the best candidates; the pool is much
/// larger than any returned list and a full-scan fallback keeps cap handling exact.
const EXPLOIT_POOL: usize = 512;
const EXPLORE_POOL: usize = 384;

fn decayed_map<'a>(
    map: &'a BTreeMap<String, Affinity>,
    now: u64,
    cache: &mut FastMap<u64, f32>,
) -> FastMap<&'a str, f32> {
    let mut out: FastMap<&'a str, f32> = FastMap::default();
    for (key, aff) in map {
        let factor = *cache.entry(aff.last).or_insert_with(|| decay_factor(aff.last, now));
        out.insert(key.as_str(), aff.score * factor);
    }
    out
}

fn artist_keys(song: &SongRef) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::with_capacity(song.artists.len());
    for artist in &song.artists {
        let key = artist_key(artist);
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

fn artist_cap_ok(candidate: &Candidate, recent: &[Vec<&str>]) -> bool {
    for artist in &candidate.song.artists {
        let key = artist_key(artist);
        let mut count = 0usize;
        for keys in recent.iter().rev().take(10) {
            if keys.contains(&key) {
                count += 1;
            }
        }
        if count >= MAX_ARTIST_PER_10 {
            return false;
        }
    }
    true
}

fn similarity(a: &Candidate, b: &Candidate) -> f32 {
    for aa in &a.song.artists {
        let ak = artist_key(aa);
        for ba in &b.song.artists {
            if ak == artist_key(ba) {
                return 1.0;
            }
        }
    }
    if let (Some((aid, aname)), Some((bid, bname))) = (&a.song.album, &b.song.album) {
        let ak = aid.as_deref().filter(|s| !s.is_empty()).unwrap_or(aname.as_str());
        let bk = bid.as_deref().filter(|s| !s.is_empty()).unwrap_or(bname.as_str());
        if ak == bk {
            return 0.5;
        }
    }
    if a.source.seed_key().is_some() && a.source.seed_key() == b.source.seed_key() {
        return 0.25;
    }
    0.0
}

struct Scored<'a> {
    id: &'a str,
    cand: &'a Candidate,
    base: f32,
    uncertainty: f32,
    trend: f32,
    top_artist_name: Option<&'a str>,
    top_artist_aff: f32,
    top_album_name: Option<&'a str>,
    top_album_aff: f32,
    cooc_seed: Option<&'a str>,
    cooc_contrib: f32,
    top_return_artist: Option<&'a str>,
    top_artist_returns: u32,
    jitter: f32,
    selected: bool,
    penalty: f32,
}

fn exploration_key(sc: &Scored<'_>) -> f32 {
    let novelty = 1.0 / (1.0 + 0.01 * sc.cand.seen.min(100) as f32);
    sc.uncertainty * novelty + 0.02 * sc.jitter
}

fn is_better(
    scored: &[Scored<'_>],
    candidate: usize,
    value: f32,
    best: Option<(usize, f32)>,
) -> bool {
    match best {
        None => true,
        Some((best_idx, best_value)) => match value.total_cmp(&best_value) {
            Ordering::Greater => true,
            Ordering::Equal => scored[candidate].id < scored[best_idx].id,
            Ordering::Less => false,
        },
    }
}

fn pick_penalty(scored: &[Scored<'_>], idx: usize, picks: &[(usize, bool, f32)]) -> f32 {
    let mut penalty = 0.0;
    for &(j, _, _) in picks {
        let sim = similarity(scored[idx].cand, scored[j].cand);
        if sim > penalty {
            penalty = sim;
        }
    }
    penalty
}

/// Rank candidates for the user. Read-only and deterministic for a given state and time.
pub(crate) fn recommend(
    state: &State,
    n: usize,
    exclude: &HashSet<String>,
    now: u64,
) -> Vec<Recommendation> {
    if n == 0 {
        return Vec::new();
    }

    // Co-occurrence influence from the strongest positive seeds.
    let mut seed_list: Vec<(&str, f32)> = state
        .positive_seeds
        .iter()
        .filter(|(id, _)| !state.disregarded.contains_key(*id))
        .map(|(id, s)| (id.as_str(), s.affinity.decayed(now)))
        .filter(|(_, score)| *score > 0.01)
        .collect();
    seed_list.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    seed_list.truncate(SEED_LIMIT);

    let mut influence: FastMap<&str, f32> = FastMap::default();
    let mut influence_seed: FastMap<&str, (&str, f32)> = FastMap::default();
    for (seed_id, weight) in &seed_list {
        let Some(neighbors) = state.cooccur.neighbors.get(*seed_id) else {
            continue;
        };
        for (other, _raw) in neighbors {
            let cosine = state.cooccur.cosine(seed_id, other.as_str());
            let contrib = *weight * cosine;
            if contrib <= 0.0 {
                continue;
            }
            *influence.entry(other.as_str()).or_insert(0.0) += contrib;
            let best = influence_seed.entry(other.as_str()).or_insert((*seed_id, 0.0));
            if contrib > best.1 {
                *best = (*seed_id, contrib);
            }
        }
    }

    // Decayed affinities once per recommend, then fast lookup maps for candidates.
    let mut decay_cache: FastMap<u64, f32> = FastMap::default();
    let artist_scores = decayed_map(&state.artists, now, &mut decay_cache);
    let album_scores = decayed_map(&state.albums, now, &mut decay_cache);
    let source_scores = decayed_map(&state.sources, now, &mut decay_cache);
    let seed_scores = decayed_map(&state.seeds, now, &mut decay_cache);
    let song_scores = decayed_map(&state.songs, now, &mut decay_cache);

    // Filter sets once per recommend.
    let mut heard_ids: FastSet<&str> = FastSet::default();
    for (id, t) in &state.last_heard {
        if now.saturating_sub(*t) < HEARD_WINDOW_SECS {
            heard_ids.insert(id.as_str());
        }
    }
    let mut disregarded_ids: FastSet<&str> = FastSet::default();
    for id in state.disregarded.keys() {
        disregarded_ids.insert(id.as_str());
    }
    let mut blocked_artists: FastSet<&str> = FastSet::default();
    for (artist, times) in &state.artist_disregards {
        let recent =
            times.iter().filter(|&&t| now.saturating_sub(t) < ARTIST_COOLDOWN_SECS).count();
        if recent >= 2 {
            blocked_artists.insert(artist.as_str());
        }
    }
    let mut resting_ids: FastSet<&str> = FastSet::default();
    for (id, stats) in &state.song_stats {
        if stats.rest_until > now {
            resting_ids.insert(id.as_str());
        }
    }
    let mut return_scores: FastMap<&str, (u32, f32)> = FastMap::default();
    for (key, entry) in &state.artist_returns {
        if entry.count > 0 {
            let bonus = 0.10 * (1.0 + entry.count as f32).ln();
            return_scores.insert(key.as_str(), (entry.count, bonus));
        }
    }
    let heard_active = !heard_ids.is_empty();
    let disregarded_active = !disregarded_ids.is_empty();
    let blocked_active = !blocked_artists.is_empty();
    let resting_active = !resting_ids.is_empty();
    let returns_active = !return_scores.is_empty();
    let exclude_active = !exclude.is_empty();

    let cold = state.model.updates == 0
        && state.artists.is_empty()
        && state.albums.is_empty()
        && state.positive_seeds.is_empty();
    let (trend_w, taste_w, model_w) = if cold { (1.0, 0.2, 0.0) } else { (0.55, 1.0, 0.45) };

    let mut rng = Rng::new(mix64(state.rng_seed ^ state.events_seen ^ now));
    let scorer = state.model.scorer_at(now);
    let mut scored: Vec<Scored<'_>> = Vec::with_capacity(state.candidates.len());
    for (id, candidate) in &state.candidates {
        if exclude_active && exclude.contains(id) {
            continue;
        }
        if disregarded_active && disregarded_ids.contains(id.as_str()) {
            continue;
        }
        if blocked_active {
            let mut blocked = false;
            for artist in &candidate.song.artists {
                if blocked_artists.contains(artist_key(artist)) {
                    blocked = true;
                    break;
                }
            }
            if blocked {
                continue;
            }
        }
        if heard_active && heard_ids.contains(id.as_str()) {
            continue;
        }
        if resting_active && resting_ids.contains(id.as_str()) {
            continue;
        }
        let jitter = rng.next_f32();

        let trend_score = trend::trend_score(&candidate.trend, now);

        let mut artist_sum = 0.0;
        let mut artist_n = 0usize;
        let mut top_artist_name: Option<&str> = None;
        let mut top_artist_aff = f32::NEG_INFINITY;
        let mut top_return_artist: Option<&str> = None;
        let mut top_artist_returns = 0u32;
        let mut return_bonus = 0.0f32;
        for artist in &candidate.song.artists {
            let key = artist_key(artist);
            let val = artist_scores.get(key).copied().unwrap_or(0.0);
            artist_sum += val;
            artist_n += 1;
            if val > top_artist_aff {
                top_artist_aff = val;
                top_artist_name = Some(artist.1.as_str());
            }
            if returns_active {
                if let Some(&(count, bonus)) = return_scores.get(key) {
                    if count > top_artist_returns {
                        top_artist_returns = count;
                        top_return_artist = Some(artist.1.as_str());
                    }
                    if bonus > return_bonus {
                        return_bonus = bonus;
                    }
                }
            }
        }
        if artist_n == 0 {
            top_artist_aff = 0.0;
        }
        let artist_aff = if artist_n > 0 { artist_sum / artist_n as f32 } else { 0.0 };

        let (album_aff, top_album_name) = match &candidate.song.album {
            Some((id, name)) => {
                let key = id.as_deref().filter(|s| !s.is_empty()).unwrap_or(name.as_str());
                (album_scores.get(key).copied().unwrap_or(0.0), Some(name.as_str()))
            }
            None => (0.0, None),
        };
        let source_aff = source_scores.get(candidate.source.kind_str()).copied().unwrap_or(0.0);
        let seed_aff = candidate
            .source
            .seed_key()
            .map_or(0.0, |key| seed_scores.get(key).copied().unwrap_or(0.0));
        let song_aff = song_scores.get(id.as_str()).copied().unwrap_or(0.0);
        let cooc_raw = influence.get(id.as_str()).copied().unwrap_or(0.0);
        let cooc_norm = cooc_raw / (1.0 + cooc_raw);
        let taste_raw = artist_aff
            + 0.6 * album_aff
            + 0.4 * source_aff
            + 0.3 * seed_aff
            + 0.5 * song_aff
            + 0.8 * cooc_norm
            + return_bonus;
        let taste = taste_raw / (1.0 + taste_raw.abs());

        let feats = candidate.features.with_trend(trend::trend_bucket(trend_score));
        let (logit, uncertainty) = scorer.scores(&feats);
        let model_score = 2.0 * sigmoid(logit) - 1.0;
        let unc_norm = (uncertainty * 0.1).clamp(0.0, 1.0);
        let base = trend_w * trend_score
            + taste_w * taste
            + model_w * model_score
            + EXPLORE_WEIGHT * unc_norm;

        let (cooc_seed, cooc_contrib) = match influence_seed.get(id.as_str()) {
            Some((seed, contrib)) if *contrib > 0.02 => (Some(*seed), *contrib),
            _ => (None, 0.0),
        };

        scored.push(Scored {
            id: id.as_str(),
            cand: candidate,
            base,
            uncertainty,
            trend: trend_score,
            top_artist_name,
            top_artist_aff: if top_artist_aff.is_finite() { top_artist_aff } else { 0.0 },
            top_album_name,
            top_album_aff: album_aff,
            cooc_seed,
            cooc_contrib,
            top_return_artist,
            top_artist_returns,
            jitter,
            selected: false,
            penalty: 0.0,
        });
    }

    let explore_slots = if n < 5 { 0 } else { ((n as f32) * EXPLORE_FRACTION).round() as usize };
    let exploit_slots = n.saturating_sub(explore_slots);
    let mut picks: Vec<(usize, bool, f32)> = Vec::with_capacity(n);
    let mut recent_artists: Vec<Vec<&str>> = Vec::new();

    // Build small pools with select_nth instead of sorting or scanning all candidates
    // for every greedy pick.
    let mut exploit_pool: Vec<usize> = (0..scored.len()).collect();
    if exploit_pool.len() > EXPLOIT_POOL {
        let nth = EXPLOIT_POOL - 1;
        exploit_pool.select_nth_unstable_by(nth, |&a, &b| {
            let sa = scored[a].base + scored[a].jitter * 0.0005;
            let sb = scored[b].base + scored[b].jitter * 0.0005;
            sb.total_cmp(&sa).then_with(|| scored[a].id.cmp(scored[b].id))
        });
        exploit_pool.truncate(EXPLOIT_POOL);
    }
    let mut explore_pool: Vec<usize> = Vec::new();
    if explore_slots > 0 {
        explore_pool.reserve(scored.len());
        explore_pool.extend(0..scored.len());
        if explore_pool.len() > EXPLORE_POOL {
            let nth = EXPLORE_POOL - 1;
            explore_pool.select_nth_unstable_by(nth, |&a, &b| {
                let ka = exploration_key(&scored[a]);
                let kb = exploration_key(&scored[b]);
                kb.total_cmp(&ka).then_with(|| scored[a].id.cmp(scored[b].id))
            });
            explore_pool.truncate(EXPLORE_POOL);
        }
    }

    for _ in 0..exploit_slots {
        let mut best: Option<(usize, f32)> = None;
        for &i in &exploit_pool {
            let sc = &scored[i];
            if sc.selected || !artist_cap_ok(sc.cand, &recent_artists) {
                continue;
            }
            let adj = sc.base - MMR_LAMBDA * sc.penalty + sc.jitter * 0.0005;
            if is_better(&scored, i, adj, best) {
                best = Some((i, adj));
            }
        }
        if best.is_none() && exploit_pool.len() < scored.len() {
            for (i, sc) in scored.iter().enumerate() {
                if sc.selected || !artist_cap_ok(sc.cand, &recent_artists) {
                    continue;
                }
                let penalty = pick_penalty(&scored, i, &picks);
                let adj = sc.base - MMR_LAMBDA * penalty + sc.jitter * 0.0005;
                if is_better(&scored, i, adj, best) {
                    best = Some((i, adj));
                }
            }
        }
        let Some((i, adj)) = best else {
            break;
        };
        select(&mut scored, i, &mut recent_artists, &exploit_pool);
        picks.push((i, false, adj));
    }

    let mut explore_picked = 0usize;
    while picks.len() < n && explore_picked < explore_slots {
        let mut best: Option<(usize, f32)> = None;
        for &i in &explore_pool {
            let sc = &scored[i];
            if sc.selected || !artist_cap_ok(sc.cand, &recent_artists) {
                continue;
            }
            let key = exploration_key(sc);
            if is_better(&scored, i, key, best) {
                best = Some((i, key));
            }
        }
        if best.is_none() && explore_pool.len() < scored.len() {
            for (i, sc) in scored.iter().enumerate() {
                if sc.selected || !artist_cap_ok(sc.cand, &recent_artists) {
                    continue;
                }
                let key = exploration_key(sc);
                if is_better(&scored, i, key, best) {
                    best = Some((i, key));
                }
            }
        }
        let Some((i, _)) = best else {
            break;
        };
        let score = scored[i].base + EXPLORE_WEIGHT * scored[i].uncertainty;
        mark_selected(&mut scored, i, &mut recent_artists);
        picks.push((i, true, score));
        explore_picked += 1;
    }

    picks
        .into_iter()
        .map(|(i, explore, score)| {
            let sc = &scored[i];
            let reason = build_reason(sc, explore, state, cold);
            Recommendation {
                song: sc.cand.song.clone(),
                score: if score.is_finite() { score } else { 0.0 },
                reason,
            }
        })
        .collect()
}

fn mark_selected<'a>(scored: &mut [Scored<'a>], idx: usize, recent: &mut Vec<Vec<&'a str>>) {
    let cand = scored[idx].cand;
    scored[idx].selected = true;
    recent.push(artist_keys(&cand.song));
}

fn select<'a>(
    scored: &mut [Scored<'a>],
    idx: usize,
    recent: &mut Vec<Vec<&'a str>>,
    penalty_targets: &[usize],
) {
    mark_selected(scored, idx, recent);
    let chosen = scored[idx].cand;
    for &j in penalty_targets {
        if j == idx || scored[j].selected {
            continue;
        }
        let sim = similarity(chosen, scored[j].cand);
        if sim > scored[j].penalty {
            scored[j].penalty = sim;
        }
    }
}

/// Returns to an artist before the reason says so; the ranking bonus starts at one.
const KEEP_COMING_BACK_FROM: u32 = 3;

fn build_reason(sc: &Scored<'_>, explore: bool, state: &State, cold: bool) -> Reason {
    if explore {
        return Reason::Exploration;
    }
    let artist_pos = sc.top_artist_aff.max(0.0);
    let album_pos = sc.top_album_aff.max(0.0);

    if cold {
        if sc.cand.trend.new_release && sc.cand.trend.current_rank == 0 {
            return Reason::NewRelease;
        }
        if sc.trend >= 0.08 {
            return Reason::RisingInCharts;
        }
        return Reason::Popular;
    }

    if sc.top_artist_returns >= KEEP_COMING_BACK_FROM
        && artist_pos > 0.10
        && let Some(name) = sc.top_return_artist
    {
        return Reason::KeepComingBack(name.to_string());
    }
    if let Some(name) = sc.top_artist_name
        && artist_pos > 0.18
        && artist_pos >= sc.trend * 0.45
        && artist_pos >= album_pos * 0.5
    {
        return Reason::BecauseYouLike(name.to_string());
    }
    if let Some(name) = sc.top_album_name
        && album_pos > 0.20
        && album_pos * 0.6 >= artist_pos * 0.8
    {
        return Reason::BecauseYouLike(name.to_string());
    }
    if sc.cooc_contrib > 0.05
        && let Some(seed_id) = sc.cooc_seed
        && let Some(seed) = state.positive_seeds.get(seed_id)
    {
        return Reason::SimilarTo(seed.song.title.clone());
    }
    if sc.trend >= 0.15 {
        if sc.cand.trend.new_release && sc.cand.trend.current_rank == 0 {
            return Reason::NewRelease;
        }
        return Reason::RisingInCharts;
    }
    if let Some(name) = sc.top_artist_name
        && artist_pos > 0.05
    {
        return Reason::BecauseYouLike(name.to_string());
    }
    if sc.trend >= 0.08 {
        return Reason::RisingInCharts;
    }
    Reason::Popular
}

/// Songs the app should ask related/radio for: strongest positive seeds first, then
/// top trend candidates during cold start.
pub(crate) fn seeds(state: &State, n: usize, now: u64) -> Vec<SongRef> {
    if n == 0 {
        return Vec::new();
    }
    let mut ranked: Vec<(&str, f32)> = state
        .positive_seeds
        .iter()
        .filter(|(id, _)| !state.disregarded.contains_key(*id))
        .map(|(id, s)| (id.as_str(), s.affinity.decayed(now)))
        .filter(|(_, score)| *score > 0.01)
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<SongRef> = Vec::new();
    for (id, _) in ranked {
        if out.len() >= n {
            return out;
        }
        if let Some(seed) = state.positive_seeds.get(id) {
            if seen.insert(id.to_string()) {
                out.push(seed.song.clone());
            }
        }
    }
    if out.len() < n {
        let mut trend: Vec<(&str, f32)> = state
            .candidates
            .iter()
            .filter(|(id, _)| !seen.contains(*id) && !state.disregarded.contains_key(*id))
            .map(|(id, c)| (id.as_str(), trend::trend_score(&c.trend, now)))
            .collect();
        trend.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        for (id, _) in trend {
            if out.len() >= n {
                break;
            }
            if let Some(c) = state.candidates.get(id)
                && seen.insert(id.to_string())
            {
                out.push(c.song.clone());
            }
        }
    }
    out
}
