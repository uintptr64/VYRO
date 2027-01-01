//! Public data types of the recommendation engine, plus small helpers shared by the modules.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A song as the recommendation engine sees it. Only local metadata, never audio.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SongRef {
    /// YouTube video id.
    pub video_id: String,
    /// Song title.
    pub title: String,
    /// Artists, each with an optional channel/browse id and the display name.
    pub artists: Vec<(Option<String>, String)>,
    /// Album, optional id and display name.
    pub album: Option<(Option<String>, String)>,
    /// Duration in seconds when known.
    pub duration_secs: Option<u32>,
    /// Artwork URL when known.
    pub artwork_url: Option<String>,
    /// Explicit flag from the source metadata.
    pub explicit: bool,
}

impl SongRef {
    /// Convenience constructor for tests and simple callers.
    pub fn new(
        video_id: impl Into<String>,
        title: impl Into<String>,
        artist: impl Into<String>,
    ) -> Self {
        Self {
            video_id: video_id.into(),
            title: title.into(),
            artists: vec![(None, artist.into())],
            album: None,
            duration_secs: None,
            artwork_url: None,
            explicit: false,
        }
    }
}

/// Where a candidate was observed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Source {
    /// A related-video list for a seed video id.
    Related { seed: String },
    /// A radio list for a seed video id.
    Radio { seed: String },
    /// A chart list entry with its rank.
    Chart { list: String, rank: u32 },
    /// A new release shelf.
    NewRelease,
    /// A home shelf.
    Home { shelf: String },
    /// The user's library.
    Library,
}

impl Source {
    pub(crate) fn kind_str(&self) -> &'static str {
        match self {
            Source::Related { .. } => "related",
            Source::Radio { .. } => "radio",
            Source::Chart { .. } => "chart",
            Source::NewRelease => "new_release",
            Source::Home { .. } => "home",
            Source::Library => "library",
        }
    }

    /// Key used for the per-seed / per-list source affinity.
    pub(crate) fn seed_key(&self) -> Option<&str> {
        match self {
            Source::Related { seed } | Source::Radio { seed } => Some(seed.as_str()),
            Source::Chart { list, .. } => Some(list.as_str()),
            Source::Home { shelf } => Some(shelf.as_str()),
            Source::NewRelease | Source::Library => None,
        }
    }
}

/// How a listen ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ListenEnd {
    /// Ran to its end (or into a crossfade).
    Finished,
    /// User pressed next/previous.
    Skipped,
    /// User started something else.
    Replaced,
    /// App closed, playback stopped, error, or unknown.
    Stopped,
}

/// Feedback from the user or the player.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Feedback {
    /// Swipe right / approve: positive signal, the song stays in the queue.
    Approve,
    /// Swipe left / disregard: negative signal, the song leaves the queue and never returns.
    Disregard,
    /// Real YouTube like.
    Like,
    /// Removed a like.
    Unlike,
    /// Dislike.
    Dislike,
    /// Menu "Not interested": `on` adds the local suggestion ban, `false` clears it.
    NotInterested {
        /// Whether the song is marked not interested.
        on: bool,
    },
    /// Added to a playlist.
    AddToPlaylist,
    /// Added to the queue.
    Queue,
    /// A play; `listened` is the fraction of the song heard, 0..1.
    Play { listened: f32 },
    /// A skip; `at` is the fraction of the song reached, 0..1.
    Skip { at: f32 },
    /// A full-length preview finished.
    PreviewFull,
    /// One listen ended. `heard_secs` may exceed `duration_secs` when repeated.
    Listened {
        /// Seconds actually heard in this listen.
        heard_secs: f32,
        /// Track duration in seconds; 0 or negative when unknown.
        duration_secs: f32,
        /// Where playback ended as a fraction of the track, 0..1.
        position: f32,
        /// Extra full or near-full listens in the same session (repeat-one or restart).
        repeats: u16,
        /// True when the user chose this song, false for autoplay/auto queue.
        chosen: bool,
        /// How the listen ended.
        end: ListenEnd,
    },
}

impl Feedback {
    /// True for the two swipe decisions that `undo` can revert.
    pub(crate) fn is_decision(&self) -> bool {
        matches!(
            self,
            Feedback::Approve | Feedback::Disregard | Feedback::NotInterested { on: true }
        )
    }

    /// Clamp non-finite or negative listen inputs before they enter the event log.
    pub(crate) fn sanitized(self) -> Self {
        match self {
            Feedback::Play { listened } => Feedback::Play { listened: clamp01(listened) },
            Feedback::Skip { at } => Feedback::Skip { at: clamp01(at) },
            Feedback::Listened { heard_secs, duration_secs, position, repeats, chosen, end } => {
                Feedback::Listened {
                    heard_secs: sanitize_nonneg(heard_secs),
                    duration_secs: sanitize_nonneg(duration_secs),
                    position: clamp01(position),
                    repeats,
                    chosen,
                    end,
                }
            }
            other => other,
        }
    }

    /// Target label (0..1) and sample weight for explicit feedback that is not a
    /// listen. Listen events are handled by `Feedback::listen_signal`.
    pub(crate) fn direct_signal(&self) -> Option<(f32, f32)> {
        match self {
            Feedback::Approve => Some((1.0, 1.0)),
            Feedback::Disregard => Some((0.0, 1.0)),
            Feedback::Like => Some((1.0, 0.9)),
            Feedback::Unlike => Some((0.0, 0.5)),
            Feedback::Dislike => Some((0.0, 0.9)),
            Feedback::AddToPlaylist => Some((1.0, 0.7)),
            Feedback::Queue => Some((1.0, 0.5)),
            Feedback::PreviewFull => Some((1.0, 0.35)),
            Feedback::NotInterested { on: true } => Some((0.0, 1.0)),
            Feedback::NotInterested { on: false }
            | Feedback::Play { .. }
            | Feedback::Skip { .. }
            | Feedback::Listened { .. } => None,
        }
    }

    /// Smooth listen signal for `Listened` and the legacy `Play`/`Skip` events.
    pub(crate) fn listen_signal(&self) -> Option<ListenSignal> {
        match self {
            Feedback::Play { listened } => {
                let fraction = clamp01(*listened);
                let engagement = smoothstep(fraction);
                let signed = 0.85 * engagement;
                Some(ListenSignal {
                    signed,
                    target: 0.5 + 0.5 * engagement,
                    weight: 0.9 * engagement,
                    heard: fraction > 0.0,
                    finish: fraction >= 0.85,
                    skip: false,
                    early_skip: false,
                    repeats: 0,
                })
            }
            Feedback::Skip { at } => {
                let position = clamp01(*at);
                let signed = skip_signed(position, position, false, false);
                Some(ListenSignal {
                    signed,
                    target: skip_target(signed),
                    weight: skip_weight(signed),
                    heard: position > 0.02,
                    finish: false,
                    skip: true,
                    early_skip: signed < -0.15 && position < 0.5,
                    repeats: 0,
                })
            }
            Feedback::Listened { heard_secs, duration_secs, position, repeats, chosen, end } => {
                let heard = sanitize_nonneg(*heard_secs);
                let duration = sanitize_nonneg(*duration_secs);
                let pos = clamp01(*position);
                let fraction =
                    if duration > 0.0 { (heard / duration).clamp(0.0, 1.0) } else { pos };
                let engagement =
                    0.7 * smoothstep(fraction) + 0.3 * smoothstep(heard / SECONDS_SATURATION);
                let repeat_gain = 0.5 * (1.0 - 0.6_f32.powi(i32::from((*repeats).min(8))));
                match *end {
                    ListenEnd::Finished | ListenEnd::Stopped => {
                        let signed = 0.85 * engagement + repeat_gain;
                        let label = (engagement + 0.35 * repeat_gain).clamp(0.0, 1.0);
                        let weight = (0.9 * engagement + 0.25 * repeat_gain).min(1.4);
                        Some(ListenSignal {
                            signed,
                            target: 0.5 + 0.5 * label,
                            weight,
                            heard: heard > 0.0,
                            finish: matches!(*end, ListenEnd::Finished),
                            skip: false,
                            early_skip: false,
                            repeats: *repeats,
                        })
                    }
                    ListenEnd::Skipped | ListenEnd::Replaced => {
                        let signed = skip_signed(
                            pos,
                            fraction,
                            *chosen,
                            matches!(*end, ListenEnd::Replaced),
                        );
                        Some(ListenSignal {
                            signed,
                            target: skip_target(signed),
                            weight: skip_weight(signed),
                            heard: heard > 0.0,
                            finish: false,
                            skip: true,
                            early_skip: signed < -0.15 && pos < 0.5,
                            repeats: *repeats,
                        })
                    }
                }
            }
            _ => None,
        }
    }
}

/// A listen event converted to smooth affinity, model and bookkeeping signals.
pub(crate) struct ListenSignal {
    pub signed: f32,
    pub target: f32,
    pub weight: f32,
    pub heard: bool,
    pub finish: bool,
    pub skip: bool,
    pub early_skip: bool,
    pub repeats: u16,
}

const SECONDS_SATURATION: f32 = 60.0;

fn smoothstep(x: f32) -> f32 {
    let x = clamp01(x);
    x * x * (3.0 - 2.0 * x)
}

fn sanitize_nonneg(v: f32) -> f32 {
    if v.is_finite() { v.max(0.0) } else { 0.0 }
}

fn skip_signed(position: f32, heard_fraction: f32, chosen: bool, replaced: bool) -> f32 {
    let gap = (position - heard_fraction).max(0.0);
    let seek_factor = 1.0 - 0.9 * smoothstep(gap / 0.4);
    let early = 1.0 - smoothstep(position / 0.75);
    let late = smoothstep((position - 0.80) / 0.20);
    let mut signed = (-0.9 * early + 0.15 * late) * seek_factor;
    if replaced {
        signed *= 0.55;
    }
    if chosen && signed < 0.0 {
        signed *= 0.55;
    }
    signed
}

pub(crate) fn skip_target(signed: f32) -> f32 {
    (0.5 + 0.5 * signed.clamp(-1.0, 1.0)).clamp(0.0, 1.0)
}

pub(crate) fn skip_weight(signed: f32) -> f32 {
    0.05 + 0.95 * signed.abs().min(1.0)
}

fn clamp01(v: f32) -> f32 {
    if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
}

/// Why a song was recommended. Short text for the home slides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    /// Based on an artist or album affinity.
    BecauseYouLike(String),
    /// A song rising or high in the local chart snapshots.
    RisingInCharts,
    /// A new release.
    NewRelease,
    /// Similar to a song the user liked (item-item co-occurrence).
    SimilarTo(String),
    /// Exploration slot: the model is uncertain about this song.
    Exploration,
    /// Popular fallback when no stronger signal exists.
    Popular,
    /// The listener returned to this artist on later days.
    KeepComingBack(String),
}

impl Reason {
    /// Short display text, for example `"Because you like X"` or `"Rising in charts"`.
    pub fn text(&self) -> String {
        match self {
            Reason::BecauseYouLike(name) => format!("Because you like {name}"),
            Reason::RisingInCharts => "Rising in charts".to_string(),
            Reason::NewRelease => "New release".to_string(),
            Reason::SimilarTo(name) => format!("Similar to {name}"),
            Reason::Exploration => "New for you".to_string(),
            Reason::Popular => "Popular now".to_string(),
            Reason::KeepComingBack(name) => format!("You keep coming back to {name}"),
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

/// One recommendation with its score and short reason.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recommendation {
    /// The recommended song.
    pub song: SongRef,
    /// Ranking score; higher is better. Exploration picks carry their uncertainty bonus.
    pub score: f32,
    /// Short reason for the UI.
    pub reason: Reason,
}

/// Monotonic id of a feedback event.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EventId(pub u64);

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Bounded counters for diagnostics and tests.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// Feedback events processed over the life of the engine (including compacted ones).
    pub events_seen: u64,
    /// Feedback events currently kept in the replay log.
    pub events_logged: usize,
    /// Candidates currently stored.
    pub candidates: usize,
    /// Daily chart snapshots kept (at most 30).
    pub chart_days: usize,
    /// Chart entries across the kept days.
    pub chart_entries: usize,
    /// Artist, album, source, seed and song affinity entries.
    pub affinities: usize,
    /// Directed item-item co-occurrence edges.
    pub cooccur_edges: usize,
    /// Songs remembered as positive seeds.
    pub positive_seeds: usize,
    /// Permanently disregarded video ids kept.
    pub disregarded: usize,
    /// Online logistic regression updates.
    pub model_updates: u64,
    /// True when `undo` can revert a decision right now.
    pub can_undo: bool,
}

/// A feedback event kept in the replay log. It carries the candidate context it was
/// given at the time so replaying never depends on later candidate observations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Event {
    pub id: EventId,
    pub song: SongRef,
    pub feedback: Feedback,
    pub now: u64,
    pub source: Source,
    pub trend_bucket: u8,
}

/// Exact state saved when the event log after a decision gets too long: `state` is
/// the full state immediately before the latest Approve/Disregard.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct UndoCheckpoint {
    pub song: SongRef,
    pub feedback: Feedback,
    pub state: crate::state::State,
}

/// Artist key: the id when present, else the display name.
pub(crate) fn artist_key(artist: &(Option<String>, String)) -> &str {
    artist.0.as_deref().filter(|s| !s.is_empty()).unwrap_or(artist.1.as_str())
}

/// Album key: the id when present, else the display name.
pub(crate) fn album_key(album: &(Option<String>, String)) -> &str {
    album.0.as_deref().filter(|s| !s.is_empty()).unwrap_or(album.1.as_str())
}
