//! `ytm-companion` — the local companion server (spec §13).
//!
//! Exposes a running VYRO to third-party clients over loopback/LAN: an HTTP API
//! on `0.0.0.0:9863` with bearer-token auth and per-route rate limits, a Socket.IO
//! service whose namespace `/api/v1/realtime` only pushes `state-update`,
//! `playlist-created` and `playlist-deleted`, a little-endian framed IPC socket for
//! native (C++/Qt) companions, and an mDNS advertisement of `_ytmdesktop._tcp.local`.
//!
//! Everything is wire-compatible with the existing clients: the same routes, status
//! codes, error bodies, state JSON, Socket.IO namespace handshake and IPC frames.
//! [`CompanionServer`] is an [`Integration`] whose enable/disable are idempotent and
//! release the port and the IPC path; `enable` returns without waiting for startup and
//! readiness/failure (including an mDNS bind failure) is reported through
//! [`CompanionServer::status`]. Like the original it refuses to run without OS-backed
//! secret storage (`ytm-store`'s capability probe).
//!
//! # What the app must call
//!
//! ```no_run
//! use std::sync::Arc;
//! use ytm_core::backend::SharedBackend;
//! use ytm_core::testing::FakeBackend;
//! use ytm_store::SettingsStore;
//! use ytm_companion::CompanionServer;
//!
//! let backend: SharedBackend = Arc::new(FakeBackend::new());
//! let store = SettingsStore::in_memory("2.1.0");
//! let server = CompanionServer::builder(backend, store).build();
//! // `server.set_auth_window_enabled(true)` when the user ticks the setting.
//! // Poll `server.status()` for `CompanionStatus::Running { .. }` or `Failed { .. }`.
//! // `server.tokens_changed()` after the settings window deletes a companion.
//! ```
//!
//! Behind the integration trait, the app needs four things:
//!
//! * [`CompanionServer::set_auth_window_enabled`] — the "Enable companion
//!   authorization" toggle, which also arms the five minute auto-disable.
//! * [`Authorizer`] through [`CompanionServerBuilder::authorizer`] — shows the
//!   authorize window and resolves the user's Allow/Deny. Without it every
//!   authorization is denied.
//! * [`PlaylistSource`] through [`CompanionServerBuilder::playlists`] — supplies
//!   `GET /api/v1/playlists`; without it that route answers `504`.
//! * [`CompanionServer::tokens_changed`] — after the settings window revokes a
//!   companion by hand, so its sockets are disconnected.
//!
//! Player state, playlist-created/deleted events and playlist contents are read from
//! the [`PlayerBackend`](ytm_core::PlayerBackend) contract and [`ytm_core::EventBus`];
//! nothing here depends on a webview or a native main screen.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod auth;
mod command;
pub mod config;
pub mod errors;
mod http;
mod ipc;
mod mdns;
mod ratelimit;
mod server;
pub mod state;
mod util;

pub use auth::{
    AUTH_CODE_DIGITS, AUTH_CODE_RETRY_DELAY, AUTH_CODE_TIMEOUT, AuthToken, AuthorizationRequest,
    Authorizer, TokenMetadata, create_auth_token, load_tokens, valid_token_ids, validate_token,
};
pub use config::{
    API_VERSIONS, AUTH_CODE_TTL, AUTH_TOKENS_SECRET_KEY, AUTH_WINDOW_AUTO_DISABLE,
    AUTHORIZATION_TIMEOUT, AUTHORIZATION_WINDOW_LIMIT, CompanionConfig, DEFAULT_BIND_ADDRESS,
    DEFAULT_PORT, IPC_HEARTBEAT_INTERVAL, IPC_SOCKET_NAME, IPC_VERSIONS, MDNS_SERVICE_TYPE,
    default_ipc_path,
};
pub use errors::ApiError;
pub use ipc::{
    EVENT_STATE_UPDATE, OPCODE_EVENT, OPCODE_HELLO, OPCODE_PING, OPCODE_PONG,
    OPCODE_SELECT_VERSION, event_frame, ping_frame, pong_frame, select_version_frame,
    socket_path_in,
};
pub use mdns::Records;
pub use server::{
    CompanionServer, CompanionServerBuilder, CompanionStatus, MdnsStatus, PlaylistSource,
};
pub use state::{
    Playlist, WirePlayer, WireQueue, WireQueueItem, WireState, WireThumbnail, WireVideo,
    format_duration, transform_player_state,
};
