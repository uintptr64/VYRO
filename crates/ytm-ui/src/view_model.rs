//! The UI view-model state.
//!
//! Owned by the contract layer. It holds only plain data derived from API models,
//! player state and window/theme notices; it never owns a network client, a webview
//! handle or a player backend handle. Pages render from it and emit
//! [`crate::UiAction`]s; the controller mutates it only through
//! [`ViewModel::apply_event`] and the navigation methods.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ytm_api::{
    AccountState, ApiError, Artwork, ItemKind, LibrarySection, LikeState, LikeTarget, MediaItem,
};
use ytm_core::{LikeStatus, PlayerState};

use crate::input::UiEvent;
use crate::route::{ContentState, LoadState, LoadedPage, NavigationHistory, NavigationKind, Route};
use crate::theme::ThemeTokens;

/// The library sidebar's mood.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mood {
    /// The user's own library.
    #[default]
    Chill,
    /// Curated community playlists for focus and work.
    Focus,
}

impl Mood {
    /// The other position of the switch.
    pub const fn other(self) -> Self {
        match self {
            Self::Chill => Self::Focus,
            Self::Focus => Self::Chill,
        }
    }
}

/// One heading group of focus playlists.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FocusGroupVm {
    /// Group heading.
    pub title: String,
    /// Playlists in this group.
    pub playlists: Arc<[SidebarPlaylist]>,
}

/// The focus playlists shown in the sidebar and on Home.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FocusVm {
    /// Fetch state.
    pub status: SidebarState,
    /// Groups in display order.
    pub groups: Arc<[FocusGroupVm]>,
}

/// Where a curated card of the Home page leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeOpen {
    /// Open this page ([`crate::UiAction::Navigate`]).
    Page(Route),
    /// Play the mix of this card ([`crate::UiAction::PlayHomeMix`]).
    Mix,
}

/// One curated card of the Home page.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeCard {
    /// Stable id, unique within the page.
    pub id: String,
    /// Name.
    pub title: String,
    /// Second line; for a mix, why it is offered.
    pub subtitle: String,
    /// The cover, or up to four for a mosaic; empty: draw a stand-in.
    pub covers: Vec<Artwork>,
    /// What a click does.
    pub open: HomeOpen,
    /// Playlist id for the card's play button
    /// ([`crate::UiAction::PlayPlaylist`]); `None`: no button.
    pub play: Option<String>,
}

/// Stable key of a Home shelf, from its title.
pub fn home_shelf_key(title: &str) -> String {
    title.trim().to_lowercase()
}

/// Stable key of a YouTube/Home shelf card, matching curated card ids where
/// they describe the same playlist or album.
pub fn home_media_card_key(item: &MediaItem) -> String {
    fn strip(id: &str) -> &str {
        id.strip_prefix("VL").unwrap_or(id)
    }
    match item.kind {
        ItemKind::Playlist | ItemKind::Mix | ItemKind::Podcast => {
            format!("pl:{}", strip(item.playlist_id.as_deref().unwrap_or(&item.id)))
        }
        ItemKind::Album => {
            format!("al:{}", item.browse_id.as_deref().unwrap_or(&item.id))
        }
        ItemKind::Artist => {
            format!("artist:{}", item.browse_id.as_deref().unwrap_or(&item.id))
        }
        _ => match item.playable_video_id() {
            Some(video_id) => format!("video:{video_id}"),
            None => format!("item:{}", item.id),
        },
    }
}

/// The curated part of the Home page, filled by the app
/// ([`crate::input::UiEvent::Home`]). An empty list draws no shelf.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HomeVm {
    /// No Home data has arrived yet: draw skeletons.
    pub loading: bool,
    /// Recently or often played; at most eight.
    pub quick: Arc<[HomeCard]>,
    /// New releases, those by the listener's artists first.
    pub releases: Arc<[HomeCard]>,
    /// The most-listened genres.
    pub genres: Arc<[HomeCard]>,
    /// The genres are not known well enough: the cards are personalised mixes
    /// and must not be headed as genres.
    pub genres_are_mixes: bool,
    /// Mixes of our own making.
    pub discover: Arc<[HomeCard]>,
}

/// How the sidebar lists the playlists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarView {
    /// Covers in a grid.
    Tiles,
    /// Compact rows.
    #[default]
    List,
}

/// Where the sidebar's playlist list stands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SidebarState {
    /// The first page is being fetched.
    #[default]
    Loading,
    /// The list is current.
    Ready,
    /// Fetching failed; the message says why.
    Failed(String),
    /// No connection; the last list is kept.
    Offline,
}

/// One playlist of the sidebar.
#[derive(Debug, Clone, PartialEq)]
pub struct SidebarPlaylist {
    /// Playlist id (no `VL` prefix).
    pub id: String,
    /// Name.
    pub title: String,
    /// Number of songs, when known.
    pub count: Option<u32>,
    /// Cover, when known.
    pub artwork: Option<Artwork>,
}

/// Where one step of starting up has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupStepState {
    /// Not started yet.
    Pending,
    /// Being done now.
    Running,
    /// Finished.
    Done,
    /// Not needed this time.
    Skipped,
    /// Did not work.
    Failed,
}

/// One step of starting up, for the loading screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupStep {
    /// What is being done, in plain words.
    pub label: &'static str,
    /// How far it has got.
    pub state: StartupStepState,
}

/// Progress of starting up, filled by the app.
#[derive(Debug, Clone, PartialEq)]
pub struct StartupVm {
    /// The steps, in order.
    pub steps: Vec<StartupStep>,
    /// Share of the work done, 0 to 1.
    pub fraction: f32,
    /// Whether the app can be used.
    pub ready: bool,
}

/// The user's library as the sidebar shows it, filled by the app
/// ([`crate::input::UiEvent::LibrarySidebar`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LibrarySidebarVm {
    /// Liked songs (id `LM`), when its count or cover is known.
    pub liked: Option<SidebarPlaylist>,
    /// Every playlist loaded so far, without liked songs.
    pub playlists: Arc<[SidebarPlaylist]>,
    /// Availability.
    pub state: SidebarState,
    /// Whether another page can be asked for.
    pub has_more: bool,
    /// Playlist the playing queue came from.
    pub playing_id: Option<String>,
}

/// Maximum remembered track ratings for tiles whose data carries none.
const MAX_RATED: usize = 256;

/// Whether the player host process is available.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PlayerAvailability {
    /// Not started yet; nothing can play until the first play starts the host.
    #[default]
    Idle,
    /// The host process is starting / loading the shell page.
    Starting,
    /// The host is running and reporting state.
    Running,
    /// The host failed; the reason is safe to show to the user.
    Unavailable {
        /// Human-readable reason.
        reason: String,
    },
}

/// Player state snapshot as the UI sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerView {
    /// Host availability.
    pub availability: PlayerAvailability,
    /// Latest player snapshot (default when nothing is loaded).
    pub state: PlayerState,
    /// The format really playing, e.g. `Opus · 141 kbps · 48 kHz`.
    pub stream_detail: Option<String>,
    /// A signed-in song has been loading for a while.
    pub preparing: bool,
    /// Playback speed, 0.5x–2.0x (1.0 is normal).
    pub speed: f32,
}

impl Default for PlayerView {
    fn default() -> Self {
        Self {
            availability: PlayerAvailability::default(),
            state: PlayerState::default(),
            stream_detail: None,
            preparing: false,
            speed: ytm_core::speed::DEFAULT_PLAYBACK_SPEED,
        }
    }
}

impl PlayerView {
    /// `true` while audio is playing.
    pub fn is_playing(&self) -> bool {
        self.state.track_state.is_playing()
    }

    /// `0.0..=1.0` progress for a seek bar, clamped by the core model.
    pub fn progress_fraction(&self) -> f64 {
        self.state.progress_fraction()
    }
}

/// Window flags mirrored from the OS window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowState {
    /// Maximized.
    pub maximized: bool,
    /// Has keyboard focus.
    pub focused: bool,
    /// Fullscreen.
    pub fullscreen: bool,
    /// Always on top.
    pub always_on_top: bool,
}

/// Visual weight of a toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Neutral information.
    Info,
    /// Operation succeeded.
    Success,
    /// Non-fatal warning.
    Warning,
    /// Operation failed.
    Error,
}

/// An action a toast can offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastAction {
    /// Restore the queue cleared a moment ago.
    UndoClearQueue,
    /// Restore a queue entry removed by "Not interested" and clear its rating.
    UndoNotInterested,
}

impl ToastAction {
    /// Short button label.
    pub const fn label(self) -> &'static str {
        "Undo"
    }
}

/// A transient message shown by the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// Visual weight.
    pub kind: ToastKind,
    /// Message text (must not contain secrets).
    pub message: String,
    /// Optional action button (for example Undo).
    pub action: Option<ToastAction>,
    /// When the toast disappears on its own, if ever.
    pub expires_at: Option<Instant>,
}

impl Default for Toast {
    fn default() -> Self {
        Self { kind: ToastKind::Info, message: String::new(), action: None, expires_at: None }
    }
}

impl Toast {
    /// An info toast.
    pub fn info(message: impl Into<String>) -> Self {
        Self { kind: ToastKind::Info, message: message.into(), ..Self::default() }
    }

    /// An error toast.
    pub fn error(message: impl Into<String>) -> Self {
        Self { kind: ToastKind::Error, message: message.into(), ..Self::default() }
    }

    /// A success toast.
    pub fn success(message: impl Into<String>) -> Self {
        Self { kind: ToastKind::Success, message: message.into(), ..Self::default() }
    }

    /// Adds an action button to the toast.
    pub fn with_action(mut self, action: ToastAction) -> Self {
        self.action = Some(action);
        self
    }

    /// Lets the toast disappear after `duration`.
    pub fn lasting(mut self, duration: Duration) -> Self {
        self.expires_at = Some(Instant::now() + duration);
        self
    }

    /// Whether the toast has expired by `now`.
    pub fn is_expired(&self, now: Instant) -> bool {
        self.expires_at.is_some_and(|at| now >= at)
    }
}

/// Drops internal error-category prefixes from a text shown to the user. Logs
/// keep the original.
pub fn plain_message(message: &str) -> String {
    message.replace("player backend error: ", "")
}

/// Maximum toasts retained; the oldest is dropped when full.
pub const MAX_TOASTS: usize = 5;

/// One lyric line for the lyrics view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsLineView {
    /// Line text.
    pub text: String,
    /// Start offset in milliseconds.
    pub start_ms: u64,
    /// End offset in milliseconds.
    pub end_ms: u64,
}

/// A loaded lyrics document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsDocumentView {
    /// Video id these lyrics belong to.
    pub video_id: String,
    /// Attribution line, when present.
    pub source: Option<String>,
    /// Whether the lines carry timing information.
    pub timed: bool,
    /// Lines in display order.
    pub lines: Vec<LyricsLineView>,
}

/// Loading state of the lyrics panel.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LyricsLoadView {
    /// No lyrics requested yet.
    #[default]
    Idle,
    /// A lyrics lookup/fetch is in flight.
    Loading,
    /// Loaded, or `None` when the track has no lyrics.
    Loaded(Option<LyricsDocumentView>),
    /// Lookup/fetch failed.
    Failed(String),
}

/// Lyrics panel state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LyricsView {
    /// Video id currently selected.
    pub video_id: Option<String>,
    /// Load state.
    pub load: LyricsLoadView,
}

/// A pending companion authorization request shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationRequestView {
    /// Request id used by [`crate::UiAction::RespondAuthorization`].
    pub request_id: String,
    /// Client application id.
    pub app_id: String,
    /// Client display name.
    pub app_name: String,
    /// Client version.
    pub app_version: String,
    /// Four-digit code to compare.
    pub code: String,
}

/// Updater state mirrored into the view model.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdaterStateView {
    /// State name (`idle`, `checking`, `available`, `verifying`, `not_available`,
    /// `downloaded`, `failed`, `error`).
    pub state: String,
    /// Updates cannot run in this build.
    pub disabled: bool,
    /// Why updates are disabled, when disabled.
    pub disabled_reason: Option<String>,
    /// A check is in flight.
    pub checking: bool,
    /// An update is available.
    pub available: bool,
    /// No update was available.
    pub not_available: bool,
    /// An update is staged for restart.
    pub downloaded: bool,
    /// The last check failed.
    pub errored: bool,
    /// Safe user-facing description of the last failure, when errored.
    pub error: Option<String>,
    /// Version of the offered/staged update, when known.
    pub version: Option<String>,
    /// Release notes of the offered/staged update, when known.
    pub notes: Option<String>,
    /// Bytes downloaded and expected, while downloading.
    pub progress: Option<(u64, u64)>,
    /// Whether the update source is the public GitHub repository.
    pub github: bool,
}

/// A failed integration shown in the "Integration Error" notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationErrorView {
    /// Stable integration name.
    pub name: String,
    /// Human-readable integration name.
    pub display_name: String,
    /// Failure detail (never contains secrets).
    pub detail: String,
}

/// The one-time old-app import question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyImportPrompt {
    /// Old keys that would be copied.
    pub keys: Vec<String>,
}

/// Where "Go to artist" and "Go to album" lead for one song.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SongLinks {
    /// The song.
    pub video_id: String,
    /// Channel id, when known, and name of each artist.
    pub artists: Vec<(Option<String>, String)>,
    /// Browse id and title of its album.
    pub album: Option<(String, String)>,
}

/// The complete UI state for one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewModel {
    /// Current route.
    pub route: Route,
    /// Back/forward history.
    pub history: NavigationHistory,
    /// Content for `route`.
    pub content: ContentState,
    /// Player host availability and snapshot.
    pub player: PlayerView,
    /// Account state.
    pub account: AccountState,
    /// Whether an account verification is currently in flight.
    pub account_checking: bool,
    /// Signed in, but the account identity could not be confirmed.
    pub account_unconfirmed: bool,
    /// The page's account session context was missing/contradictory.
    pub account_context_invalid: bool,
    /// Google wants the sign-in confirmed.
    pub confirm_sign_in: bool,
    /// The curated cards of the Home page.
    pub home: HomeVm,
    /// Newer Home cards, waiting for the next opening.
    held_home: Option<Box<HomeVm>>,
    /// Songs marked "Not interested", for the song menu's toggle.
    pub not_interested: std::sync::Arc<HashSet<String>>,
    /// Home shelves the user hid, as normalized title keys.
    pub hidden_shelves: std::sync::Arc<HashSet<String>>,
    /// Home cards the user hid or marked not interested, by card key.
    pub hidden_cards: std::sync::Arc<HashSet<String>>,
    /// Artists and albums looked up for songs, newest last.
    pub song_links: Vec<SongLinks>,
    /// The playlists of the sidebar.
    pub library: LibrarySidebarVm,
    /// Progress of starting up; `None` when nothing is being waited for.
    pub startup: Option<StartupVm>,
    /// Ratings changed in this session, newest last (shelf items carry none).
    pub rated: VecDeque<(String, LikeState)>,
    /// Active theme tokens (one palette for both moods).
    pub theme: ThemeTokens,
    /// Library sidebar mood.
    pub mood: Mood,
    /// Focus playlists and their fetch state.
    pub focus: FocusVm,
    /// Whether OS High Contrast is currently active (preserved across theme changes).
    pub high_contrast: bool,
    /// Window flags.
    pub window: WindowState,
    /// Bounded toast queue.
    pub toasts: VecDeque<Toast>,
    /// Lyrics panel state.
    pub lyrics: LyricsView,
    /// Pending companion authorization requests.
    pub authorizations: Vec<AuthorizationRequestView>,
    /// Updater state.
    pub updater: UpdaterStateView,
    /// Failed integration notices.
    pub integration_errors: Vec<IntegrationErrorView>,
    /// Old-app import question, while an import is waiting for an answer.
    pub legacy_import: Option<LegacyImportPrompt>,
    /// Monotonic counter of finished load-more requests.
    pub load_more_seq: u64,
    /// Route of the last finished load-more request.
    pub load_more_route: Option<Route>,
    /// Whether the last load-more request succeeded.
    pub load_more_ok: bool,
}

impl ViewModel {
    /// Creates a view model at [`Route::Home`] with the given theme.
    pub fn new(theme: ThemeTokens) -> Self {
        Self {
            route: Route::Home,
            history: NavigationHistory::new(Route::Home),
            content: ContentState::for_route(&Route::Home),
            player: PlayerView::default(),
            account: AccountState::SignedOut,
            account_checking: false,
            account_unconfirmed: false,
            account_context_invalid: false,
            confirm_sign_in: false,
            home: HomeVm::default(),
            held_home: None,
            not_interested: Default::default(),
            hidden_shelves: Default::default(),
            hidden_cards: Default::default(),
            song_links: Vec::new(),
            library: LibrarySidebarVm::default(),
            startup: None,
            rated: VecDeque::new(),
            high_contrast: theme.high_contrast,
            theme,
            mood: Mood::Chill,
            focus: FocusVm::default(),
            window: WindowState::default(),
            toasts: VecDeque::new(),
            lyrics: LyricsView::default(),
            authorizations: Vec::new(),
            updater: UpdaterStateView::default(),
            integration_errors: Vec::new(),
            legacy_import: None,
            load_more_seq: 0,
            load_more_route: None,
            load_more_ok: false,
        }
    }

    /// Navigates to `route`, recording it in history and resetting content to
    /// loading.
    pub fn navigate(&mut self, route: Route) {
        self.take_held_home();
        self.route = route.clone();
        self.history.push(route);
        self.content = ContentState::for_route(&self.route);
    }

    fn take_held_home(&mut self) {
        if let Some(home) = self.held_home.take() {
            self.home = *home;
        }
    }

    /// Steps back in history, returning the new route when there was one.
    pub fn back(&mut self) -> Option<Route> {
        let route = self.history.back()?;
        self.route = route.clone();
        self.content = ContentState::for_route(&self.route);
        Some(route)
    }

    /// Steps forward in history, returning the new route when there was one.
    pub fn forward(&mut self) -> Option<Route> {
        let route = self.history.forward()?;
        self.route = route.clone();
        self.content = ContentState::for_route(&self.route);
        Some(route)
    }

    /// Reloads the current route by resetting its content to loading.
    pub fn reload(&mut self) {
        self.content = ContentState::for_route(&self.route);
    }

    /// Updates the rating shown for one track in every loaded page list.
    fn update_track_rows(&mut self, video_id: &str, state: LikeState) {
        let set = |track: &mut ytm_api::Track| {
            if track.video_id == video_id {
                track.like = state;
            }
        };
        match &mut self.content {
            ContentState::Artist { load: LoadState::Ready(artist), .. } => {
                for track in &mut artist.top_tracks {
                    set(track);
                }
            }
            ContentState::Album { load: LoadState::Ready(album), .. } => {
                for track in &mut album.tracks {
                    set(track);
                }
            }
            ContentState::Playlist { load: LoadState::Ready(playlist), .. } => {
                for track in &mut playlist.tracks {
                    set(track);
                }
                for track in &mut playlist.recommendations {
                    set(track);
                }
            }
            ContentState::Library { load: LoadState::Ready(library), .. } => {
                for track in &mut library.tracks {
                    set(track);
                }
            }
            ContentState::History(LoadState::Ready(history)) => {
                for group in &mut history.groups {
                    for track in &mut group.tracks {
                        set(track);
                    }
                }
            }
            ContentState::Queue(LoadState::Ready(queue)) => {
                if let Some(current) = &mut queue.current {
                    set(current);
                }
                for entry in &mut queue.up_next {
                    set(&mut entry.track);
                }
                for track in &mut queue.recommendations {
                    set(track);
                }
            }
            _ => {}
        }
    }

    /// Remembers a rating for tiles, whose data carries none.
    fn remember_rating(&mut self, video_id: &str, state: LikeState) {
        self.rated.retain(|(id, _)| id != video_id);
        if self.rated.len() >= MAX_RATED {
            self.rated.pop_front();
        }
        self.rated.push_back((video_id.to_owned(), state));
    }

    /// Applies a rating change to rows, page headers and the player bar.
    fn apply_like_state(&mut self, target: &LikeTarget, state: LikeState) {
        match target {
            LikeTarget::Track { video_id } => {
                self.update_track_rows(video_id, state);
                self.remember_rating(video_id, state);
                if let Some(track) = self.player.state.track.as_mut()
                    && track.id == *video_id
                {
                    track.like_status = like_state_to_status(state);
                }
            }
            LikeTarget::Album { browse_id } => {
                if let ContentState::Album { load: LoadState::Ready(album), .. } = &mut self.content
                    && album.id == *browse_id
                {
                    album.like = state;
                }
            }
            LikeTarget::Playlist { playlist_id } => {
                if let ContentState::Playlist { load: LoadState::Ready(playlist), .. } =
                    &mut self.content
                    && playlist.id == *playlist_id
                {
                    playlist.like = state;
                }
            }
        }
    }

    /// Applies one external event.
    ///
    /// Page answers for a route that is no longer current are ignored, which is
    /// what keeps a slow album load from overwriting the page the user navigated to.
    pub fn apply_event(&mut self, event: UiEvent) {
        if matches!(event, UiEvent::Navigated { .. }) {
            self.take_held_home();
        }
        match event {
            UiEvent::LibrarySidebar(library) => self.library = *library,
            UiEvent::Startup(startup) => self.startup = Some(*startup),
            UiEvent::PageLoading { route } => {
                if self.route == route && !self.content.set_loading(&route) {
                    self.content = ContentState::for_route(&route);
                }
            }
            UiEvent::PageLoaded { route, page } => {
                if self.route == route {
                    self.content.apply_page(&route, page);
                }
            }
            UiEvent::PageFailed { route, error } => {
                if self.route == route {
                    self.content.apply_error(&route, error);
                }
            }
            UiEvent::SongLinks(links) => {
                self.song_links.retain(|old| old.video_id != links.video_id);
                self.song_links.push(*links);
                if self.song_links.len() > 16 {
                    self.song_links.remove(0);
                }
            }
            UiEvent::PlayerState(state) => {
                self.player.state = *state;
                if self.player.availability != PlayerAvailability::Running
                    && !matches!(self.player.availability, PlayerAvailability::Unavailable { .. })
                {
                    self.player.availability = PlayerAvailability::Running;
                }
                // A rating that came from YouTube Music (the page probe) is shared
                // with rows for the same track. Unknown stays unknown and never
                // overwrites a rating that the response did contain.
                let known = self.player.state.track.as_ref().and_then(|track| {
                    (track.like_status != LikeStatus::Unknown)
                        .then(|| (track.id.clone(), like_status_to_state(track.like_status)))
                });
                if let Some((video_id, state)) = known {
                    self.update_track_rows(&video_id, state);
                    self.remember_rating(&video_id, state);
                }
            }
            UiEvent::LikeChanged { target, state } => {
                self.apply_like_state(&target, state);
            }
            UiEvent::PlayerAvailability(availability) => {
                self.player.availability = availability;
            }
            UiEvent::Account(account) => {
                self.account = account;
            }
            UiEvent::ConfirmSignIn(show) => self.confirm_sign_in = show,
            UiEvent::AccountStatus { checking, unconfirmed, context_invalid } => {
                self.account_checking = checking;
                self.account_unconfirmed = unconfirmed;
                self.account_context_invalid = context_invalid;
            }
            UiEvent::WindowState(state) => {
                self.window = state;
            }
            UiEvent::Toast(toast) => self.push_toast(toast),
            UiEvent::Mood(mood) => {
                self.mood = mood;
            }
            UiEvent::Focus(focus) => self.focus = *focus,
            UiEvent::Navigated { route, kind } => match kind {
                NavigationKind::Push => self.navigate(route),
                NavigationKind::Back => {
                    let _ = self.history.back();
                    self.route = route;
                    self.content = ContentState::for_route(&self.route);
                }
                NavigationKind::Forward => {
                    let _ = self.history.forward();
                    self.route = route;
                    self.content = ContentState::for_route(&self.route);
                }
                NavigationKind::Reload => {
                    self.route = route;
                    self.content = ContentState::for_route(&self.route);
                }
            },
            UiEvent::LyricsLoading { video_id } => {
                self.lyrics =
                    LyricsView { video_id: Some(video_id), load: LyricsLoadView::Loading };
            }
            UiEvent::LyricsLoaded { video_id, lyrics } => {
                if self.lyrics.video_id.as_deref() == Some(video_id.as_str())
                    || self.lyrics.video_id.is_none()
                {
                    self.lyrics = LyricsView {
                        video_id: Some(video_id),
                        load: LyricsLoadView::Loaded(lyrics),
                    };
                }
            }
            UiEvent::LyricsFailed { video_id, error } => {
                if self.lyrics.video_id.as_deref() == Some(video_id.as_str()) {
                    self.lyrics.load = LyricsLoadView::Failed(error);
                }
            }
            UiEvent::AuthorizationRequest(request) => {
                self.authorizations.retain(|item| item.request_id != request.request_id);
                self.authorizations.push(request);
            }
            UiEvent::AuthorizationResolved { request_id, .. } => {
                self.authorizations.retain(|item| item.request_id != request_id);
            }
            UiEvent::UpdaterState(state) => self.updater = state,
            // Notices only; what Settings shows comes with `UpdaterState`.
            UiEvent::UpdateReady(_) | UiEvent::UpdateFailed(_) => {}
            UiEvent::IntegrationError(error) => {
                self.integration_errors.retain(|item| item.name != error.name);
                self.integration_errors.push(error);
            }
            UiEvent::IntegrationErrorDismissed { name } => {
                self.integration_errors.retain(|item| item.name != name);
            }
            UiEvent::LegacyImportAvailable { keys } => {
                self.legacy_import = Some(LegacyImportPrompt { keys });
            }
            UiEvent::Home(home) => {
                // Cards already on screen do not change under the user's eyes.
                if self.route == Route::Home && self.content.is_ready() && has_cards(&self.home) {
                    self.held_home = (*home != self.home).then_some(home);
                } else {
                    self.held_home = None;
                    self.home = *home;
                }
            }
            UiEvent::NotInterested(ids) => {
                // The user's own choice does apply at once.
                let keep = |cards: &mut std::sync::Arc<[HomeCard]>| {
                    if cards.iter().any(|card| ids.contains(&card.id)) {
                        *cards = cards.iter().filter(|c| !ids.contains(&c.id)).cloned().collect();
                    }
                };
                keep(&mut self.home.quick);
                keep(&mut self.home.discover);
                self.not_interested = ids;
            }
            UiEvent::HomeHidden { shelves, cards } => {
                self.hidden_shelves = shelves;
                self.hidden_cards = cards;
            }
            UiEvent::LoadMoreFinished { route, ok } => {
                self.load_more_seq = self.load_more_seq.saturating_add(1);
                self.load_more_route = Some(route);
                self.load_more_ok = ok;
            }
        }
    }

    /// Adds a toast, dropping the oldest when [`MAX_TOASTS`] is exceeded.
    pub fn push_toast(&mut self, mut toast: Toast) {
        toast.message = plain_message(&toast.message);
        // The same message is never shown twice.
        self.toasts.retain(|shown| shown.message != toast.message);
        if self.toasts.len() >= MAX_TOASTS {
            self.toasts.pop_front();
        }
        self.toasts.push_back(toast);
    }

    /// Dismisses the toast at `index`, if it exists.
    pub fn dismiss_toast(&mut self, index: usize) {
        if index < self.toasts.len() {
            self.toasts.remove(index);
        }
    }

    /// Enables or clears High Contrast.
    pub fn set_high_contrast(&mut self, enabled: bool) {
        self.high_contrast = enabled;
        self.theme = ThemeTokens::dark().with_high_contrast(enabled);
    }

    /// Applies a controller-loaded page directly (convenience for offline shells).
    pub fn set_page(&mut self, route: Route, page: LoadedPage) {
        if self.route == route {
            self.content.apply_page(&route, page);
        }
    }

    /// Applies a controller-loaded error directly (convenience for offline shells).
    pub fn set_error(&mut self, route: Route, error: ApiError) {
        if self.route == route {
            self.content.apply_error(&route, error);
        }
    }

    /// Navigates to a library tab.
    pub fn open_library(&mut self, section: LibrarySection) {
        self.navigate(Route::Library { section });
    }
}

impl Default for ViewModel {
    fn default() -> Self {
        Self::new(ThemeTokens::default())
    }
}

fn has_cards(home: &HomeVm) -> bool {
    [&home.quick, &home.releases, &home.genres, &home.discover].iter().any(|c| !c.is_empty())
}

fn like_state_to_status(state: LikeState) -> LikeStatus {
    match state {
        LikeState::Unknown => LikeStatus::Unknown,
        LikeState::Indifferent => LikeStatus::Indifferent,
        LikeState::Liked => LikeStatus::Like,
        LikeState::Disliked => LikeStatus::Dislike,
    }
}

fn like_status_to_state(status: LikeStatus) -> LikeState {
    match status {
        LikeStatus::Unknown => LikeState::Unknown,
        LikeStatus::Indifferent => LikeState::Indifferent,
        LikeStatus::Like => LikeState::Liked,
        LikeStatus::Dislike => LikeState::Disliked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_api::{HomePage, PageToken, Shelf};
    use ytm_core::{Track, VideoState};

    fn home(title: &str) -> HomePage {
        HomePage {
            shelves: vec![Shelf {
                title: title.into(),
                subtitle: None,
                items: Vec::new(),
                continuation: Some(PageToken::new("home:1")),
            }],
            continuation: None,
        }
    }

    #[test]
    fn starts_at_home_and_navigates_with_history() {
        let mut vm = ViewModel::default();
        assert_eq!(vm.route, Route::Home);
        assert_eq!(vm.history.len(), 1);
        assert!(vm.content.is_loading());

        let album = Route::Album { id: "MPREb_1".into() };
        vm.navigate(album.clone());
        assert_eq!(vm.route, album);
        assert!(vm.content.matches_route(&album));
        assert!(vm.content.is_loading());

        let artist = Route::Artist { id: "UC1".into() };
        vm.navigate(artist.clone());
        assert_eq!(vm.back(), Some(album.clone()));
        assert!(vm.history.can_forward());
        assert_eq!(vm.forward(), Some(artist));
        assert!(vm.forward().is_none());

        vm.open_library(LibrarySection::Albums);
        assert_eq!(vm.route, Route::Library { section: LibrarySection::Albums });
    }

    #[test]
    fn page_events_apply_only_to_the_current_route() {
        let mut vm = ViewModel::default();
        vm.apply_event(UiEvent::PageLoading { route: Route::Home });
        assert!(vm.content.is_loading());

        let stale_route = Route::Artist { id: "UC1".into() };
        vm.apply_event(UiEvent::PageLoaded {
            route: stale_route.clone(),
            page: LoadedPage::Artist(ytm_api::ArtistPage {
                id: "UC1".into(),
                name: "Artist".into(),
                description: None,
                artwork: None,
                subscribers: None,
                top_tracks: Vec::new(),
                albums: Vec::new(),
                singles: Vec::new(),
                related: Vec::new(),
                continuation: None,
            }),
        });
        assert!(vm.content.is_loading(), "stale answer must not touch Home");

        vm.apply_event(UiEvent::PageLoaded {
            route: Route::Home,
            page: LoadedPage::Home(home("Shelf")),
        });
        assert_eq!(vm.content, ContentState::Home(crate::route::LoadState::Ready(home("Shelf"))));

        vm.apply_event(UiEvent::PageFailed { route: Route::Home, error: ApiError::Offline });
        assert_eq!(
            vm.content,
            ContentState::Home(crate::route::LoadState::Failed(ApiError::Offline))
        );

        vm.navigate(stale_route.clone());
        vm.apply_event(UiEvent::PageFailed { route: stale_route, error: ApiError::SessionExpired });
        assert!(matches!(
            vm.content,
            ContentState::Artist {
                load: crate::route::LoadState::Failed(ApiError::SessionExpired),
                ..
            }
        ));
    }

    #[test]
    fn player_account_theme_and_window_events_update_state() {
        let mut vm = ViewModel::default();
        let state = PlayerState {
            track_state: VideoState::Playing,
            volume: 42,
            track: Some(Track::placeholder("v1")),
            ..PlayerState::default()
        };
        vm.apply_event(UiEvent::PlayerState(Box::new(state.clone())));
        assert_eq!(vm.player.availability, PlayerAvailability::Running);
        assert!(vm.player.is_playing());
        assert_eq!(vm.player.state.volume, 42);
        assert_eq!(vm.player.state.track.as_ref().unwrap().id, "v1");
        assert_eq!(vm.player.progress_fraction(), 0.0);

        let unavailable = PlayerAvailability::Unavailable { reason: "host crashed".into() };
        vm.apply_event(UiEvent::PlayerAvailability(unavailable.clone()));
        assert_eq!(vm.player.availability, unavailable);
        // A later state event does not mask a recorded failure.
        vm.apply_event(UiEvent::PlayerState(Box::new(state)));
        assert!(matches!(vm.player.availability, PlayerAvailability::Unavailable { .. }));

        vm.apply_event(UiEvent::Account(AccountState::Expired));
        assert_eq!(vm.account, AccountState::Expired);
        vm.apply_event(UiEvent::AccountStatus {
            checking: false,
            unconfirmed: true,
            context_invalid: false,
        });
        assert!(vm.account_unconfirmed);
        assert!(!vm.account_checking);
        vm.apply_event(UiEvent::AccountStatus {
            checking: false,
            unconfirmed: false,
            context_invalid: false,
        });
        assert!(!vm.account_unconfirmed);
        vm.apply_event(UiEvent::WindowState(WindowState { maximized: true, ..Default::default() }));
        assert!(vm.window.maximized);
    }

    #[test]
    fn home_cards_on_screen_change_only_at_the_next_opening() {
        let cards = |id: &str| HomeVm {
            quick: std::sync::Arc::from(vec![HomeCard {
                id: id.into(),
                title: id.into(),
                subtitle: String::new(),
                covers: Vec::new(),
                open: HomeOpen::Page(Route::History),
                play: None,
            }]),
            ..HomeVm::default()
        };
        let mut vm = ViewModel::default();
        vm.apply_event(UiEvent::Home(Box::new(cards("old"))));
        vm.set_page(Route::Home, LoadedPage::Home(home("Shelf")));
        vm.apply_event(UiEvent::Home(Box::new(cards("new"))));
        assert_eq!(vm.home, cards("old"));
        vm.navigate(Route::History);
        vm.navigate(Route::Home);
        assert_eq!(vm.home, cards("new"));
    }

    #[test]
    fn a_message_is_shown_once_and_without_technical_prefixes() {
        let mut vm = ViewModel::default();
        for _ in 0..2 {
            vm.apply_event(UiEvent::Toast(Toast::error("Failed: player backend error: nope")));
        }
        assert_eq!(vm.toasts.len(), 1);
        assert_eq!(vm.toasts[0].message, "Failed: nope");
    }

    #[test]
    fn toasts_are_bounded_and_dismissable() {
        let mut vm = ViewModel::default();
        for i in 0..(MAX_TOASTS + 2) {
            vm.apply_event(UiEvent::Toast(Toast::info(format!("toast {i}"))));
        }
        assert_eq!(vm.toasts.len(), MAX_TOASTS);
        assert_eq!(vm.toasts.front().unwrap().message, "toast 2");
        vm.dismiss_toast(0);
        assert_eq!(vm.toasts.front().unwrap().message, "toast 3");
        vm.dismiss_toast(999);
        assert_eq!(vm.toasts.len(), MAX_TOASTS - 1);

        let mut vm2 = ViewModel::default();
        vm2.apply_event(UiEvent::Toast(Toast::error("bad")));
        assert_eq!(vm2.toasts.back().unwrap().kind, ToastKind::Error);
        vm2.set_page(Route::Home, LoadedPage::Home(home("x")));
        assert!(vm2.content.is_ready());
        vm2.set_error(Route::Home, ApiError::Offline);
        assert!(vm2.content.matches_route(&Route::Home));
        vm2.reload();
        assert!(vm2.content.is_loading());
    }
}
