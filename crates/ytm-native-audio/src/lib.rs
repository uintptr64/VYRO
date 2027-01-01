#![allow(
    clippy::chunks_exact_to_as_chunks,
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::field_reassign_with_default,
    clippy::large_enum_variant,
    clippy::new_without_default,
    clippy::question_mark,
    clippy::redundant_locals,
    clippy::same_item_push,
    clippy::type_complexity,
    clippy::unnecessary_filter_map
)]

//! `ytm-native-audio` — opt-in native audio engine (Route C).
//!
//! Off by default in `ytm-app` (`native-audio` cargo feature); the official web
//! player stays the default and the fallback. The engine implements
//! [`ytm_core::PlayerBackend`] so the app can swap it in without touching the UI
//! or integrations.
//!
//! Modules:
//!
//! * [`resolver`] — the single seam for YouTube changes: client table, format
//!   selection, signed-out/signed-in requests, typed failure classification.
//! * [`script`] — sandboxed QuickJS player-script runner (exact YouTube HTTPS
//!   hosts, no cookies/host I/O, size/memory/stack/time limits, validated output).
//! * [`session`] — cookies and `SAPISIDHASH` only for exact HTTPS YouTube hosts;
//!   uses `ytm_api::Session` in memory, never logs or persists it.
//! * [`http`] / [`source`] — HTTPS transport and ranged streaming with bounded
//!   buffers; media requests never carry credentials.
//! * [`decode`] — Symphonia (MP4/AAC, WebM demux) + `rusty-opus` (Opus).
//! * [`sink`] — paced null sink and WASAPI through cpal on Windows (no file output).
//! * [`fallback`] — typed failure reporting and hand-off to the web player at the
//!   same position, with stop-on-block and no retry storms.
//! * [`engine`] / [`backend`] — queue, preloading one next track, and the
//!   `PlayerBackend` trait implementation.
//!
//! Limits baked into this crate: no DRM circumvention, no formats beyond the
//! account's entitlement, no attestation/PO token generation or replay, no bot
//! check / CAPTCHA / age / region workaround, signed-out by default, no download
//! or save feature.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

mod activity;
pub mod backend;
pub mod check;
pub mod premium;
mod solver_helper;
pub use solver_helper::{run_solver_helper_if_asked, use_solver_helper};
pub mod config;
pub mod decode;
pub mod engine;
pub mod error;
pub mod fallback;
mod hls;
pub mod http;
pub mod loudness;
pub mod metrics;
mod mix;
mod mp4;
mod player;
pub mod quality;
pub mod resample;
pub mod resolver;
pub mod script;
pub mod session;
pub mod sink;
pub mod source;
pub mod stretch;
mod trace;
pub mod transition;
mod upgrade;
mod wsola;

pub use backend::NativeAudioBackend;
pub use config::{AccountMode, NativeAudioConfig, OutputConfig, PolitenessConfig};
pub use engine::{NativeAudioEngine, NowPlayingAudio};
pub use error::{FailureReason, NativeAudioError, ResolutionError};
pub use fallback::{FallbackRequest, RecordingHandoff, WebPlayerHandoff};
pub use loudness::{LoudnessSetting, LoudnessStatus, TrackLoudness};
pub use metrics::{MetricsSnapshot, PlaybackMetrics};
pub use resolver::{ResolvedStream, StreamResolver};
pub use script::{
    CipherCandidate, PlayerScript, ScriptError, ScriptLimits, ScriptSolver, Solutions,
};
