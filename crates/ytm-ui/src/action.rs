//! UI intents emitted by widgets and pages to the app controller.
//!
//! Owned by the contract layer. A widget must not call [`ytm_api::MusicApi`],
//! [`ytm_core::PlayerBackend`] or a store directly; it returns a `UiAction` and the
//! controller validates/executes it. Playback actions map one-to-one onto
//! `ytm_core::Command`; write actions map onto [`ytm_api::MusicApi`].

use ytm_api::{CreatePlaylistRequest, LibraryTarget, LikeState, LikeTarget, PlaylistEdit};

use crate::route::Route;
use crate::view_model::Mood;

/// Everything a page or window can ask the app to do.
#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    /// Navigate to a route (pushes history).
    Navigate(Route),
    /// The pointer rests on a tab, card or sidebar row: its page may be loaded
    /// ahead of the click.
    PrefetchRoute {
        /// Home, Explore, Library, History, an album or a playlist; others are
        /// ignored.
        route: Route,
    },
    /// Album/playlist cards stayed on screen for a short settle delay: prefetch
    /// them in viewport order (top/left first) with lower priority than hover,
    /// through the same bounded background scheduler.
    PrefetchVisible {
        /// Visible album/playlist routes, in viewport order.
        routes: Vec<Route>,
    },
    /// Go back in navigation history.
    Back,
    /// Go forward in navigation history.
    Forward,
    /// Reload the current route.
    Refresh,
    /// Append the next page to the current route.
    LoadMore,

    /// Toggle play/pause.
    PlayPause,
    /// Play.
    Play,
    /// Pause.
    Pause,
    /// Next queued track.
    Next,
    /// Previous track.
    Previous,
    /// Seek to `seconds` (the controller clamps to the buffered range).
    SeekTo(f64),
    /// Set output volume, `0..=100`.
    SetVolume(u8),
    /// Set playback speed, clamped to 0.5x–2.0x.
    SetPlaybackSpeed(f32),
    /// Toggle mute.
    ToggleMute,
    /// Pause playback after this many minutes; `None` switches the timer off.
    SetSleepTimer {
        /// Minutes from now.
        minutes: Option<u32>,
    },
    /// Toggle shuffle.
    ToggleShuffle,
    /// Cycle repeat mode (`NONE -> ALL -> ONE -> NONE`).
    CycleRepeatMode,
    /// The pointer rests or is pressed on a song: get it ready to play.
    PrepareTrack {
        /// Video id of the song.
        video_id: String,
        /// The pointer only rests there; no button is down.
        hover: bool,
    },
    /// Play a track directly, optionally from a playlist/album queue at an index.
    PlayTrack {
        /// Video id to play.
        video_id: String,
        /// Playlist or album id the track came from, when any.
        playlist_id: Option<String>,
        /// Index within that source, when known.
        queue_index: Option<usize>,
        /// The clicked item is listed as a video (Videos section, video card).
        as_video: bool,
    },
    /// Play a playlist from its start without opening it.
    PlayPlaylist {
        /// Playlist id.
        playlist_id: String,
    },
    /// Fetch the sidebar's next page of playlists, or try again after a failure.
    LoadSidebarPlaylists,
    /// Add a track to the end of the queue.
    QueueAdd {
        /// Video id.
        video_id: String,
    },
    /// Remove the queue entry at `index`.
    QueueRemove {
        /// Index into the queue.
        index: usize,
    },
    /// Move a queue entry to a new index (the queue after removal).
    QueueMove {
        /// Index of the entry to move.
        from_index: usize,
        /// Index it should end up at, in the queue after removal.
        to_index: usize,
    },
    /// Remove everything after the current song (the current song keeps playing).
    ClearQueue,
    /// Undo a recent clear-queue action.
    UndoClearQueue,
    /// Insert a track right after the current song, or move the queue row entry.
    PlayNext {
        /// Video id to play next.
        video_id: String,
        /// Queue row index when invoked from the queue page.
        queue_index: Option<usize>,
    },
    /// Set or clear the local suggestions "not interested" rating for a song.
    SetNotInterested {
        /// Video id.
        video_id: String,
        /// `true` marks it not interested; `false` clears the rating.
        on: bool,
        /// Queue row index when invoked from the queue page (upcoming row).
        queue_index: Option<usize>,
    },
    /// Undo removing a queue entry through "Not interested".
    UndoNotInterested,

    /// Hide one card from Home ("Not interested" or "Hide this card").
    HideHomeCard {
        /// Stable card key from [`crate::view_model::home_media_card_key`] or
        /// [`crate::view_model::HomeCard::id`].
        card: String,
        /// Video id when the card is a song; discovery records it as not interested.
        video_id: Option<String>,
    },
    /// Hide a whole Home shelf ("Hide this shelf" / "Dismiss shelf").
    HideHomeShelf {
        /// Normalized shelf key from [`crate::view_model::home_shelf_key`].
        shelf: String,
    },

    /// Play the Home page's mix with this card id.
    PlayHomeMix {
        /// [`crate::view_model::HomeCard::id`].
        id: String,
    },
    /// Look up the artists and album of a song.
    ResolveSongLinks {
        /// The song.
        video_id: String,
    },
    /// Set the like state of a track, album or playlist.
    SetLike {
        /// What is being rated.
        target: LikeTarget,
        /// New state.
        state: LikeState,
    },
    /// Append a track to a playlist.
    AddToPlaylist {
        /// Destination playlist.
        playlist_id: String,
        /// Track to add.
        video_id: String,
    },
    /// Create a playlist.
    CreatePlaylist(CreatePlaylistRequest),
    /// Apply one edit to a playlist.
    EditPlaylist {
        /// Playlist id.
        playlist_id: String,
        /// Edit to apply.
        edit: PlaylistEdit,
    },
    /// Delete a playlist after the user explicitly confirmed it.
    DeletePlaylist {
        /// Playlist id to delete.
        playlist_id: String,
    },
    /// Add an item to the library or remove it.
    SetLibrary {
        /// Item.
        target: LibraryTarget,
        /// `true` adds, `false` removes.
        add: bool,
    },

    /// Open the sign-in flow.
    OpenSignIn,
    /// Forget the current session (does not delete the webview profile).
    SignOut,
    /// Close the "confirm your sign-in" bar for now.
    DismissSignInConfirmation,
    /// Ask the app to verify/confirm the current account again.
    RetryAccountVerification,
    /// Open the settings window/screen.
    OpenSettings,
    /// Close the settings window/screen.
    CloseSettings,
    /// Minimize the focused window.
    MinimizeWindow,
    /// Maximize or restore the focused window.
    ToggleMaximizeWindow,
    /// Close the focused window (close-to-tray handled by the controller).
    CloseWindow,

    /// Retry a stalled stream or restart an unavailable player host (only on
    /// explicit user action; never automatic).
    RetryStream,
    /// Answer a companion authorization request.
    RespondAuthorization {
        /// Request id from the authorization event.
        request_id: String,
        /// `true` allows, `false` denies.
        allow: bool,
    },
    /// Dismiss a failed-integration notice.
    DismissIntegrationError {
        /// Stable integration name.
        name: String,
    },
    /// Answer the one-time old-app settings import question.
    ResolveLegacyImport {
        /// `true` copies the old settings; `false` leaves ours untouched.
        accept: bool,
    },
    /// Set or clear always-on-top for the main window.
    SetAlwaysOnTop {
        /// Desired flag.
        always_on_top: bool,
    },
    /// Switch the library sidebar between Chill (library) and Focus.
    SetMood(Mood),
    /// Retry loading the focus playlists (explicit user action).
    RefreshFocus,
}
