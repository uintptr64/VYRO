//! `ytm-api` — UI-neutral browsing contracts for YouTube Music.
//!
//! This crate is the seam between the native UI and the network client. It contains
//! no windowing, rendering, HTTP or async-runtime dependency, so the UI can be built,
//! tested and screenshotted against [`DemoApi`] with no network and no account.
//!
//! * [`model`] holds the page models the UI renders: home shelves, search, artist,
//!   album, playlist, library, history, the playback queue / up-next list, lyrics
//!   links, and account state. Artwork is either a remote URL or a deterministic
//!   generated seed; the UI renders generated artwork itself, and offline remapping can
//!   replace a URL with a cached `data:` URL (see [`offline`], F177).
//! * [`api::MusicApi`] is the async, object-safe contract covering reads and the write
//!   actions (like, add to playlist, create/edit/delete playlist, library add/remove). Every
//!   call takes a [`Cancellation`] and pageable reads take an opaque [`PageToken`].
//! * [`Session`] is the in-memory signed-in session. It deliberately has no
//!   `Serialize`/`Deserialize`/`Display` implementation and its `Debug` output is
//!   redacted. Session cookies are sent only to YouTube hosts by the real client.
//! * [`DemoApi`] is a complete in-memory implementation with deterministic synthetic
//!   data, generated artwork, pagination, write actions and cancellation.
//! * [`client`] is the real InnerTube client for browsing and writes.
//!
//! # Untested writes
//!
//! Playlist deletion (`MusicApi::delete_playlist`, F183) is implemented in [`DemoApi`]
//! and sends `playlist/delete` in the real client, but it has **not** been exercised
//! against the real YouTube Music service with a signed-in account; only synthetic
//! local HTTP fixtures cover the request shape. Treat deletion as unverified until a
//! real-account run confirms it.
//!
//! # Security rule for the real client
//!
//! Cookies from [`Session::cookie_header`] must only ever be attached to requests
//! whose URL host is a YouTube host (`music.youtube.com`, `*.youtube.com`,
//! `accounts.youtube.com`, `*.googleusercontent.com` only where the task requires
//! it — never an arbitrary URL from a page response). Never log, serialise, put in
//! a companion API response, an error message or a crash report the cookie header,
//! the `SAPISID` value or the value derived for `Authorization`. `Session`'s own
//! `Debug` is redacted, but a caller that clones the header into a `String` owns
//! that responsibility from then on.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod api;
pub mod cache;
pub mod cancel;
pub mod client;
#[cfg(any(debug_assertions, feature = "demo"))]
pub mod demo;
pub mod error;
pub mod history;
pub mod model;
pub mod offline;
pub mod session;
pub mod testing;

pub use api::{
    ApiFuture, ConfirmDelete, CreatePlaylistRequest, DeletePlaylistRequest, LibraryTarget,
    LikeTarget, MusicApi, PlaylistEdit, PlaylistPrivacy, PlaylistSummary,
};
pub use api::{RenewStatus, Renewal};
pub use cancel::Cancellation;
#[cfg(any(debug_assertions, feature = "demo"))]
pub use demo::DemoApi;
pub use error::ApiError;
pub use history::{ListenCounter, ListenSample, PlayReached, PlayReport, PlayStop};
pub use model::{
    AUTOPLAY_SOURCE, AccountProfile, AccountState, AlbumPage, AlbumRef, ArtistPage, ArtistRef,
    Artwork, ArtworkSource, CoverFallback, EpisodeInfo, ExploreLink, ExplorePage, HistoryGroup,
    HistoryPage, HomePage, ItemKind, LibraryPage, LibrarySection, LikeState, LyricsLink, MediaItem,
    PageToken, PlayCount, PlaylistPage, PodcastDetails, QueueEntry, QueuePage, SearchFilter,
    SearchPage, Shelf, Track, music_video_type,
};
pub use offline::{OfflineThumbnails, artwork_data_url, base64_encode};
pub use session::Session;
