//! `ytm-core` — the UI-neutral heart of Vyro.
//!
//! This crate knows nothing about windows, webviews, HTTP or files. It defines the
//! vocabulary the rest of the app agrees on:
//!
//! * [`models`] — tracks, queues, player state and the numeric enums that appear on
//!   the wire (companion API, framed IPC, Discord presence, lyrics).
//! * [`Command`] — the 22 playback/queue commands the original app spoke to its
//!   page script. Every driver (tray, hotkeys, deep links, companion server, OS
//!   media controls, a future native UI) produces these and nothing else.
//! * [`Event`] — the state changes and user intents that travel through
//!   [`EventBus`].
//! * [`PlayerBackend`] — the single trait that the playback engine implements. It
//!   is deliberately agnostic about whether the engine is a webview driving
//!   `music.youtube.com` or a native Rust player: both can satisfy it.
//! * [`Integration`] — lifecycle of an optional feature (Discord,
//!   companion server, …). `enable`/`disable` must be idempotent.
//!
//! The main screen may be a webview or a native UI; nothing here may assume either,
//! and no type in this crate may leak a windowing/rendering dependency.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod backend;
pub mod build_info;
pub mod bus;
pub mod command;
pub mod error;
pub mod event;
pub mod identity;
pub mod integration;
#[allow(missing_docs)]
pub mod models;
pub mod panic_scope;
pub mod speed;
pub mod testing;
pub mod volume;

#[cfg(test)]
mod build_format;

pub use backend::{BoxFuture, PlayerBackend};
pub use build_info::BuildInfo;
pub use bus::{EventBus, PublishReport, Subscription};
pub use command::{Command, NavigateTarget};
pub use error::CoreError;
pub use event::{Event, PlaybackSignal, ViewStatus};
pub use integration::Integration;
pub use models::{
    Album, BufferedRange, LikeStatus, PlayerState, Queue, QueueItem, Rect, RepeatMode, Thumbnail,
    Track, VideoState, VideoType, music_video_type,
};
pub use panic_scope::{PanicHookSuppression, panic_hook_suppressed, suppress_panic_hook};
