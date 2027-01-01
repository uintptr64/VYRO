//! External events fed into the view model.
//!
//! Owned by the contract layer. The app controller translates `ytm_core::EventBus`
//! events, API results and OS/window notifications into `UiEvent`s and calls
//! [`crate::ViewModel::apply_event`]. Pages never subscribe to the raw buses.

use ytm_api::{AccountState, ApiError, LikeState, LikeTarget};
use ytm_core::PlayerState;

use crate::route::{LoadedPage, NavigationKind, Route};
use crate::view_model::{
    AuthorizationRequestView, FocusVm, IntegrationErrorView, LyricsDocumentView, Mood,
    PlayerAvailability, UpdaterStateView, WindowState,
};

/// Inputs that update the view model without a direct user action.
#[derive(Debug, Clone, PartialEq)]
// One event per request or state change, never stored in bulk: the size of a
// page payload is not worth a box at every place one is made.
#[allow(clippy::large_enum_variant)]
pub enum UiEvent {
    /// Google wants the sign-in confirmed: show or hide the bar saying so.
    ConfirmSignIn(bool),
    /// The curated cards of the Home page.
    Home(Box<crate::view_model::HomeVm>),
    /// The songs marked "Not interested".
    NotInterested(std::sync::Arc<std::collections::HashSet<String>>),
    /// Home shelves and cards the user hid or dismissed.
    HomeHidden {
        /// Hidden shelf keys (see [`crate::view_model::home_shelf_key`]).
        shelves: std::sync::Arc<std::collections::HashSet<String>>,
        /// Hidden card keys (see [`crate::view_model::home_media_card_key`]).
        cards: std::sync::Arc<std::collections::HashSet<String>>,
    },
    /// The artists and album of a song were looked up.
    SongLinks(Box<crate::view_model::SongLinks>),
    /// The sidebar's playlists changed.
    LibrarySidebar(Box<crate::view_model::LibrarySidebarVm>),
    /// Progress of starting up, for the loading screen.
    Startup(Box<crate::view_model::StartupVm>),
    /// A request for `route` started.
    PageLoading {
        /// Route being loaded.
        route: Route,
    },
    /// A request for `route` succeeded.
    PageLoaded {
        /// Route the answer belongs to.
        route: Route,
        /// Page payload.
        page: LoadedPage,
    },
    /// A request for `route` failed.
    PageFailed {
        /// Route the failure belongs to.
        route: Route,
        /// Typed error to render or branch on.
        error: ApiError,
    },
    /// A load-more request for `route` finished (successfully or not).
    LoadMoreFinished {
        /// Route the request belonged to.
        route: Route,
        /// Whether the next page arrived.
        ok: bool,
    },
    /// The sidebar mood changed.
    Mood(Mood),
    /// The focus playlists or their fetch state changed.
    Focus(Box<FocusVm>),
    /// The player backend published a new state snapshot.
    PlayerState(Box<PlayerState>),
    /// The player host started, stopped or failed.
    PlayerAvailability(PlayerAvailability),
    /// Account state changed (signed in/out/expired).
    Account(AccountState),
    /// A rating changed locally (optimistic update or rollback).
    LikeChanged {
        /// Track, album or playlist that changed.
        target: LikeTarget,
        /// New rating shown in every visible place.
        state: LikeState,
    },
    /// Account verification/context status changed.
    AccountStatus {
        /// A session/account check is currently in flight; writes are blocked.
        checking: bool,
        /// Signed in, but no stable account identifier could be confirmed; writes are blocked.
        unconfirmed: bool,
        /// The page's account context was missing/contradictory; writes are blocked.
        context_invalid: bool,
    },
    /// Window flags changed.
    WindowState(WindowState),
    /// Something to tell the user.
    Notice(crate::notice::Notice),
    /// Navigation changed (controller is the single source of truth for history).
    Navigated {
        /// New current route.
        route: Route,
        /// How the route changed.
        kind: NavigationKind,
    },
    /// A lyrics lookup/fetch started for `video_id`.
    LyricsLoading {
        /// Track whose lyrics are being fetched.
        video_id: String,
    },
    /// Lyrics arrived (or `None` when the track has no lyrics).
    LyricsLoaded {
        /// Track whose lyrics arrived.
        video_id: String,
        /// Parsed lyrics document, when available.
        lyrics: Option<LyricsDocumentView>,
    },
    /// Lyrics lookup/fetch failed.
    LyricsFailed {
        /// Track whose lyrics failed.
        video_id: String,
        /// Safe error message.
        error: String,
    },
    /// A companion client is asking the user to authorize it.
    AuthorizationRequest(AuthorizationRequestView),
    /// A pending authorization request was answered or closed.
    AuthorizationResolved {
        /// Request id that was resolved.
        request_id: String,
        /// Whether the user allowed it.
        allowed: bool,
    },
    /// Updater state/flags changed.
    UpdaterState(UpdaterStateView),
    /// An update finished downloading and installs on the next quit (for notices).
    UpdateReady(String),
    /// A download or install of this version failed (for notices).
    UpdateFailed(String),
    /// An integration failed to enable.
    IntegrationError(IntegrationErrorView),
    /// A failed-integration notice was dismissed.
    IntegrationErrorDismissed {
        /// Stable integration name.
        name: String,
    },
    /// Settings from the old Electron app were found and are waiting for an answer.
    LegacyImportAvailable {
        /// Old keys that would be copied.
        keys: Vec<String>,
    },
}
