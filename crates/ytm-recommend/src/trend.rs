//! Daily chart snapshots and the local trend score.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// At most 30 daily snapshots are kept.
pub(crate) const MAX_CHART_DAYS: usize = 30;
/// Bounded entries per day, keeping the best ranks. Bounds the file and memory.
pub(crate) const MAX_CHART_ENTRIES_PER_DAY: usize = 200;
pub(crate) const DAY_SECS: u64 = 86_400;

/// One chart snapshot: best rank per video id across the lists seen that day.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub(crate) struct ChartDay {
    pub entries: BTreeMap<String, ChartEntry>,
}

/// A song's best chart placement in a day.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ChartEntry {
    pub rank: u32,
}

/// Trend information kept on a candidate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub(crate) struct TrendInfo {
    /// Best rank on the latest day this song was charted, 0 when not charted today.
    pub current_rank: u32,
    /// Positive when the song moved up (prev_rank - current_rank).
    pub rank_change: i32,
    /// Number of days on chart in the kept window.
    pub days_on_chart: u32,
    /// Day number of the latest chart observation.
    pub last_chart_day: u64,
    /// True when the song was absent on the previous day.
    pub new_entry: bool,
    /// True when observed from a new-release source.
    pub new_release: bool,
    /// Unix seconds when the song was first observed by the engine.
    pub first_seen: u64,
}

/// Record a chart observation for `video_id` in the day snapshot and in `info`.
/// Returns true when the day snapshot accepted it.
pub(crate) fn observe_chart_for(
    chart_days: &mut BTreeMap<u64, ChartDay>,
    info: &mut TrendInfo,
    video_id: &str,
    now: u64,
    rank: u32,
) -> bool {
    let rank = rank.max(1);
    let day = now / DAY_SECS + 1;

    let accepted;
    let today_rank;
    {
        let day_map = chart_days.entry(day).or_default();
        if let Some(existing) = day_map.entries.get_mut(video_id) {
            if rank < existing.rank {
                existing.rank = rank;
            }
            accepted = true;
            today_rank = existing.rank;
        } else if day_map.entries.len() < MAX_CHART_ENTRIES_PER_DAY {
            day_map.entries.insert(video_id.to_string(), ChartEntry { rank });
            accepted = true;
            today_rank = rank;
        } else {
            accepted = false;
            today_rank = 0;
        }
    }

    if !accepted {
        return false;
    }

    let prev_rank = if day > 1 {
        chart_days
            .get(&(day - 1))
            .and_then(|d| d.entries.get(video_id))
            .map(|e| e.rank)
            .unwrap_or(0)
    } else {
        0
    };

    info.current_rank = today_rank;
    info.rank_change = if prev_rank > 0 { prev_rank as i32 - today_rank as i32 } else { 0 };
    info.new_entry = prev_rank == 0;
    if info.last_chart_day < day {
        info.days_on_chart = info.days_on_chart.saturating_add(1).min(MAX_CHART_DAYS as u32);
        info.last_chart_day = day;
    }
    if info.first_seen == 0 {
        info.first_seen = now;
    }

    // Drop the oldest days beyond the 30-day window.
    while chart_days.len() > MAX_CHART_DAYS {
        let Some(oldest) = chart_days.keys().next().copied() else {
            break;
        };
        chart_days.remove(&oldest);
    }
    true
}

/// Trend score in roughly 0..1.5 from chart placement, movement, age on chart,
/// new-entry bonus and release recency.
pub(crate) fn trend_score(info: &TrendInfo, now: u64) -> f32 {
    let mut s = 0.0;
    if info.current_rank > 0 {
        let rank = info.current_rank as f32;
        s += 0.55 / (1.0 + 0.12 * rank);
        s += (info.rank_change as f32 / 20.0).clamp(-0.25, 0.35) * 0.35;
        s += (info.days_on_chart.min(MAX_CHART_DAYS as u32) as f32 / MAX_CHART_DAYS as f32) * 0.15;
        if info.new_entry {
            s += 0.15;
        }
    }
    if info.new_release {
        let age_days = now.saturating_sub(info.first_seen) as f32 / DAY_SECS as f32;
        s += 0.35 * (-age_days / 14.0).exp();
    }
    s.clamp(0.0, 1.5)
}

/// Bucket for the hashed model feature: 0 none, 1 low, 2 mid, 3 high.
pub(crate) fn trend_bucket(score: f32) -> u8 {
    if score < 0.08 {
        0
    } else if score < 0.30 {
        1
    } else if score < 0.60 {
        2
    } else {
        3
    }
}
