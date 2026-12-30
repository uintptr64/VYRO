//! The async [`MusicApi`] contract and the request types for write actions.
//!
//! Every method is object-safe and returns a boxed future, so the app can hold an
//! `Arc<dyn MusicApi>` that is either [`crate::DemoApi`] or the real client. Every
//! call accepts a [`Cancellation`]; an implementation must check it before starting
//! network work and while waiting, and return [`ApiError::Cancelled`] promptly.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

use crate::cancel::Cancellation;
use crate::error::ApiError;
use crate::history::PlayReport;
use crate::model::{
    AccountState, AlbumPage, ArtistPage, ExplorePage, HistoryPage, HomePage, LibraryPage,
    LibrarySection, LikeState, LyricsLink, MediaItem, PageToken, PlaylistPage, QueuePage,
    SearchFilter, SearchPage, Shelf,
};
use crate::session::Session;

/// Boxed future returned by [`MusicApi`] methods.
pub type ApiFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the user liked or unliked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum LikeTarget {
    /// A track.
    Track {
        /// Video id.
        video_id: String,
    },
    /// An album (or its backing playlist).
    Album {
        /// Album browse / playlist id.
        browse_id: String,
    },
    /// A playlist.
    Playlist {
        /// Playlist id.
        playlist_id: String,
    },
}

impl LikeTarget {
    /// A track target.
    pub fn track(video_id: impl Into<String>) -> Self {
        Self::Track { video_id: video_id.into() }
    }

    /// An album target.
    pub fn album(browse_id: impl Into<String>) -> Self {
        Self::Album { browse_id: browse_id.into() }
    }

    /// A playlist target.
    pub fn playlist(playlist_id: impl Into<String>) -> Self {
        Self::Playlist { playlist_id: playlist_id.into() }
    }
}

/// What the user saved to or removed from their library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum LibraryTarget {
    /// A track.
    Track {
        /// Video id.
        video_id: String,
    },
    /// An album.
    Album {
        /// Album browse id.
        browse_id: String,
    },
    /// An artist / channel subscription.
    Artist {
        /// Channel id.
        channel_id: String,
    },
    /// A playlist.
    Playlist {
        /// Playlist id.
        playlist_id: String,
    },
}

/// Visibility of a created or edited playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlaylistPrivacy {
    /// Only the owner can see it.
    #[default]
    Private,
    /// Anyone with the link can see it.
    Unlisted,
    /// Public.
    Public,
}

/// Parameters for [`MusicApi::create_playlist`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePlaylistRequest {
    /// Playlist title (must not be empty after trimming).
    pub title: String,
    /// Playlist description.
    pub description: String,
    /// Visibility.
    pub privacy: PlaylistPrivacy,
    /// Tracks to seed the playlist with.
    pub video_ids: Vec<String>,
}

impl CreatePlaylistRequest {
    /// A private, empty playlist request with the given title.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            description: String::new(),
            privacy: PlaylistPrivacy::Private,
            video_ids: Vec::new(),
        }
    }
}

/// The summary returned after creating a playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSummary {
    /// New playlist id.
    pub id: String,
    /// Playlist title.
    pub title: String,
    /// Playlist visibility.
    pub privacy: PlaylistPrivacy,
    /// Number of tracks in the new playlist.
    pub track_count: u32,
}

/// Explicit confirmation that a playlist deletion is intentional.
///
/// This type has no `Default` and no conversion from `bool`; a caller must name
/// [`ConfirmDelete::CONFIRM`] (or call [`ConfirmDelete::confirm`]) at the call site,
/// so a playlist cannot be deleted by a stray or forgotten argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfirmDelete {
    /// The only confirmation value.
    Confirm,
}

impl ConfirmDelete {
    /// The only confirmation value, for call sites that prefer a constant.
    pub const CONFIRM: Self = Self::Confirm;

    /// Explicitly confirms a playlist deletion.
    pub const fn confirm() -> Self {
        Self::Confirm
    }
}

/// Request to delete one playlist. `confirm` is mandatory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletePlaylistRequest {
    /// Playlist id to delete.
    pub playlist_id: String,
    /// Mandatory confirmation; `None` is not a valid request.
    pub confirm: ConfirmDelete,
}

impl DeletePlaylistRequest {
    /// Builds a request from a playlist id and an explicit confirmation.
    ///
    /// There is deliberately no constructor that fills the confirmation in implicitly.
    pub fn new(playlist_id: impl Into<String>, confirm: ConfirmDelete) -> Self {
        Self { playlist_id: playlist_id.into(), confirm }
    }
}

/// One edit to a playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum PlaylistEdit {
    /// Append a track.
    AddVideo {
        /// Video id to add.
        video_id: String,
        /// Skip the add when the video is already present.
        dedupe: bool,
    },
    /// Remove one playlist entry.
    RemoveVideo {
        /// Video id of the entry to remove.
        video_id: String,
        /// Per-entry playlist id (`setVideoId`) of exactly that entry. When
        /// `None` or empty, the real client refuses to guess and returns
        /// [`ApiError::InvalidArgument`].
        set_video_id: Option<String>,
    },
    /// Move one playlist entry before another entry, or to the end when
    /// `before_video_id` is `None`.
    MoveVideo {
        /// Video id of the entry to move.
        video_id: String,
        /// Video id of the entry to place it before; `None` appends to the end.
        before_video_id: Option<String>,
        /// Per-entry playlist id of the entry to move.
        set_video_id: Option<String>,
        /// Per-entry playlist id of the entry to place it before, when any.
        before_set_video_id: Option<String>,
    },
    /// Change playlist metadata; `None` fields stay as they are.
    UpdateDetails {
        /// New title.
        title: Option<String>,
        /// New description.
        description: Option<String>,
        /// New visibility.
        privacy: Option<PlaylistPrivacy>,
    },
}

/// How a renewal of the short-lived cookies went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenewStatus {
    /// Accepted; the returned session holds what Google sent.
    Renewed,
    /// Google definitely refused these cookies (401/403).
    Refused,
    /// Asked too often.
    RateLimited,
    /// Network error, timeout or a reply that says nothing.
    Unreachable,
    /// This implementation cannot renew.
    Unsupported,
}

/// The answer to [`MusicApi::renew_session`].
#[derive(Debug)]
pub struct Renewal {
    /// What happened.
    pub status: RenewStatus,
    /// The session with the new cookies, when [`RenewStatus::Renewed`].
    pub session: Option<Session>,
    /// When Google wants to be asked again.
    pub next: Option<std::time::Duration>,
}

impl Renewal {
    /// A renewal that brought no session.
    pub fn failed(status: RenewStatus) -> Self {
        Self { status, session: None, next: None }
    }

    /// Nothing here can renew.
    pub fn unsupported() -> Self {
        Self::failed(RenewStatus::Unsupported)
    }
}

/// The browsing and write contract the native UI talks to.
///
/// Reads are safe signed out where YouTube Music allows it (home, search, artist,
/// album, public playlists, queue, lyrics link). Library, history and every write
/// require a live session and return [`ApiError::NotSignedIn`] or
/// [`ApiError::SessionExpired`] otherwise.
pub trait MusicApi: Send + Sync {
    /// The web client version the service is running, once known.
    fn client_version(&self) -> Option<String> {
        None
    }

    /// The current account state. Never returns secret material.
    fn account<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AccountState, ApiError>>;

    /// Verifies a candidate session by asking the service who the candidate
    /// cookies belong to.
    ///
    /// The real client uses a separate short-lived client carrying the candidate
    /// session (never the currently installed one). Implementations that cannot
    /// verify a separate candidate fall back to [`Self::account`] for simple test
    /// doubles. Callers must treat any error, signed-out/expired answer or
    /// profile without a stable account identifier as unverified and must not
    /// install the candidate.
    fn verify_session<'a>(
        &'a self,
        candidate: &'a Session,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AccountState, ApiError>> {
        let _ = candidate;
        self.account(cancel)
    }

    /// Asks Google to replace `session`'s short-lived cookies. Never touches the
    /// installed session: the renewed one is returned.
    fn renew_session<'a>(
        &'a self,
        session: &'a Session,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Renewal> {
        let _ = (session, cancel);
        Box::pin(std::future::ready(Renewal::unsupported()))
    }

    /// The cookies the last [`Self::verify_session`] of `candidate` was sent in
    /// reply, if any. Only for a caller that accepted that account.
    fn take_verified_cookies(&self, candidate: &Session) -> Option<Session> {
        let _ = candidate;
        None
    }

    /// The home shelves; pass the previous page's `continuation` for more.
    fn home<'a>(
        &'a self,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<HomePage, ApiError>>;

    /// The Explore landing page: new releases, charts and moods/genres links.
    fn explore<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ExplorePage, ApiError>> {
        let _ = cancel;
        Box::pin(async move {
            Err(ApiError::Unavailable("explore is not implemented by this API".to_owned()))
        })
    }

    /// One Explore detail page (New releases, Charts, Moods & genres or a
    /// mood/genre category) by public browse id and optional params token.
    fn explore_detail<'a>(
        &'a self,
        browse_id: &'a str,
        params: Option<&'a str>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ExplorePage, ApiError>> {
        let _ = (browse_id, params, cancel);
        Box::pin(async move {
            Err(ApiError::Unavailable("explore detail is not implemented by this API".to_owned()))
        })
    }

    /// Whether the next request first loads the one-time setup page, which
    /// whoever counts requests must count too.
    fn needs_setup(&self) -> bool {
        false
    }

    /// The YouTube Music Charts shelves, in chart rank order.
    fn charts<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Vec<Shelf>, ApiError>> {
        let _ = cancel;
        Box::pin(async move { Ok(Vec::new()) })
    }

    /// Tracks related to `video_id`, in service order.
    fn related<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Vec<MediaItem>, ApiError>> {
        let _ = (video_id, cancel);
        Box::pin(async move { Ok(Vec::new()) })
    }

    /// Search YouTube Music, optionally restricted by `filter`.
    fn search<'a>(
        &'a self,
        query: &'a str,
        filter: SearchFilter,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<SearchPage, ApiError>>;

    /// An artist / channel page by channel or browse id.
    fn artist<'a>(
        &'a self,
        artist_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ArtistPage, ApiError>>;

    /// An album page by browse id.
    fn album<'a>(
        &'a self,
        album_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AlbumPage, ApiError>>;

    /// A playlist page; pass the previous page's `continuation` for more tracks.
    fn playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<PlaylistPage, ApiError>>;

    /// One library tab; pass the previous page's `continuation` for more.
    fn library<'a>(
        &'a self,
        section: LibrarySection,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<LibraryPage, ApiError>>;

    /// Listening history; pass the previous page's `continuation` for more groups.
    fn history<'a>(
        &'a self,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<HistoryPage, ApiError>>;

    /// Queue / up-next for a track or playlist; pass `continuation` for more up-next entries.
    fn queue<'a>(
        &'a self,
        video_id: Option<&'a str>,
        playlist_id: Option<&'a str>,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<QueuePage, ApiError>>;

    /// Looks up the lyrics page link for a track; `Ok(None)` when it has no lyrics.
    fn lyrics_link<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Option<LyricsLink>, ApiError>>;

    /// Reports one real play to the signed-in account's YouTube history.
    ///
    /// The real client asks the player endpoint with the user's own session, reads
    /// `playbackTracking.videostatsPlaybackUrl`, checks its host, adds `ver`, `c`
    /// and a fresh 16-character `cpn`, and calls that URL once. Implementations that
    /// cannot report return [`PlayReport::NotOffered`].
    fn report_play<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, PlayReport> {
        let _ = (video_id, cancel);
        Box::pin(async move { PlayReport::NotOffered })
    }

    /// Sets the like state of a track, album or playlist.
    fn set_like<'a>(
        &'a self,
        target: &'a LikeTarget,
        state: LikeState,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>>;

    /// Appends a track to a playlist.
    fn add_to_playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>>;

    /// Creates a playlist and returns its summary.
    fn create_playlist<'a>(
        &'a self,
        request: CreatePlaylistRequest,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<PlaylistSummary, ApiError>>;

    /// Applies one edit to a playlist.
    fn edit_playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        edit: PlaylistEdit,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>>;

    /// Deletes a playlist. `request.confirm` is the mandatory [`ConfirmDelete`] token.
    ///
    /// The default implementation keeps existing [`MusicApi`] implementations compiling
    /// and reports [`ApiError::Unavailable`]; [`crate::DemoApi`] and the real client
    /// implement it. The real-service request shape has not been verified against a
    /// signed-in account (see the crate documentation).
    fn delete_playlist<'a>(
        &'a self,
        request: DeletePlaylistRequest,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        let _ = (&request, cancel);
        Box::pin(async move {
            Err(ApiError::Unavailable(
                "playlist deletion is not implemented by this API".to_owned(),
            ))
        })
    }

    /// Adds `target` to the library (`add = true`) or removes it (`add = false`).
    fn set_library<'a>(
        &'a self,
        target: &'a LibraryTarget,
        add: bool,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_helpers_and_serde_shapes() {
        let request = CreatePlaylistRequest::new("Road Trip");
        assert_eq!(request.title, "Road Trip");
        assert!(request.video_ids.is_empty());
        assert_eq!(request.privacy, PlaylistPrivacy::Private);

        let like = LikeTarget::track("abc");
        let json = serde_json::to_string(&like).unwrap();
        assert_eq!(json, r#"{"kind":"track","videoId":"abc"}"#);
        assert_eq!(serde_json::from_str::<LikeTarget>(&json).unwrap(), like);

        let edit = PlaylistEdit::MoveVideo {
            video_id: "a".into(),
            before_video_id: None,
            set_video_id: Some("set-a".into()),
            before_set_video_id: None,
        };
        let json = serde_json::to_string(&edit).unwrap();
        assert!(json.contains("\"action\":\"moveVideo\""));
        assert_eq!(serde_json::from_str::<PlaylistEdit>(&json).unwrap(), edit);
    }

    #[test]
    fn delete_playlist_requires_the_mandatory_confirm_field() {
        let request = DeletePlaylistRequest::new("PL1", ConfirmDelete::CONFIRM);
        assert_eq!(request.confirm, ConfirmDelete::confirm());
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(json, r#"{"playlistId":"PL1","confirm":"confirm"}"#);
        assert_eq!(serde_json::from_str::<DeletePlaylistRequest>(&json).unwrap(), request);
        // A request without `confirm` cannot be deserialised.
        let missing = serde_json::from_str::<DeletePlaylistRequest>(r#"{"playlistId":"PL1"}"#);
        assert!(missing.is_err(), "confirm is mandatory in the wire shape too");
        let wrong =
            serde_json::from_str::<DeletePlaylistRequest>(r#"{"playlistId":"PL1","confirm":true}"#);
        assert!(wrong.is_err());
    }

    #[test]
    fn music_api_is_object_safe() {
        fn accepts(_: &dyn MusicApi) {}
        fn assert_object_safe<T: ?Sized>() {}
        assert_object_safe::<dyn MusicApi>();
        let _ = accepts;
    }
}
