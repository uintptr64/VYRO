//! `ytm-lyrics` — timed and plain lyrics: fetch, parse, cache, cancel and look up (spec §11.10,
//! F204–F205).
//!
//! The original injected a script into the YouTube Music page that did an anonymous
//! `POST /youtubei/v1/browse` with `clientName: "ANDROID_MUSIC"`, `clientVersion: "7.12.5"`,
//! read `timedLyricsModel.lyricsData.{timedLyricsData, sourceMessage}` and rendered each line
//! with `data-start-ms` / `data-end-ms`. Rendering is not this crate's job; everything up to
//! the pixels is:
//!
//! * [`fetch`] — the anonymous HTTP call ([`LyricsClient`]) with a timeout, a body-size cap
//!   and cooperative cancellation ([`CancelToken`]);
//! * [`parse`] — the envelope walk, returning [`Lyrics::Timed`] when lines carry a `cueRange`
//!   and [`Lyrics::Plain`] when they do not (the original wrote `NaN` timing into the DOM for
//!   plain lyrics and nothing ever highlighted), and `Ok(None)` for "Lyrics not available";
//! * [`cache`] — a bounded LRU ([`LyricsCache`]) that also remembers "no lyrics" for a while,
//!   so repeated tab switches do not hammer an endpoint that is anonymous and fragile;
//! * [`service`] — [`LyricsService`], which owns the current request, cancels it when the
//!   track changes and publishes exactly one [`LyricsEvent`] per generation, so a slow answer
//!   for the previous track can never overwrite the new one;
//! * [`model`] — [`Lyrics`], [`TimedLyrics`], [`PlainLyrics`], and the pure active-line lookup
//!   ([`TimedLyrics::active_line`]) every renderer should use.
//!
//! The main screen may be a webview or a native UI: nothing here assumes either, and the
//! active line is a pure function of `(lyrics, position_ms)`.
//!
//! # Deviation from the original
//!
//! The original fetched from the page's own origin, so the request carried the user's
//! `music.youtube.com` cookies (an "anonymous" API call made from a logged-in page). A native
//! client has no such session; this one sends no cookies at all, which is what the endpoint
//! expects from the Android Music client. Tracks whose lyrics are public work; the request body
//! and headers are otherwise the original's.
//!
//! # Example
//!
//! ```
//! use ytm_lyrics::{Lyrics, TimedLyrics, LyricLine};
//!
//! let timed = TimedLyrics {
//!     video_id: "abc".into(),
//!     source: Some("Source: Musixmatch".into()),
//!     lines: vec![
//!         LyricLine { text: "first".into(), start_ms: 0, end_ms: 1_000 },
//!         LyricLine { text: "second".into(), start_ms: 1_000, end_ms: 2_000 },
//!     ],
//! };
//! let lyrics = Lyrics::Timed(timed);
//! assert_eq!(lyrics.active_line(1_200).map(|line| line.text.as_str()), Some("second"));
//! assert_eq!(lyrics.active_index(0), Some(0));
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod cache;
pub mod fetch;
pub mod model;
pub mod parse;
pub mod service;

pub use cache::{CacheLimits, CacheLookup, LyricsCache};
pub use fetch::{
    BROWSE_PATH, CLIENT_NAME, CLIENT_VERSION, CancelToken, DEFAULT_BASE_URL,
    DEFAULT_MAX_BODY_BYTES, DEFAULT_TIMEOUT, LyricsClient, LyricsConfig, LyricsError,
};
pub use model::{LyricLine, Lyrics, PlainLyrics, TimedLyrics};
pub use parse::{ParseError, from_browse_response, from_json};
pub use service::{LyricsEvent, LyricsService, LyricsSubscription};
