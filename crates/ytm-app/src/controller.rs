//! The UI-action controller: navigation generations, API cancellation, session,
//! optimistic likes and player dispatch.
//!
//! Every [`UiAction`] is handled on the UI thread only for local view-model changes;
//! API and player work is handed to a [`TaskRunner`] worker. Results return as
//! [`UiEvent`]s through the [`UiChannel`], which is the only thing that wakes the UI.
//!
//! Stale answers are dropped twice: cancellation is requested on supersession and the
//! completion checks its request id/generation against the current one before emitting
//! anything.

use std::cell::Cell;
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use ytm_api::testing::block_on;
use ytm_api::{
    AccountProfile, AccountState, ApiError, Cancellation, ConfirmDelete, DeletePlaylistRequest,
    LikeState, LikeTarget, MusicApi, PageToken, PlayReport, PlaylistEdit, QueueEntry, QueuePage,
    SearchPage, Session, Track,
};
use ytm_core::command::QueueAddRequest;
use ytm_core::event::IntegrationState;
use ytm_core::testing::block_on as block_on_core;
use ytm_core::{
    Command, CoreError, Event, LikeStatus, NavigateTarget, PlaybackSignal, PlayerBackend,
    PlayerState, Queue, QueueItem, Subscription, VideoState, ViewStatus,
};
use ytm_state::{StateStore, StateUpdate};
use ytm_store::SettingsStore;
use ytm_ui::pages::PlaylistChoice;
use ytm_ui::route::{ContentState, LoadState};
use ytm_ui::view_model::StartupStepState;
use ytm_ui::{
    NavigationHistory, NavigationKind, PlayerAvailability, Route, Toast, UiAction, UiEvent,
    ViewModel,
};

use crate::account_context::PageAccountContext;
use crate::cache::HomeCache;
use crate::channel::UiChannel;
use crate::lifecycle::Lifecycle;
use crate::resume::{RESUME_FILE, ResumeStore};
use crate::runner::TaskRunner;
use crate::session::SessionSink;
use crate::sign_in::{SignIn, SignInError};
use crate::sign_in_start::{self, SignInStarter};
use crate::vault::{PersistingSink, SessionVault, Stored};
use ytm_recommend::Feedback;

use ytm_ui::LoadedPage as UiLoadedPage;

#[path = "controller_discover.rs"]
mod discovery;
#[path = "controller_focus.rs"]
mod focus_playlists;
#[path = "controller_sidebar.rs"]
mod library_sidebar;
#[path = "controller_renew.rs"]
mod renew;
#[path = "controller_warm.rs"]
mod warm;
pub use warm::{PREFETCH_CONCURRENCY, PREFETCH_QUEUE_LIMIT};
pub(crate) use warm::{STARTUP_LIMIT, WARM_GAP, initial_startup_vm};

/// Called off the UI thread when a page (foreground or background-prefetched)
/// arrives, so its artwork can be queued for the shared artwork store.
pub type ArtworkPrefetchHook = Arc<dyn Fn(&ytm_ui::LoadedPage) + Send + Sync>;

/// How many player host starts may fail inside [`RestartPolicy::window`] before the
/// controller stops retrying until the window passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    /// Maximum failed starts in the window.
    pub max_attempts: usize,
    /// Rolling window.
    pub window: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self { max_attempts: 3, window: Duration::from_secs(60) }
    }
}

/// The seam for player-host operations.
pub trait HostControl: Send + Sync {
    /// Drops the webview's account state (keeps its profile).
    fn sign_out(&self) -> Result<(), CoreError>;

    /// Reads an existing webview profile session at startup (`None` for demo hosts).
    fn export_session(&self) -> Result<Option<Session>, CoreError> {
        Ok(None)
    }
    /// Asks the running player process for a fresh export of the webview cookie
    /// jar (starting it once when it is not running). Default reuses `export_session`.
    fn refresh_session(&self) -> Result<Option<Session>, CoreError> {
        self.export_session()
    }
    /// User-initiated retry of a stalled stream.
    fn retry_stream(&self) -> Result<(), CoreError> {
        Err(CoreError::Unsupported("stream retry".to_string()))
    }
    /// Ensures the page is loading so it can publish its account context.
    fn prepare_context_probe(&self) -> Result<(), CoreError> {
        Ok(())
    }
    /// Whether the supervised player host is in a typed failed state and needs an
    /// explicit restart before commands can run again.
    fn host_failed(&self) -> bool {
        false
    }
    /// Explicitly restarts the player host after a failure (or reloads it).
    fn retry_host(&self) -> Result<(), CoreError> {
        self.retry_stream()
    }
}

/// The host while no sign-in source exists: there is no session to read, and
/// signing out only has to forget the app's own copy. Signed-out playback needs
/// nothing from it.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoSignInHost;

impl HostControl for NoSignInHost {
    fn sign_out(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

/// No-op host used by the demo binary.
#[derive(Debug, Default, Clone, Copy)]
pub struct DemoHostControl;

impl HostControl for DemoHostControl {
    fn sign_out(&self) -> Result<(), CoreError> {
        Ok(())
    }
    fn retry_stream(&self) -> Result<(), CoreError> {
        Ok(())
    }
    fn retry_host(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

/// Constructor inputs for a [`Controller`].
pub struct ControllerConfig {
    /// The browsing API (DemoApi or the real InnerTube client).
    pub api: Arc<dyn MusicApi>,
    /// The playback backend (fake demo or the real host-backed backend).
    pub backend: Arc<dyn PlayerBackend>,
    /// Settings store.
    pub store: SettingsStore,
    /// Persisted runtime state.
    pub state: StateStore,
    /// Receives session changes and the initial rotation.
    pub session_sink: Arc<dyn SessionSink>,
    /// Player-host seam.
    pub host: Arc<dyn HostControl>,
    /// Window lifecycle.
    pub lifecycle: Arc<Lifecycle>,
    /// UI event/wake channel.
    pub channel: UiChannel,
    /// Background task spawner.
    pub runner: Arc<dyn TaskRunner>,
    /// Cache written after a successful home fetch.
    pub home_cache: Option<HomeCache>,
    /// Player restart budget.
    pub restart_policy: RestartPolicy,
}

struct Pending {
    id: u64,
    cancel: Cancellation,
    generation: u64,
    /// Announced with a loading state, which the answer has to replace.
    shown: bool,
}

struct LikePending {
    id: u64,
    /// The override and rating in place before the first of the unanswered clicks.
    confirmed_override: Option<LikeStatus>,
    confirmed_like: Option<LikeState>,
}

enum PlayerJob {
    Commands {
        commands: Vec<Command>,
        start: PlayerStart,
        /// Saved session (with its queue) to give the engine before the commands.
        restore: Option<Box<PlayerState>>,
    },
    Retry,
    ReleaseIdle,
}

/// What the player worker must start before executing queued commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayerStart {
    /// The backend is already running and the host is usable.
    None,
    /// Start the player backend (first playback or after a full stop).
    Start,
    /// The host process failed; restart it and keep the queued commands.
    RestartHost,
}

/// Longest wait for the account check of a new sign-in.
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(30);

/// Most Home continuation pages fetched ahead after the first page at start-up.
const HOME_AUTO_PAGES: usize = 2;

/// Result of asking the webview profile for a fresh session after an API request
/// came back signed out or unauthorised.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RefreshOutcome {
    /// A fresh export was installed; the caller may retry its request once.
    Refreshed,
    /// Another refresh/rotation already replaced the session since the request
    /// started; retry once with the current session without asking again.
    AlreadyFresh,
    /// The last refresh was too recent; do not ask the player again yet.
    RateLimited,
    /// The player/profile had no signed-in session to export.
    NoSession,
    /// The player refresh failed; the error string never contains session data.
    Failed(String),
    /// A fresh export was obtained but its account could not be verified.
    Unverified(String),
    /// The sign-in could not be renewed or checked now; it is kept.
    Unreachable,
    /// The renewed session was refused.
    Rejected,
    /// The user signed out while the request/refresh was in flight.
    SignedOut,
    /// The account/session changed while the request/refresh was in flight.
    AccountChanged,
    /// The refreshed session has no complete/usable account context.
    ContextInvalid,
}

struct RefreshGate {
    in_flight: bool,
    flight_id: u64,
    last_attempt: Option<Instant>,
    last_attempt_generation: u64,
    last_completed_flight: u64,
    last_outcome: Option<RefreshOutcome>,
}

/// Immutable snapshot of the session a request belongs to. `generation` changes
/// only when the account/session is replaced, signed out or expired, so a
/// same-account cookie rotation keeps requests alive while an account switch
/// cannot let an old request or retry go out under the new account.
#[derive(Clone)]
struct RequestSession {
    generation: u64,
    session: Option<Session>,
}

/// Stable account identifier used to compare two verified profiles. Display names
/// are never used: brand channels and multiple accounts in one Google login can
/// share a display name.
#[derive(Clone, PartialEq, Eq)]
enum StableAccountId {
    Channel(String),
    Handle(String),
    DataSync(String),
}

impl std::fmt::Debug for StableAccountId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Channel(value) => f
                .debug_struct("StableAccountId")
                .field("kind", &"channel")
                .field("len", &value.len())
                .finish(),
            Self::Handle(value) => f
                .debug_struct("StableAccountId")
                .field("kind", &"handle")
                .field("len", &value.len())
                .finish(),
            Self::DataSync(value) => f
                .debug_struct("StableAccountId")
                .field("kind", &"datasync")
                .field("len", &value.len())
                .finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct AccountIdentity {
    stable: StableAccountId,
    auth_user: u32,
    page_id: Option<String>,
}

impl std::fmt::Debug for AccountIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountIdentity")
            .field("stable", &self.stable)
            .field("auth_user", &self.auth_user)
            .field("has_page_id", &self.page_id.is_some())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AccountMatch {
    Same,
    Different,
    Unverified(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum VerifiedCandidate {
    /// The service says these cookies are no longer signed in.
    Rejected,
    SignedIn(AccountProfile),
    Unverified(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ApplyOutcome {
    SameAccount(u64),
    NewAccount(u64),
    SignedOut,
    AccountChanged,
    Unverified(String),
    ContextInvalid(u64),
}

/// How a player report differs from the previous one.
enum PlayerStep {
    Same,
    Position,
    Change,
}

thread_local! {
    static STATE_LOCKS_HELD: Cell<usize> = const { Cell::new(0) };
    static WAKE_PENDING: Cell<bool> = const { Cell::new(false) };
    static SINK_PENDING: Cell<bool> = const { Cell::new(false) };
    static GATES_HELD: Cell<usize> = const { Cell::new(0) };
    static DELIVERING: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy)]
enum SinkOp {
    Set,
    Rotate,
}

/// A queued session change: sequence number, operation, session and generation.
type QueuedSession = (u64, SinkOp, Option<Session>, u64);

struct StateGuard<'a> {
    guard: Option<std::sync::MutexGuard<'a, ControlState>>,
    inner: &'a Inner,
}

impl std::ops::Deref for StateGuard<'_> {
    type Target = ControlState;

    fn deref(&self) -> &ControlState {
        self.guard.as_ref().expect("held until drop")
    }
}

impl std::ops::DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut ControlState {
        self.guard.as_mut().expect("held until drop")
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        self.guard = None;
        let held = STATE_LOCKS_HELD.get() - 1;
        STATE_LOCKS_HELD.set(held);
        if held > 0 {
            return;
        }
        if WAKE_PENDING.replace(false) {
            self.inner.channel.wake();
        }
        self.inner.deliver_pending_sessions();
    }
}

/// The session gate, read or write. Sessions published while it is held are
/// delivered once it is released.
struct GateGuard<'a, G> {
    guard: Option<G>,
    inner: &'a Inner,
}

impl<'a, G> GateGuard<'a, G> {
    fn new(guard: G, inner: &'a Inner) -> Self {
        GATES_HELD.set(GATES_HELD.get() + 1);
        Self { guard: Some(guard), inner }
    }
}

impl<G> Drop for GateGuard<'_, G> {
    fn drop(&mut self) {
        self.guard = None;
        GATES_HELD.set(GATES_HELD.get() - 1);
        self.inner.deliver_pending_sessions();
    }
}

/// The least time between account checks asked for by pressing play.
const PLAY_RECHECK_SPACING: Duration = Duration::from_secs(10);

struct ControlState {
    next_id: u64,
    current_route: Route,
    history: NavigationHistory,
    generation: u64,
    pending_page: Option<Pending>,
    pending_more: Option<Pending>,
    pending_account: Option<Pending>,
    pages: crate::pages::Pages,
    /// Background loads active or queued, with the click that waits for each.
    prefetching: HashMap<Route, warm::Prefetch>,
    /// Routes waiting for a free background load slot, newest at the back.
    prefetch_queue: VecDeque<Route>,
    /// A bot check, block or rate limit ended background loading.
    prefetch_stopped: bool,
    /// No new background load starts before this instant after an offline error.
    prefetch_offline_until: Option<Instant>,
    /// Whether the Home page loaded at start-up may fetch its further shelves
    /// ahead (bounded) once the first page is there.
    auto_home: bool,
    /// How many Home continuation pages this run has fetched ahead.
    home_auto_pages: usize,
    like_overrides: HashMap<String, LikeStatus>,
    pending_likes: HashMap<String, LikePending>,
    /// One write at a time per rated item, so YouTube Music gets them in click order.
    like_gates: HashMap<String, Arc<Mutex<()>>>,
    /// The saved playback shown before the player host has reported a track.
    restored: Option<PlayerState>,
    next_write_id: u64,
    session: Option<Session>,
    session_generation: u64,
    /// Increments whenever the in-memory cookie header changes, including a
    /// same-account refresh that does not change `session_generation`.
    session_revision: u64,
    account: AccountState,
    availability: PlayerAvailability,
    restart_attempts: Vec<Instant>,
    stale_dropped: u64,
    cancelled_requests: u64,
    tray_released: Option<(String, Option<String>, f64)>,
    /// The queue on show was made by the app and never played: it is not the
    /// session to continue next time.
    offered: bool,
    player_release_pending: bool,
    sign_out_in_progress: bool,
    account_checking: bool,
    /// A page was wanted while the stored sign-in was checked and not asked for.
    page_owed: bool,
    account_unconfirmed: bool,
    account_context_invalid: bool,
    context_check_seq: u64,
    /// When pressing play last asked for the account check again.
    play_recheck: Option<Instant>,
    context_verify_running: bool,
    pending_context: Option<PendingContextCheck>,
    /// The player queue the queue page was last brought in line with.
    queue_seen: Option<(usize, Vec<String>)>,
    /// Since when the queue page has disagreed with an unchanged player queue.
    queue_drift: Option<Instant>,
    /// Songs removed by the last Clear queue, for its toast Undo.
    queue_undo: Option<ClearedQueueUndo>,
    /// Entry removed by the last "Not interested" on a queue row, for its Undo.
    not_interested_undo: Option<NotInterestedUndo>,
    /// The song just skipped by "Not interested", while Undo is offered.
    skipped_undo: Option<(String, Instant)>,
}

struct ClearedQueueUndo {
    items: Vec<QueueItem>,
    entries: Vec<QueueEntry>,
    expires_at: Instant,
}

struct NotInterestedUndo {
    video_id: String,
    index: usize,
    item: QueueItem,
    entry: QueueEntry,
    page_index: Option<usize>,
    expires_at: Instant,
}

const UNDO_LIFETIME: Duration = Duration::from_secs(6);

#[derive(Clone)]
struct PendingContextCheck {
    seq: u64,
    context: Option<PageAccountContext>,
}

struct Inner {
    api: Arc<dyn MusicApi>,
    backend: Arc<dyn PlayerBackend>,
    store: SettingsStore,
    state: StateStore,
    resume: ResumeStore,
    session_sink: Arc<PersistingSink>,
    host: Arc<dyn HostControl>,
    sign_in: RwLock<Arc<dyn SignInStarter>>,
    lifecycle: Arc<Lifecycle>,
    channel: UiChannel,
    runner: Arc<dyn TaskRunner>,
    startup: Mutex<warm::Startup>,
    warmed: std::sync::atomic::AtomicBool,
    home_cache: Option<HomeCache>,
    restart_policy: RestartPolicy,
    control: Mutex<ControlState>,
    sink_queue: Mutex<VecDeque<QueuedSession>>,
    sink_delivery: Mutex<()>,
    /// Ordering between session changes and API requests: every published
    /// session change has a sequence number, and a request waits until the
    /// sink has delivered up to the latest published change before it may use
    /// the API client. Otherwise a request can race ahead of a newly installed
    /// session and be rejected as signed out.
    sink_published: AtomicU64,
    sink_delivered: AtomicU64,
    delivery_wait: Mutex<()>,
    delivery_cv: Condvar,
    /// The sidebar's playlist list and where it is kept.
    sidebar: Mutex<crate::sidebar::State>,
    sidebar_dir: std::sync::OnceLock<std::path::PathBuf>,
    /// Focus mood, community playlists and their 24 h cache.
    focus: Mutex<crate::focus::State>,
    /// Pause between two focus searches (tests shorten it).
    focus_search_gap_ms: AtomicU64,
    /// Counts playlist play clicks: the last one wins.
    playlist_asked: AtomicU64,
    sign_in_epoch: AtomicU64,
    player_tx: Mutex<Sender<PlayerJob>>,
    /// Changes with every sleep timer choice, so an older timer gives up.
    sleep_timer: AtomicU64,
    refresh_gate: Mutex<RefreshGate>,
    refresh_cv: Condvar,
    renewal: renew::State,
    refresh_min_interval_ms: AtomicU64,
    /// Wait before asking again about a membership that no answer stated.
    membership_recheck_ms: AtomicU64,
    /// That was asked for in this run.
    membership_rechecked: AtomicBool,
    /// Bound for one candidate-session verification and for waiting on another
    /// worker's refresh flight (tests shorten it).
    session_timeout_ms: AtomicU64,
    /// Serialises requests that carry an account session against changes to that
    /// session (account switch, sign-out, expiry). Same-account cookie rotation
    /// does not take the write side because it happens inside an in-flight call.
    session_gate: RwLock<()>,
    /// Makes reading the optimistic ratings and sending the player state one
    /// step, so a rolled-back like cannot be re-sent by a slower thread.
    rated_emit: Mutex<()>,
    /// The last player state sent to the UI, to tell a position report apart.
    sent_player: Mutex<Option<PlayerState>>,
    bus: ytm_core::EventBus<Event>,
    bus_subscription: Mutex<Option<Subscription<Event>>>,
    _id: AtomicU64,
    /// Recommendations and the queue slides; unset where discovery is off.
    discover: std::sync::OnceLock<crate::discover::Handle>,
    /// Optional artwork prefetch hook, installed by the app driver.
    artwork_prefetch: RwLock<Option<ArtworkPrefetchHook>>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.control.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("Controller")
            .field("route", &state.current_route)
            .field("generation", &state.generation)
            .field("availability", &state.availability)
            .field("signed_in", &state.session.is_some())
            .finish()
    }
}

/// The UI-action controller.
#[derive(Clone)]
pub struct Controller {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Controller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl Controller {
    /// Builds the controller and subscribes it to the player event bus.
    pub fn new(config: ControllerConfig) -> Self {
        let bus = config.backend.state_events();
        let control = ControlState {
            next_id: 1,
            current_route: Route::Home,
            history: NavigationHistory::new(Route::Home),
            generation: 0,
            pending_page: None,
            pending_more: None,
            pending_account: None,
            pages: Default::default(),
            prefetching: HashMap::new(),
            prefetch_queue: VecDeque::new(),
            prefetch_stopped: false,
            prefetch_offline_until: None,
            auto_home: false,
            home_auto_pages: 0,
            like_overrides: HashMap::new(),
            pending_likes: HashMap::new(),
            like_gates: HashMap::new(),
            restored: None,
            next_write_id: 1,
            session: None,
            session_generation: 0,
            session_revision: 0,
            account: AccountState::SignedOut,
            availability: if config.backend.is_started() {
                PlayerAvailability::Running
            } else {
                PlayerAvailability::Idle
            },
            restart_attempts: Vec::new(),
            stale_dropped: 0,
            cancelled_requests: 0,
            tray_released: None,
            offered: false,
            player_release_pending: false,
            sign_out_in_progress: false,
            account_checking: false,
            page_owed: false,
            account_unconfirmed: false,
            account_context_invalid: false,
            context_check_seq: 0,
            play_recheck: None,
            context_verify_running: false,
            pending_context: None,
            queue_seen: None,
            queue_drift: None,
            queue_undo: None,
            not_interested_undo: None,
            skipped_undo: None,
        };
        let focus_path = config.state.settings().paths().user_data().join(crate::focus::FILE);
        let focus = crate::focus::State::load(focus_path, crate::focus::now_unix());
        let (player_tx, player_rx) = mpsc::channel::<PlayerJob>();
        let old_cubic_volume = config.store.get_bool("playback.ratioVolume").unwrap_or(false);
        let inner = Arc::new(Inner {
            api: config.api,
            backend: config.backend,
            store: config.store,
            resume: ResumeStore::load(
                config.state.settings().paths().user_data().join(RESUME_FILE),
                old_cubic_volume,
            ),
            state: config.state,
            session_sink: Arc::new(PersistingSink::new(config.session_sink)),
            host: config.host,
            sign_in: RwLock::new(Arc::new(sign_in_start::Unavailable)),
            lifecycle: config.lifecycle,
            channel: config.channel,
            runner: config.runner,
            home_cache: config.home_cache,
            startup: Default::default(),
            warmed: Default::default(),
            restart_policy: config.restart_policy,
            control: Mutex::new(control),
            sink_queue: Mutex::new(VecDeque::new()),
            sink_delivery: Mutex::new(()),
            sink_published: AtomicU64::new(0),
            sink_delivered: AtomicU64::new(0),
            delivery_wait: Mutex::new(()),
            delivery_cv: Condvar::new(),
            sidebar: Mutex::default(),
            sidebar_dir: std::sync::OnceLock::new(),
            focus: Mutex::new(focus),
            focus_search_gap_ms: AtomicU64::new(700),
            playlist_asked: AtomicU64::new(0),
            sign_in_epoch: AtomicU64::new(0),
            player_tx: Mutex::new(player_tx),
            sleep_timer: AtomicU64::new(0),
            refresh_gate: Mutex::new(RefreshGate {
                in_flight: false,
                flight_id: 0,
                last_attempt: None,
                last_attempt_generation: 0,
                last_completed_flight: 0,
                last_outcome: None,
            }),
            refresh_cv: Condvar::new(),
            renewal: renew::State::default(),
            refresh_min_interval_ms: AtomicU64::new(2_000),
            membership_recheck_ms: AtomicU64::new(60_000),
            membership_rechecked: AtomicBool::new(false),
            session_timeout_ms: AtomicU64::new(90_000),
            session_gate: RwLock::new(()),
            rated_emit: Mutex::new(()),
            sent_player: Mutex::new(None),
            bus: bus.clone(),
            bus_subscription: Mutex::new(None),
            _id: AtomicU64::new(1),
            discover: std::sync::OnceLock::new(),
            artwork_prefetch: RwLock::new(None),
        });
        if inner.store.writes_in_background() {
            inner.resume.write_in_background();
        }
        inner.emit_initial_focus();
        let weak = Arc::downgrade(&inner);
        let subscription = bus.subscribe(move |event| {
            if let Some(inner) = weak.upgrade() {
                inner.on_bus_event(event);
            }
        });
        *inner.bus_subscription.lock().unwrap_or_else(PoisonError::into_inner) = Some(subscription);
        let worker_inner = Arc::downgrade(&inner);
        let _ = std::thread::Builder::new()
            .name("vyro-player-queue".to_string())
            .stack_size(512 * 1024)
            .spawn(move || player_worker(worker_inner, player_rx));
        Self { inner }
    }

    /// The UI event/wake channel.
    pub fn channel(&self) -> &UiChannel {
        &self.inner.channel
    }

    /// The player event bus (shared with integrations).
    pub fn bus(&self) -> &ytm_core::EventBus<Event> {
        &self.inner.bus
    }

    /// Installs the callback that queues artwork for a newly loaded page.
    pub fn set_artwork_prefetch(&self, hook: ArtworkPrefetchHook) {
        *self.inner.artwork_prefetch.write().unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }

    /// The current route tracked by the controller.
    pub fn current_route(&self) -> Route {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).current_route.clone()
    }

    /// How many stale/cancelled page results were dropped across all requests.
    pub fn stale_dropped(&self) -> u64 {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).stale_dropped
    }

    /// How many requests were cancelled explicitly.
    pub fn cancelled_requests(&self) -> u64 {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).cancelled_requests
    }

    /// The current player availability.
    pub fn player_availability(&self) -> PlayerAvailability {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).availability.clone()
    }

    /// The current account state.
    pub fn account(&self) -> AccountState {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).account.clone()
    }

    /// Whether an account verification is currently in flight (writes are blocked).
    pub fn account_checking(&self) -> bool {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).account_checking
    }

    /// Whether the signed-in account had no stable identifier (writes are blocked).
    pub fn account_unconfirmed(&self) -> bool {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).account_unconfirmed
    }

    /// Whether the page account context was missing/contradictory (writes are blocked).
    pub fn account_context_invalid(&self) -> bool {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).account_context_invalid
    }

    /// Keeps verified sign-ins in `vault` and restores from it at startup.
    pub fn set_session_vault(&self, vault: Arc<SessionVault>) {
        self.inner.session_sink.attach(vault);
    }

    /// Whether restarts restore from stored sign-ins instead of the web view.
    pub fn has_session_vault(&self) -> bool {
        self.inner.session_sink.vault().is_some()
    }

    /// Whether a sign-in change is still on its way into the secret store. Never
    /// blocks: a queue in use counts as pending.
    pub fn session_write_pending(&self) -> bool {
        let queued = self.inner.sink_queue.try_lock().map_or(true, |queue| !queue.is_empty());
        self.inner.session_sink.vault().is_some() && (queued || self.inner.session_sink.pending())
    }

    /// Delivers queued session changes and waits for the stored sign-in's writes.
    pub fn flush_session_vault(&self) {
        self.flush_session_vault_within(Duration::from_secs(3));
    }

    /// [`Self::flush_session_vault`], giving up after `limit`.
    pub fn flush_session_vault_within(&self, limit: Duration) {
        let inner = Arc::clone(&self.inner);
        let (done, ack) = std::sync::mpsc::channel();
        // Delivery can block behind another thread's, so it is waited for, not joined.
        let spawned =
            std::thread::Builder::new().name("ytm-session-flush".to_owned()).spawn(move || {
                inner.deliver_sessions();
                inner.session_sink.flush();
                let _ = done.send(());
            });
        if spawned.is_ok() {
            let _ = ack.recv_timeout(limit);
        }
    }

    /// Restores the stored sign-in locally: saved pages first, then it is checked.
    fn restore_stored_session_local(&self) -> Option<(Session, AccountProfile)> {
        let Some(vault) = self.inner.session_sink.vault().cloned() else {
            self.inner.session_sink.account_known(None);
            return None;
        };
        let started = Instant::now();
        let loaded = vault.load();
        ytm_log::info!("start: stored sign-in read in {} ms", started.elapsed().as_millis());
        // The engine gets it before any play command, so that the first song
        // waits for the check instead of playing signed out.
        self.inner.session_sink.account_known(match &loaded {
            Stored::Session(stored) => Some(stored.0.clone().with_account_context_valid(false)),
            _ => None,
        });
        match loaded {
            Stored::Session(stored) => {
                let (session, profile) = *stored;
                // Name, picture and membership as last confirmed, at once.
                // Writes stay off until the check answers.
                self.inner.emit(UiEvent::Account(AccountState::SignedIn(profile.clone())));
                // The first frame of a signed-in start shows the saved pages
                // while the stored sign-in is checked.
                self.inner.restore_pages(Some(&session.clone().with_account(profile.clone())));
                self.inner.log_stored(&session);
                self.inner.start_renewal_timer();
                // Mark checking before returning, so parallel start-up work does
                // not send a second account request.
                {
                    let mut state = self.inner.lock();
                    if !state.sign_out_in_progress {
                        let unconfirmed = state.account_unconfirmed;
                        self.inner.update_account_flags_locked(
                            &mut state,
                            true,
                            unconfirmed,
                            false,
                        );
                    }
                }
                return Some((session, profile));
            }
            Stored::SignedOut => {}
            Stored::Nothing => ytm_log::info!("stored sign-in: found no"),
        }
        self.inner.restore_pages(None);
        self.inner.startup_account(false);
        None
    }

    /// Revalidates the stored sign-in with the native client. Blocking; never
    /// call on the UI thread. No web view is used.
    pub fn restore_stored_session(&self) {
        let Some((session, profile)) = self.restore_stored_session_local() else {
            return;
        };
        self.inner.revalidate_stored(session, profile, &[5, 20, 60]);
        self.inner.startup_account(true);
    }

    /// Restores the saved pages now and checks the stored sign-in in the
    /// background, so Home and the warm-up can start at once. Never blocks.
    pub fn restore_stored_session_async(&self) {
        let Some((session, profile)) = self.restore_stored_session_local() else {
            return;
        };
        let weak = Arc::downgrade(&self.inner);
        self.inner.runner.spawn(
            "ytm-account-restore",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                inner.revalidate_stored(session, profile, &[5, 20, 60]);
                inner.startup_account(true);
            }),
        );
    }

    /// There is no stored sign-in to wait for: play commands may run.
    pub fn no_stored_session(&self) {
        self.inner.session_sink.account_known(None);
        self.inner.restore_pages(None);
        self.inner.startup_account(false);
    }

    /// Takes a new sign-in: asks the service who it belongs to, installs and
    /// stores it, then answers once on the returned channel. Never blocks; poll
    /// with `try_recv`. The answer arrives within [`SIGN_IN_TIMEOUT`] plus the
    /// transport's own timeout. Close the sign-in view only on `Ok`.
    pub fn submit_sign_in(&self, sign_in: SignIn) -> Receiver<Result<(), SignInError>> {
        let epoch = self.inner.sign_in_epoch.load(Ordering::Acquire);
        let (done, answer) = std::sync::mpsc::channel();
        let weak = Arc::downgrade(&self.inner);
        self.inner.runner.spawn(
            "ytm-sign-in",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                let _ = done.send(inner.complete_sign_in(sign_in, epoch));
            }),
        );
        answer
    }

    /// Blocks (never call on the UI thread) until the running account check ends
    /// or `timeout` passes, then says whether the account is confirmed. The error
    /// is plain text for the user.
    pub fn wait_for_confirmed_account(&self, timeout: Duration) -> Result<(), String> {
        const SIGN_IN_FIRST: &str = "Sign in first so the native engine can use your account.";
        let deadline = Instant::now() + timeout;
        loop {
            {
                let state = self.inner.lock();
                let busy = state.account_checking || state.context_verify_running;
                if !busy || Instant::now() >= deadline {
                    let reason = match (&state.account, &state.session) {
                        (AccountState::Expired, _) => "Your sign-in expired. Sign in again.",
                        (AccountState::SignedOut, None) if !busy => SIGN_IN_FIRST,
                        _ if busy => "Your account is still being checked. Try again in a moment.",
                        (_, None) => SIGN_IN_FIRST,
                        _ if state.account_unconfirmed => {
                            "You're signed in, but YouTube Music didn't report a channel, handle or account id, so the account can't be confirmed."
                        }
                        (_, Some(session))
                            if state.account_context_invalid
                                || !session.account_context_valid() =>
                        {
                            "You're signed in, but we couldn't confirm your account details. Try again from the banner on Home."
                        }
                        _ => return Ok(()),
                    };
                    return Err(reason.to_owned());
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Receives a validated page account context event from the player host.
    pub fn report_page_account_context(&self, context: PageAccountContext) {
        self.inner.report_page_account_context(context);
    }

    /// User-requested "Try again" for an unconfirmed/context-invalid account.
    pub fn retry_account_verification(&self) {
        self.inner.retry_account_verification();
    }

    /// The player's current state snapshot.
    pub fn player_state(&self) -> PlayerState {
        self.inner.player_state_with_overrides()
    }

    /// A clone of the single current in-memory session, if any.
    pub fn current_session(&self) -> Option<Session> {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).session.clone()
    }

    /// Monotonic session generation; bumps on set, rotation, sign-out and expiry.
    pub fn session_generation(&self) -> u64 {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).session_generation
    }

    /// The current session generation for account-scoped background work, when a
    /// verified signed-in session is active and writes are not blocked.
    pub fn active_session_generation(&self) -> Option<u64> {
        let state = self.inner.control.lock().unwrap_or_else(PoisonError::into_inner);
        if state.sign_out_in_progress
            || state.account_checking
            || state.account_unconfirmed
            || state.account_context_invalid
            || !state.session.as_ref().is_some_and(Session::account_context_valid)
        {
            None
        } else {
            Some(state.session_generation)
        }
    }

    /// Reports one real play with the account session of `expected_generation`.
    ///
    /// Holds the session read gate for the whole call so a sign-out or account
    /// switch cannot replace the session mid-request; a changed or signed-out
    /// account returns [`PlayReport::SignedOut`] without a request. Never retries.
    pub fn report_play_for_generation(
        &self,
        video_id: &str,
        expected_generation: u64,
        cancel: &Cancellation,
    ) -> PlayReport {
        let _gate = loop {
            self.inner.wait_for_session_delivery();
            let gate = self.inner.gate_read();
            if self.inner.session_delivery_pending() {
                drop(gate);
                continue;
            }
            break gate;
        };
        {
            let state = self.inner.lock();
            if state.sign_out_in_progress
                || state.session_generation != expected_generation
                || state.account_checking
                || state.account_unconfirmed
                || state.account_context_invalid
                || !state.session.as_ref().is_some_and(Session::account_context_valid)
            {
                return PlayReport::SignedOut;
            }
        }
        let result = block_on(self.inner.api.report_play(video_id, cancel));
        if result == PlayReport::Reported {
            self.inner.lock().pages.changed(&Route::History);
        }
        result
    }

    /// Monotonic revision of the in-memory cookie header; a same-account webview
    /// refresh bumps this without changing `session_generation`.
    pub fn session_revision(&self) -> u64 {
        self.inner.control.lock().unwrap_or_else(PoisonError::into_inner).session_revision
    }

    /// Sets the minimum interval between webview session refresh attempts (the
    /// production default is two seconds). Exposed for deterministic tests.
    pub fn set_session_refresh_min_interval(&self, interval: Duration) {
        self.inner
            .refresh_min_interval_ms
            .store(interval.as_millis().min(u128::from(u64::MAX)) as u64, Ordering::Release);
    }

    /// Sets the wait before an unstated membership is asked about again.
    /// Exposed for deterministic tests.
    pub fn set_membership_recheck_delay(&self, delay: Duration) {
        self.inner
            .membership_recheck_ms
            .store(delay.as_millis().min(u128::from(u64::MAX)) as u64, Ordering::Release);
    }

    /// Sets how long one candidate-session verification (and a waiter on another
    /// worker's refresh flight) may take before it is abandoned. The production
    /// default is 90 seconds; tests shorten it.
    pub fn set_session_verification_timeout(&self, timeout: Duration) {
        self.inner
            .session_timeout_ms
            .store(timeout.as_millis().min(u128::from(u64::MAX)) as u64, Ordering::Release);
    }

    /// Playlist destinations the controller last fetched for the add-to-playlist dialog.
    pub fn playlist_choices(&self) -> Vec<PlaylistChoice> {
        self.inner.sidebar_choices()
    }

    /// Refreshes the playlist destinations from the signed-in library off the UI thread.
    pub fn refresh_playlist_choices(&self) {
        self.inner.refresh_sidebar();
    }

    /// Installs a freshly exported session and notifies the API client sink.
    pub fn set_session(&self, session: Session) -> u64 {
        self.inner.set_session(session)
    }

    /// Replaces the session with a rotated one (same account, fresh cookie header).
    pub fn rotate_session(&self, session: Session) -> u64 {
        self.inner.set_session_rotated(session)
    }

    /// Rotates only when `expected_generation` is still current; returns the new
    /// generation on success. This drops a rotation computed against an obsolete
    /// webview export.
    pub fn rotate_session_if_current(
        &self,
        session: Session,
        expected_generation: u64,
    ) -> Option<u64> {
        self.inner.rotate_if_current(session, expected_generation)
    }

    /// Gives up on a sign-in that is still being checked: it is not installed
    /// or stored. One that was already accepted stays.
    pub fn cancel_sign_in(&self) {
        self.inner.sign_in_epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Signs out: clears the session, notifies the host and sets account SignedOut.
    pub fn sign_out(&self) {
        self.inner.sign_out();
    }

    /// Imports the existing webview profile session when the controller has none yet.
    ///
    /// Called once on the deferred-startup thread so a restart stays signed in even
    /// though the native API's session is only held in memory.
    pub fn import_webview_session(&self) -> bool {
        if self.current_session().is_some() {
            return false;
        }
        match self.inner.host.export_session() {
            Ok(Some(session)) => {
                if self.current_session().is_some() {
                    return false;
                }
                let (_, installed) = self.inner.install_session_from_host(session);
                installed
            }
            Ok(None) => false,
            Err(error) => {
                ytm_log::warn!("could not import existing webview session: {error}");
                false
            }
        }
    }

    /// Applies the local view-model changes for an action and then dispatches it.
    ///
    /// The UI calls this for every action, so the view model and controller stay in
    /// lockstep without the controller owning UI state.
    pub fn perform(&self, vm: &mut ViewModel, action: UiAction) {
        let previous_like = match &action {
            UiAction::SetLike { target, .. } => previous_like_state(vm, target),
            _ => None,
        };
        match action {
            UiAction::SetLike { target, state } => {
                self.inner.set_like(target, state, previous_like);
            }
            other => self.dispatch(other),
        }
    }

    /// Handles one UI action.
    pub fn dispatch(&self, action: UiAction) {
        self.inner.dispatch(action);
    }

    /// Executes a raw player command off the UI thread (OS media controls, tray,
    /// deep links, shortcuts).
    pub fn execute_command(&self, command: Command) {
        self.inner.execute_commands(vec![command]);
    }

    /// Executes several player commands in order off the UI thread.
    pub fn execute_commands(&self, commands: Vec<Command>) {
        self.inner.execute_commands(commands);
    }

    /// Routes an account-mutating player command (`toggleLike`/`toggleDislike`)
    /// through the verified native API path instead of the player webview. Returns
    /// `false` when the command is not account-mutating and should go to the player.
    pub fn execute_account_command(&self, command: Command) -> bool {
        self.inner.handle_account_command(command)
    }

    /// Runs one read bound to the current account session snapshot (with the same
    /// one-retry refresh and stale-generation discard as controller pages). Used by
    /// the companion playlist source and lyrics binding, which do not go through the
    /// controller event loop.
    pub fn run_account_read<T, F>(&self, mut call: F) -> Result<T, ApiError>
    where
        F: FnMut() -> Result<T, ApiError>,
    {
        let snapshot = self.inner.request_session_snapshot();
        let result = self.inner.run_api_with_refresh(snapshot.clone(), false, &mut call);
        match result {
            Ok(value) if self.inner.request_session_current(&snapshot) => Ok(value),
            Ok(_) => Err(ApiError::Cancelled),
            Err(error) => Err(error),
        }
    }

    /// Refreshes the current page and account after the first frame.
    pub fn refresh_background(&self) {
        let route = self.current_route();
        {
            let mut state = self.inner.lock();
            state.auto_home = route == Route::Home;
            if route == Route::Home {
                state.home_auto_pages = 0;
            }
        }
        if !self.inner.waits_for_account() {
            self.inner.load_route(route, false);
        }
        // A stored sign-in check already running covers the account request.
        if self.inner.current_route_is_home() && !self.inner.lock().account_checking {
            self.inner.refresh_account();
        }
    }

    /// Restores the last track when `playback.continueWhereYouLeftOff` is set.
    /// See `Inner::restore_player_view`; called before the slower session checks.
    pub fn restore_player_view(&self) {
        self.inner.restore_player_view();
    }

    /// Writes the saved playback position, for shutdown.
    pub fn flush_resume(&self) {
        self.inner.resume.flush();
    }

    /// Restores the saved playback at launch, starting it unless set to pause.
    pub fn resume_playback_if_configured(&self) -> bool {
        self.inner.resume_playback()
    }

    /// Drains all pending UI events in order.
    pub fn drain_events(&self) -> Vec<UiEvent> {
        self.inner.channel.drain()
    }

    /// Applies a same-account cookie rotation reported by the real API client.
    /// In-flight requests are not invalidated by this rotation.
    pub fn apply_client_rotation(&self, session: Session) {
        let _ = self.inner.replace_same_account_session(session);
    }

    /// Applies an immediate session expiry. Kept for direct callers/tests; the
    /// live API-client callback calls [`Self::note_client_session_rejected`] instead
    /// so the controller can ask the webview for one fresh export first.
    pub fn apply_client_expiry(&self) {
        if self.current_session().is_none() {
            return;
        }
        self.inner.expire_session();
    }

    /// Hint from the real API client that it cleared its own copy after a rejected
    /// request. The request completion drives the refresh/retry decision and, if
    /// that fails, enters the clear "please sign in again" state.
    pub fn note_client_session_rejected(&self) {
        ytm_log::warn!("API client rejected the current session");
        // Play reports and the like have no retry of their own: renew here.
        if self.inner.session_sink.vault().is_none() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        self.inner.runner.spawn(
            "ytm-session-rejected",
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.renew_in_background();
                }
            }),
        );
    }

    /// Sets the UI wake callback.
    pub fn set_wake(&self, wake: Arc<dyn Fn() + Send + Sync + 'static>) {
        self.inner.channel.set_wake(wake);
    }

    /// Installs the sign-in method used by the Sign in button.
    pub fn set_sign_in(&self, sign_in: Arc<dyn SignInStarter>) {
        *self.inner.sign_in.write().unwrap_or_else(PoisonError::into_inner) = sign_in;
    }

    /// Reports player host availability changes from a real backend adapter.
    pub fn report_player_availability(&self, availability: PlayerAvailability) {
        self.inner.set_availability(availability, true);
    }

    /// Reports a typed player-host failure (crash loop / unresponsive) from the
    /// backend's supervisor and surfaces its safe reason to the UI.
    pub fn report_host_failure(&self, reason: String) {
        self.inner.player_unavailable(reason);
    }

    /// Releases the idle player host after the window is hidden to the tray.
    pub fn on_hidden_to_tray(&self) {
        self.inner.release_for_tray_hide();
    }
}

fn player_worker(weak: Weak<Inner>, rx: Receiver<PlayerJob>) {
    while let Ok(job) = rx.recv() {
        let Some(inner) = weak.upgrade() else {
            break;
        };
        match job {
            PlayerJob::Commands { mut commands, start, restore } => {
                match start {
                    PlayerStart::None => {}
                    PlayerStart::Start => {
                        if inner.backend.is_started() {
                            if inner.host.host_failed() {
                                if let Err(error) = inner.host.retry_host() {
                                    ytm_log::warn!("could not restart the player host: {error}");
                                    inner.player_unavailable(
                                        "Playback couldn't restart. Try again.".to_string(),
                                    );
                                    continue;
                                }
                                inner.lock().restart_attempts.clear();
                            } else {
                                inner.lock().restart_attempts.clear();
                                inner.set_availability(PlayerAvailability::Running, true);
                            }
                        } else if !inner.start_budget_allows() {
                            ytm_log::warn!(
                                "player host restart budget exhausted ({} attempts in {}s)",
                                inner.restart_policy.max_attempts,
                                inner.restart_policy.window.as_secs()
                            );
                            let reason = "Playback stopped unexpectedly several times. Use Try again to restart it.".to_string();
                            inner.player_unavailable(reason);
                            continue;
                        } else {
                            match block_on_core(inner.backend.start()) {
                                Ok(()) => {
                                    inner.lock().restart_attempts.clear();
                                    inner.set_availability(PlayerAvailability::Running, true);
                                }
                                Err(error) => {
                                    let reason = error.to_string();
                                    ytm_log::warn!("could not start the player: {reason}");
                                    inner.player_unavailable(
                                        if reason.contains("WebView2 Runtime is not installed") {
                                            reason
                                        } else {
                                            "Playback couldn't start. Try again.".to_string()
                                        },
                                    );
                                    continue;
                                }
                            }
                        }
                    }
                    PlayerStart::RestartHost => {
                        // Explicit user retry/next play after a host failure clears the
                        // supervisor crash window. The command queue still reaches the
                        // restarted host in order; availability only clears when the
                        // supervisor reports the new host running.
                        if let Err(error) = inner.host.retry_host() {
                            ytm_log::warn!("could not restart the player host: {error}");
                            inner.player_unavailable(
                                "Playback couldn't restart. Try again.".to_string(),
                            );
                            continue;
                        }
                        inner.lock().restart_attempts.clear();
                    }
                }
                if let Some(snapshot) = restore
                    && let Err(error) =
                        block_on_core(inner.backend.restore_playback_session(&snapshot))
                {
                    // The queue is lost, but the saved track can still be loaded.
                    ytm_log::warn!("could not restore the saved queue: {error}");
                    if let Some(track) = snapshot.track {
                        let target = NavigateTarget {
                            video_id: track.id,
                            playlist_id: snapshot.playlist_id,
                            as_video: false,
                        };
                        commands.insert(0, Command::Navigate(target));
                        if snapshot.video_progress > 0.0 {
                            commands.insert(1, Command::SeekTo(snapshot.video_progress));
                        }
                    }
                }
                for command in commands {
                    match block_on_core(inner.backend.execute(command)) {
                        Ok(()) => {}
                        Err(CoreError::Unavailable(reason)) => {
                            ytm_log::warn!("player command failed: {reason}");
                            inner.player_unavailable(
                                "Playback isn't available right now. Try again.".to_string(),
                            );
                            break;
                        }
                        Err(error) => {
                            ytm_log::warn!("player command failed: {error}");
                            inner.toast(Toast::error("Playback didn't work. Try again."));
                        }
                    }
                }
            }
            PlayerJob::Retry => {
                let unavailable =
                    matches!(inner.player_availability(), PlayerAvailability::Unavailable { .. })
                        || inner.host.host_failed();
                if unavailable {
                    inner.set_availability(PlayerAvailability::Starting, true);
                    if inner.backend.is_started() {
                        if let Err(error) = inner.host.retry_host() {
                            ytm_log::warn!("could not restart the player host: {error}");
                            inner.player_unavailable(
                                "Playback couldn't restart. Try again.".to_string(),
                            );
                        } else {
                            ytm_log::info!("retrying the player host after a failure");
                        }
                    } else if !inner.start_budget_allows() {
                        ytm_log::warn!(
                            "player host restart budget exhausted ({} attempts in {}s)",
                            inner.restart_policy.max_attempts,
                            inner.restart_policy.window.as_secs()
                        );
                        let reason = "Playback stopped unexpectedly several times. Use Try again to restart it.".to_string();
                        inner.player_unavailable(reason);
                    } else {
                        match block_on_core(inner.backend.start()) {
                            Ok(()) => {
                                inner.lock().restart_attempts.clear();
                                inner.set_availability(PlayerAvailability::Running, true);
                            }
                            Err(error) => {
                                let reason = error.to_string();
                                ytm_log::warn!("could not start the player: {reason}");
                                inner.player_unavailable(
                                    if reason.contains("WebView2 Runtime is not installed") {
                                        reason
                                    } else {
                                        "Playback couldn't start. Try again.".to_string()
                                    },
                                );
                            }
                        }
                    }
                } else if let Err(error) = inner.host.retry_stream() {
                    ytm_log::warn!("could not retry the stream: {error}");
                    inner.toast(Toast::error("Couldn't retry playback. Try again."));
                }
            }
            PlayerJob::ReleaseIdle => {
                let _ = block_on_core(inner.backend.shutdown());
                inner.lock().player_release_pending = false;
                inner.set_availability(PlayerAvailability::Idle, true);
            }
        }
    }
}

fn like_state_to_status(state: LikeState) -> LikeStatus {
    match state {
        LikeState::Unknown => LikeStatus::Unknown,
        LikeState::Liked => LikeStatus::Like,
        LikeState::Disliked => LikeStatus::Dislike,
        LikeState::Indifferent => LikeStatus::Indifferent,
    }
}

fn like_status_to_state(status: LikeStatus) -> LikeState {
    match status {
        LikeStatus::Unknown => LikeState::Unknown,
        LikeStatus::Like => LikeState::Liked,
        LikeStatus::Dislike => LikeState::Disliked,
        LikeStatus::Indifferent => LikeState::Indifferent,
    }
}

fn previous_like_state(vm: &ViewModel, target: &LikeTarget) -> Option<LikeState> {
    match target {
        LikeTarget::Track { video_id } => {
            if let Some(track) = vm.player.state.track.as_ref()
                && track.id == *video_id
                && track.like_status != LikeStatus::Unknown
            {
                return Some(like_status_to_state(track.like_status));
            }
            let from_page = match &vm.content {
                ContentState::Artist { load: LoadState::Ready(artist), .. } => artist
                    .top_tracks
                    .iter()
                    .find(|track| track.video_id == *video_id)
                    .map(|track| track.like),
                ContentState::Album { load: LoadState::Ready(album), .. } => album
                    .tracks
                    .iter()
                    .find(|track| track.video_id == *video_id)
                    .map(|track| track.like),
                ContentState::Playlist { load: LoadState::Ready(playlist), .. } => playlist
                    .tracks
                    .iter()
                    .find(|track| track.video_id == *video_id)
                    .map(|track| track.like),
                ContentState::Library { load: LoadState::Ready(library), .. } => library
                    .tracks
                    .iter()
                    .find(|track| track.video_id == *video_id)
                    .map(|track| track.like),
                ContentState::History(LoadState::Ready(history)) => history
                    .groups
                    .iter()
                    .flat_map(|group| &group.tracks)
                    .find(|track| track.video_id == *video_id)
                    .map(|track| track.like),
                ContentState::Queue(LoadState::Ready(queue)) => queue
                    .up_next
                    .iter()
                    .map(|entry| &entry.track)
                    .chain(queue.current.iter())
                    .find(|track| track.video_id == *video_id)
                    .map(|track| track.like),
                _ => None,
            };
            from_page.or_else(|| {
                vm.player
                    .state
                    .track
                    .as_ref()
                    .filter(|track| track.id == *video_id)
                    .map(|track| like_status_to_state(track.like_status))
            })
        }
        LikeTarget::Album { browse_id } => match &vm.content {
            ContentState::Album { load: LoadState::Ready(album), .. } if album.id == *browse_id => {
                Some(album.like)
            }
            _ => None,
        },
        LikeTarget::Playlist { playlist_id } => match &vm.content {
            ContentState::Playlist { load: LoadState::Ready(playlist), .. }
                if playlist.id == *playlist_id =>
            {
                Some(playlist.like)
            }
            _ => None,
        },
    }
}

fn like_target_key(target: &LikeTarget) -> String {
    match target {
        LikeTarget::Track { video_id } => format!("track:{video_id}"),
        LikeTarget::Album { browse_id } => format!("album:{browse_id}"),
        LikeTarget::Playlist { playlist_id } => format!("playlist:{playlist_id}"),
    }
}

/// Whether a profile carries something that identifies one account.
/// A logged-in answer with an unreadable menu that does not point at another
/// account than the stored one.
fn menu_unread_for(found: &AccountProfile, stored: &AccountProfile) -> bool {
    found.name == AccountProfile::MENU_UNREAD
        && match (&found.datasync_id, &stored.datasync_id) {
            (Some(found), Some(stored)) => found == stored,
            _ => true,
        }
}

pub(crate) fn is_identified(profile: &AccountProfile) -> bool {
    stable_account_id(profile).is_some()
}

/// Every id the profile carries, for [`ResumeStore::claim`]. Never logged.
fn account_ids(profile: &AccountProfile) -> Vec<String> {
    [("c", &profile.channel_id), ("h", &profile.handle), ("d", &profile.datasync_id)]
        .into_iter()
        .filter_map(|(kind, id)| {
            let id = id.as_deref()?.trim();
            (!id.is_empty()).then(|| format!("{kind}:{id}"))
        })
        .collect()
}

fn stable_account_id(profile: &AccountProfile) -> Option<StableAccountId> {
    if let Some(channel) = profile.channel_id.as_deref().map(str::trim).filter(|id| !id.is_empty())
    {
        return Some(StableAccountId::Channel(channel.to_owned()));
    }
    if let Some(handle) = profile.handle.as_deref().map(str::trim).filter(|value| !value.is_empty())
    {
        return Some(StableAccountId::Handle(handle.to_owned()));
    }
    profile
        .datasync_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| StableAccountId::DataSync(id.to_owned()))
}

fn session_account_identity(
    profile: &AccountProfile,
    session: &Session,
) -> Option<AccountIdentity> {
    Some(AccountIdentity {
        stable: stable_account_id(profile)?,
        auth_user: session.auth_user(),
        page_id: session.page_id().map(str::trim).filter(|id| !id.is_empty()).map(str::to_owned),
    })
}

fn current_account_identity(state: &ControlState) -> Option<AccountIdentity> {
    let AccountState::SignedIn(profile) = &state.account else {
        return None;
    };
    let session = state.session.as_ref()?;
    session_account_identity(profile, session)
}

fn classify_account(current: &AccountIdentity, candidate: &AccountIdentity) -> AccountMatch {
    match (&current.stable, &candidate.stable) {
        (StableAccountId::Channel(left), StableAccountId::Channel(right)) => {
            if left != right {
                return AccountMatch::Different;
            }
        }
        (StableAccountId::Handle(left), StableAccountId::Handle(right)) => {
            if left != right {
                return AccountMatch::Different;
            }
        }
        (StableAccountId::DataSync(left), StableAccountId::DataSync(right)) => {
            if left != right {
                return AccountMatch::Different;
            }
        }
        _ => return AccountMatch::Unverified("account identifier kinds differ"),
    }
    if current.auth_user != candidate.auth_user {
        return AccountMatch::Different;
    }
    match (&current.page_id, &candidate.page_id) {
        (Some(left), Some(right)) if left != right => AccountMatch::Different,
        // With a validated page context, an absent DELEGATED_SESSION_ID means the
        // personal channel, so a one-sided page id is a personal<->brand switch.
        (Some(_), None) | (None, Some(_)) => AccountMatch::Different,
        _ => AccountMatch::Same,
    }
}

/// Applies the stale-generation/sign-out guard to a refresh outcome replayed to a
/// waiting caller. A same-account refresh keeps the generation, so a waiter whose
/// session changed while it slept must never receive `Refreshed`.
fn waiter_outcome_after_wait(
    outcome: RefreshOutcome,
    expected_generation: u64,
    state_generation: u64,
    signed_in: bool,
    sign_out_in_progress: bool,
) -> RefreshOutcome {
    if matches!(outcome, RefreshOutcome::Refreshed | RefreshOutcome::AlreadyFresh) {
        if !signed_in || sign_out_in_progress {
            return RefreshOutcome::SignedOut;
        }
        if state_generation != expected_generation {
            return RefreshOutcome::AccountChanged;
        }
    }
    outcome
}

pub(crate) fn same_account_profile(a: &AccountProfile, b: &AccountProfile) -> bool {
    match (stable_account_id(a), stable_account_id(b)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn merge_session_metadata(current: &Session, mut refreshed: Session) -> Session {
    if refreshed.account().is_none()
        && let Some(account) = current.account()
    {
        refreshed = refreshed.with_account(account.clone());
    }
    if !refreshed.account_context_valid() {
        if refreshed.auth_user() == 0 && current.auth_user() != 0 {
            refreshed = refreshed.with_auth_user(current.auth_user());
        }
        if refreshed.page_id().is_none()
            && let Some(page_id) = current.page_id()
        {
            refreshed = refreshed.with_page_id(page_id);
        }
    }
    if refreshed.visitor_data().is_none()
        && let Some(visitor_data) = current.visitor_data()
    {
        refreshed = refreshed.with_visitor_data(visitor_data);
    }
    refreshed
}

fn same_session_credentials(left: &Session, right: &Session) -> bool {
    left.cookie_header() == right.cookie_header()
        && left.auth_user() == right.auth_user()
        && left.page_id() == right.page_id()
        && left.visitor_data() == right.visitor_data()
}

fn is_auth_failure(error: &ApiError) -> bool {
    match error {
        ApiError::NotSignedIn | ApiError::SessionExpired => true,
        ApiError::Server { status: 401, .. } => true,
        ApiError::Server { status: 403, message } => {
            !message.to_ascii_lowercase().contains("bot check")
        }
        _ => false,
    }
}

fn target_video_id(target: &LikeTarget) -> Option<String> {
    match target {
        LikeTarget::Track { video_id } => Some(video_id.clone()),
        _ => None,
    }
}

/// One row removed optimistically so a failed edit can put it back where it was.
struct RemovedPlaylistRow {
    route: Route,
    row: Track,
    index: usize,
}

impl Inner {
    /// Notifies the artwork prefetch hook, if one is installed.
    pub(super) fn notify_artwork_prefetch(&self, page: &UiLoadedPage) {
        let hook = self.artwork_prefetch.read().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(hook) = hook {
            hook(page);
        }
    }

    /// The state lock. Nothing outside this struct may be called while it is
    /// held: [`Inner::emit`] and [`Inner::publish_session`] only queue then, and
    /// the guard wakes the UI and updates the session sink after unlocking.
    fn lock(&self) -> StateGuard<'_> {
        // Taking it twice on one thread would hang for good: fail loudly in tests.
        debug_assert_eq!(STATE_LOCKS_HELD.get(), 0, "state lock taken twice");
        let guard = self.control.lock().unwrap_or_else(PoisonError::into_inner);
        STATE_LOCKS_HELD.set(STATE_LOCKS_HELD.get() + 1);
        StateGuard { guard: Some(guard), inner: self }
    }

    fn gate_read(&self) -> GateGuard<'_, std::sync::RwLockReadGuard<'_, ()>> {
        GateGuard::new(self.session_gate.read().unwrap_or_else(PoisonError::into_inner), self)
    }

    fn gate_write(&self) -> GateGuard<'_, std::sync::RwLockWriteGuard<'_, ()>> {
        GateGuard::new(self.session_gate.write().unwrap_or_else(PoisonError::into_inner), self)
    }

    fn deliver_pending_sessions(&self) {
        if STATE_LOCKS_HELD.get() == 0 && GATES_HELD.get() == 0 && SINK_PENDING.replace(false) {
            self.deliver_sessions();
        }
    }

    /// Queues a session change for the sink. Callers hold the state lock, so the
    /// queue has the order of the state changes: a renewal can never land behind
    /// the sign-out that followed it. Delivery waits until the state lock and the
    /// session gate are both released.
    fn publish_session(&self, op: SinkOp, session: Option<Session>, generation: u64) {
        debug_assert!(STATE_LOCKS_HELD.get() > 0, "session published outside the state lock");
        let mut queue = self.sink_queue.lock().unwrap_or_else(PoisonError::into_inner);
        let seq = self.sink_published.fetch_add(1, Ordering::AcqRel) + 1;
        queue.push_back((seq, op, session, generation));
        SINK_PENDING.set(true);
    }

    fn deliver_sessions(&self) {
        // A sink that calls back into the controller only queues; the outer
        // loop delivers it.
        if DELIVERING.replace(true) {
            return;
        }
        let delivery = self.sink_delivery.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let next = self.sink_queue.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
            match next {
                Some((seq, SinkOp::Set, session, generation)) => {
                    self.session_sink.set_session_at(session, generation);
                    self.sink_delivered.fetch_max(seq, Ordering::AcqRel);
                    self.delivery_cv.notify_all();
                }
                Some((seq, SinkOp::Rotate, Some(session), generation)) => {
                    self.session_sink.rotate_session_at(session, generation);
                    self.sink_delivered.fetch_max(seq, Ordering::AcqRel);
                    self.delivery_cv.notify_all();
                }
                Some((seq, SinkOp::Rotate, None, _)) => {
                    self.sink_delivered.fetch_max(seq, Ordering::AcqRel);
                    self.delivery_cv.notify_all();
                }
                None => break,
            }
        }
        drop(delivery);
        DELIVERING.set(false);
    }

    /// Whether a published session change has not reached the API client sink.
    fn session_delivery_pending(&self) -> bool {
        self.sink_delivered.load(Ordering::Acquire) < self.sink_published.load(Ordering::Acquire)
    }

    /// Waits (without holding the state lock or the session gate) until every
    /// session change published so far has been delivered to the sink.
    fn wait_for_session_delivery(&self) {
        loop {
            let published = self.sink_published.load(Ordering::Acquire);
            if self.sink_delivered.load(Ordering::Acquire) >= published {
                return;
            }
            let guard = self.delivery_wait.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = self
                .delivery_cv
                .wait_timeout(guard, Duration::from_millis(25))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn refresh_min_interval(&self) -> Duration {
        Duration::from_millis(self.refresh_min_interval_ms.load(Ordering::Acquire))
    }

    fn session_timeout(&self) -> Duration {
        Duration::from_millis(self.session_timeout_ms.load(Ordering::Acquire))
    }

    /// Replaces the cookie header for the same signed-in session without changing
    /// `session_generation`, so in-flight requests are not treated as stale.
    fn replace_same_account_session(&self, session: Session) -> bool {
        let mut state = self.lock();
        let Some(current) = state.session.clone() else {
            return false;
        };
        if let Some(current_profile) = current.account() {
            let Some(new_profile) = session.account() else {
                return false;
            };
            if !same_account_profile(current_profile, new_profile) {
                return false;
            }
        }
        if session.auth_user() != 0 && session.auth_user() != current.auth_user() {
            return false;
        }
        if let (Some(left), Some(right)) = (current.page_id(), session.page_id())
            && left != right
        {
            return false;
        }
        let merged = merge_session_metadata(&current, session);
        state.session = Some(merged.clone());
        state.session_revision = state.session_revision.saturating_add(1);
        let generation = state.session_generation;
        self.publish_session(SinkOp::Rotate, Some(merged), generation);
        drop(state);
        true
    }

    fn request_session_snapshot(&self) -> RequestSession {
        let state = self.lock();
        RequestSession { generation: state.session_generation, session: state.session.clone() }
    }

    fn request_session_current(&self, snapshot: &RequestSession) -> bool {
        let state = self.lock();
        state.session_generation == snapshot.generation
            && state.session.is_some() == snapshot.session.is_some()
    }

    fn complete_sign_in(self: &Arc<Self>, sign_in: SignIn, epoch: u64) -> Result<(), SignInError> {
        let generation = {
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return Err(SignInError::Superseded);
            }
            let (unconfirmed, invalid) = (state.account_unconfirmed, state.account_context_invalid);
            self.update_account_flags_locked(&mut state, true, unconfirmed, invalid);
            for job in state.prefetching.values() {
                job.cancel.cancel();
            }
            state.session_generation
        };
        let session = sign_in.session();
        let limit = self.session_timeout().min(SIGN_IN_TIMEOUT);
        let deadline = Instant::now() + limit;
        let verified = self.verify_candidate_session_within(&session, generation, limit);
        let outcome = match verified {
            _ if self.sign_in_epoch.load(Ordering::Acquire) != epoch => {
                Err(SignInError::Superseded)
            }
            _ if Instant::now() >= deadline => Err(SignInError::TimedOut),
            VerifiedCandidate::SignedIn(profile) if stable_account_id(&profile).is_none() => {
                Err(SignInError::NoAccountIdentity)
            }
            VerifiedCandidate::SignedIn(profile) => {
                let session = self.with_checked_cookies(session);
                match self.apply_verified_candidate(generation, session, profile, true) {
                    ApplyOutcome::SameAccount(_) | ApplyOutcome::NewAccount(_) => Ok(()),
                    _ => Err(SignInError::Superseded),
                }
            }
            VerifiedCandidate::Rejected => Err(SignInError::Rejected),
            VerifiedCandidate::Unverified(_) if self.session_generation() != generation => {
                Err(SignInError::Superseded)
            }
            VerifiedCandidate::Unverified(reason) => {
                ytm_log::warn!("account confirmation failed: {reason}");
                Err(SignInError::Unreachable)
            }
        };
        let outcome = outcome.and_then(|()| {
            if self.session_sink.vault().is_none() {
                return Ok(());
            }
            let current = self.lock().session.clone();
            match current {
                Some(session)
                    if {
                        self.signed_in_by_browser();
                        self.session_sink.save_now(session.clone())
                    } =>
                {
                    Ok(())
                }
                Some(session) => {
                    if let Some(account) = session.account() {
                        self.session_sink.forget_others(account.clone());
                    }
                    Err(SignInError::NotStored)
                }
                None => Err(SignInError::NotStored),
            }
        });
        if let Err(error) = outcome {
            ytm_log::warn!("sign-in not accepted: {error:?}");
            // Whatever was there before stays as it was.
            let mut state = self.lock();
            if state.session_generation == generation {
                let (unconfirmed, invalid) =
                    (state.account_unconfirmed, state.account_context_invalid);
                self.update_account_flags_locked(&mut state, false, unconfirmed, invalid);
            }
        }
        if outcome.is_ok() {
            self.recheck_membership_later();
        }
        outcome
    }

    /// Once per run: a membership that no answer stated is asked about again,
    /// in the background.
    fn recheck_membership_later(self: &Arc<Self>) {
        let unknown =
            |session: &Session| session.account().is_some_and(|profile| profile.membership_unknown);
        if !self.lock().session.as_ref().is_some_and(unknown)
            || self.membership_rechecked.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let delay = Duration::from_millis(self.membership_recheck_ms.load(Ordering::Acquire));
        let weak = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("ytm-membership".to_owned()).spawn(move || {
            std::thread::sleep(delay);
            let Some(inner) = weak.upgrade() else { return };
            inner.recheck_membership();
        });
    }

    fn recheck_membership(&self) {
        let (session, generation) = {
            let state = self.lock();
            (state.session.clone(), state.session_generation)
        };
        let Some(session) = session.filter(Session::account_context_valid) else { return };
        let VerifiedCandidate::SignedIn(found) =
            self.verify_candidate_session(&session, generation)
        else {
            return;
        };
        if found.membership_unknown {
            return;
        }
        let mut state = self.lock();
        if state.session_generation != generation || state.sign_out_in_progress {
            return;
        }
        let Some(current) = state.session.clone() else { return };
        let Some(mut profile) = current.account().cloned() else { return };
        let same = match (&found.datasync_id, &profile.datasync_id) {
            (Some(found), Some(known)) => found == known,
            _ => same_account_profile(&found, &profile),
        };
        if !same {
            return;
        }
        // The ids stay as they are: the engine knows the account by them.
        profile.is_premium = found.is_premium;
        profile.membership_unknown = false;
        if profile.name == AccountProfile::MENU_UNREAD {
            profile.name = found.name;
            profile.avatar = found.avatar;
        }
        let updated = current.with_account(profile.clone());
        state.session = Some(updated.clone());
        state.session_revision = state.session_revision.saturating_add(1);
        state.account = AccountState::SignedIn(profile);
        self.emit(UiEvent::Account(state.account.clone()));
        self.publish_session(SinkOp::Rotate, Some(updated), generation);
    }

    fn verify_candidate_session(
        &self,
        candidate: &Session,
        expected_generation: u64,
    ) -> VerifiedCandidate {
        self.verify_candidate_session_within(candidate, expected_generation, self.session_timeout())
    }

    fn verify_candidate_session_within(
        &self,
        candidate: &Session,
        expected_generation: u64,
        limit: Duration,
    ) -> VerifiedCandidate {
        let cancel = Cancellation::new();
        let deadline = Instant::now() + limit;
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = pin!(self.api.verify_session(candidate, &cancel));
        let mut timed_out = false;
        let outcome = loop {
            if cancel.is_cancelled() {
                break None;
            }
            if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
                break Some(result);
            }
            let superseded = {
                let state = self.lock();
                state.sign_out_in_progress || state.session_generation != expected_generation
            };
            if superseded {
                cancel.cancel();
                break None;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                cancel.cancel();
                break None;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let Some(result) = outcome else {
            return VerifiedCandidate::Unverified(if timed_out {
                "session verification timed out".to_owned()
            } else {
                "session verification was cancelled".to_owned()
            });
        };
        match result {
            Ok(AccountState::SignedIn(profile)) => VerifiedCandidate::SignedIn(profile),
            Ok(AccountState::Expired | AccountState::SignedOut) => VerifiedCandidate::Rejected,
            Err(error) if error.requires_sign_in() => VerifiedCandidate::Rejected,
            Err(ApiError::Server { status, .. }) => {
                VerifiedCandidate::Unverified(format!("account request returned HTTP {status}"))
            }
            Err(error) if error.is_cancelled() => {
                VerifiedCandidate::Unverified("session verification was cancelled".to_owned())
            }
            Err(error) => {
                VerifiedCandidate::Unverified(format!("session verification failed: {error}"))
            }
        }
    }

    fn update_account_flags_locked(
        &self,
        state: &mut ControlState,
        checking: bool,
        unconfirmed: bool,
        context_invalid: bool,
    ) {
        if state.account_checking == checking
            && state.account_unconfirmed == unconfirmed
            && state.account_context_invalid == context_invalid
        {
            return;
        }
        state.account_checking = checking;
        state.account_unconfirmed = unconfirmed;
        state.account_context_invalid = context_invalid;
        self.emit(UiEvent::AccountStatus { checking, unconfirmed, context_invalid });
    }

    /// Applies a same-account refresh under the control lock (no write gate):
    /// in-flight requests of the same account may finish with the old cookie and
    /// are not invalidated by this rotation.
    fn apply_same_account_locked(
        &self,
        state: &mut ControlState,
        current: Session,
        candidate: Session,
        profile: AccountProfile,
        clear_checking: bool,
    ) -> ApplyOutcome {
        let merged =
            merge_session_metadata(&current, candidate.clone()).with_account(profile.clone());
        let changed = merged.cookie_header() != current.cookie_header()
            || merged.auth_user() != current.auth_user()
            || merged.page_id() != current.page_id()
            || merged.visitor_data() != current.visitor_data()
            || merged.account() != current.account()
            || merged.account_context_valid() != current.account_context_valid();
        let target_account = AccountState::SignedIn(profile);
        let profile_changed = state.account != target_account;
        let generation = state.session_generation;
        if changed || profile_changed {
            state.session = Some(merged.clone());
            state.account = target_account.clone();
            state.session_revision = state.session_revision.saturating_add(1);
            self.publish_session(SinkOp::Rotate, Some(merged), generation);
        }
        if profile_changed {
            self.emit(UiEvent::Account(target_account));
        }
        let checking = if clear_checking { false } else { state.account_checking };
        self.update_account_flags_locked(state, checking, false, false);
        ApplyOutcome::SameAccount(generation)
    }

    /// Same credentials (cookie header and request context) with either a
    /// confirmed or unconfirmed profile. Preserves a previously confirmed
    /// profile when a later response lacks the stable id, and upgrades an
    /// unconfirmed session once the id appears.
    fn apply_same_credentials_locked(
        &self,
        state: &mut ControlState,
        current: Session,
        candidate: Session,
        profile: AccountProfile,
        candidate_confirmed: bool,
        clear_checking: bool,
    ) -> ApplyOutcome {
        let current_confirmed = current_account_identity(state).is_some();
        let chosen_profile =
            if current_confirmed { current.account().cloned().unwrap_or(profile) } else { profile };
        let confirmed = current_confirmed || candidate_confirmed;
        let merged =
            merge_session_metadata(&current, candidate).with_account(chosen_profile.clone());
        let changed = merged.cookie_header() != current.cookie_header()
            || merged.auth_user() != current.auth_user()
            || merged.page_id() != current.page_id()
            || merged.visitor_data() != current.visitor_data()
            || merged.account() != current.account()
            || merged.account_context_valid() != current.account_context_valid();
        let target_account = AccountState::SignedIn(chosen_profile);
        let profile_changed = state.account != target_account;
        let generation = state.session_generation;
        if changed || profile_changed {
            state.session = Some(merged.clone());
            state.account = target_account.clone();
            state.session_revision = state.session_revision.saturating_add(1);
            self.publish_session(SinkOp::Rotate, Some(merged), generation);
        }
        if profile_changed {
            self.emit(UiEvent::Account(target_account));
        }
        let checking = if clear_checking { false } else { state.account_checking };
        self.update_account_flags_locked(state, checking, !confirmed, false);
        ApplyOutcome::SameAccount(generation)
    }

    fn commit_new_account_locked(
        &self,
        state: &mut ControlState,
        candidate: Session,
        profile: AccountProfile,
        checking: bool,
        unconfirmed: bool,
        context_invalid: bool,
    ) -> (u64, Option<Pending>, [Option<Pending>; 2], Route, Session) {
        // Signing in at launch is not an account change; replacing an account is.
        let replaced =
            state.session.is_some() || matches!(state.account, AccountState::SignedIn(_));
        // Saved by another account in an earlier run counts as replaced too.
        if replaced {
            self.forget_saved_playback();
        }
        if !self.resume.claim(&account_ids(&profile)) || replaced {
            if !replaced {
                self.forget_saved_playback();
            }
            state.tray_released = None;
            if let Some(restored) = state.restored.take() {
                self.emit(UiEvent::PlayerState(Box::new(PlayerState {
                    volume: restored.volume,
                    muted: restored.muted,
                    ..PlayerState::default()
                })));
                self.emit(UiEvent::PlayerAvailability(state.availability.clone()));
            }
        }
        let session = candidate.with_account(profile.clone());
        state.session = Some(session.clone());
        state.session_generation = state.session_generation.saturating_add(1);
        state.session_revision = state.session_revision.saturating_add(1);
        let generation = state.session_generation;
        state.account = AccountState::SignedIn(profile.clone());
        let pending_account = state.pending_account.take();
        // The pages read from disk for this account at launch stay.
        let kept = (!replaced).then(|| std::mem::take(&mut state.pages));
        let cancelled_pages = self.clear_session_scoped_state(state);
        if let Some(kept) = kept {
            state.pages = kept;
        }
        state.pages.set_owner(&HomeCache::account_key(&session));
        let route = state.current_route.clone();
        state.account_checking = checking;
        state.account_unconfirmed = unconfirmed;
        state.account_context_invalid = context_invalid;
        if !state.pages.contains_key(&route) {
            self.emit(UiEvent::PageLoading { route: route.clone() });
        }
        self.emit(UiEvent::Account(AccountState::SignedIn(profile)));
        self.emit(UiEvent::AccountStatus { checking, unconfirmed, context_invalid });
        (generation, pending_account, cancelled_pages, route, session)
    }

    fn finish_new_account(
        self: &Arc<Self>,
        pending_account: Option<Pending>,
        cancelled_pages: [Option<Pending>; 2],
        route: Route,
    ) {
        if let Some(pending) = pending_account {
            pending.cancel.cancel();
        }
        for pending in cancelled_pages.into_iter().flatten() {
            pending.cancel.cancel();
        }
        self.forget_sidebar();
        let session = self.lock().session.clone();
        self.clear_page_copies_async(session);
        // A page visit reads the list once it is up; show the saved one now.
        if route.is_window() {
            self.refresh_sidebar();
        } else {
            self.show_cached_sidebar();
            self.load_route(route, false);
        }
    }

    /// Applies a candidate whose account profile came from an independent
    /// `account()` verification. State is re-checked under the control lock so
    /// a sign-out or account switch during verification wins over this result.
    fn apply_verified_candidate(
        self: &Arc<Self>,
        expected_generation: u64,
        candidate: Session,
        profile: AccountProfile,
        clear_checking: bool,
    ) -> ApplyOutcome {
        let candidate_identity = session_account_identity(&profile, &candidate);
        let candidate_confirmed = candidate_identity.is_some();
        let context_valid = candidate.account_context_valid();
        if !context_valid {
            ytm_log::info!("account confirmation: page account context missing or contradictory");
        }
        if !candidate_confirmed {
            ytm_log::warn!(
                "account confirmation: response fields missing: channel id, handle and datasyncId"
            );
        }

        if !context_valid {
            // Missing/contradictory context: keep an existing session for reads and
            // block writes; if there was no session, install the candidate for reads.
            {
                let mut state = self.lock();
                if state.sign_out_in_progress {
                    return ApplyOutcome::SignedOut;
                }
                if state.session_generation != expected_generation {
                    return if state.session.is_some() {
                        ApplyOutcome::AccountChanged
                    } else {
                        ApplyOutcome::SignedOut
                    };
                }
                if let Some(current) = state.session.clone() {
                    let generation = state.session_generation;
                    let checking = if clear_checking { false } else { state.account_checking };
                    let invalid = current.with_account_context_valid(false);
                    state.session = Some(invalid.clone());
                    state.session_revision = state.session_revision.saturating_add(1);
                    self.update_account_flags_locked(&mut state, checking, false, true);
                    self.publish_session(SinkOp::Set, Some(invalid), generation);
                    drop(state);
                    return ApplyOutcome::ContextInvalid(generation);
                }
            }
            let _session_gate = self.gate_write();
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return ApplyOutcome::SignedOut;
            }
            if state.session_generation != expected_generation {
                return if state.session.is_some() {
                    ApplyOutcome::AccountChanged
                } else {
                    ApplyOutcome::SignedOut
                };
            }
            if let Some(current) = state.session.clone() {
                let generation = state.session_generation;
                let checking = if clear_checking { false } else { state.account_checking };
                let invalid = current.with_account_context_valid(false);
                state.session = Some(invalid.clone());
                state.session_revision = state.session_revision.saturating_add(1);
                self.update_account_flags_locked(&mut state, checking, false, true);
                self.publish_session(SinkOp::Set, Some(invalid), generation);
                drop(_session_gate);
                drop(state);
                return ApplyOutcome::ContextInvalid(generation);
            }
            let (generation, pending_account, cancelled_pages, route, session) = self
                .commit_new_account_locked(
                    &mut state,
                    candidate,
                    profile,
                    false,
                    !candidate_confirmed,
                    true,
                );
            self.publish_session(SinkOp::Set, Some(session), generation);
            drop(_session_gate);
            drop(state);
            self.finish_new_account(pending_account, cancelled_pages, route);
            return ApplyOutcome::NewAccount(generation);
        }

        if !candidate_confirmed {
            // Missing stable identifier: keep the working session for reads/playback,
            // refuse writes and offer "Try again". Same credentials preserve/refresh the
            // unconfirmed session; different credentials start a new unconfirmed account.
            let _session_gate = self.gate_write();
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return ApplyOutcome::SignedOut;
            }
            if state.session_generation != expected_generation {
                return if state.session.is_some() {
                    ApplyOutcome::AccountChanged
                } else {
                    ApplyOutcome::SignedOut
                };
            }
            if let Some(current) = state.session.clone()
                && same_session_credentials(&current, &candidate)
            {
                let outcome = self.apply_same_credentials_locked(
                    &mut state,
                    current,
                    candidate,
                    profile,
                    false,
                    clear_checking,
                );
                drop(_session_gate);
                return outcome;
            }
            let (generation, pending_account, cancelled_pages, route, session) =
                self.commit_new_account_locked(&mut state, candidate, profile, false, true, false);
            self.publish_session(SinkOp::Set, Some(session), generation);
            drop(_session_gate);
            drop(state);
            self.finish_new_account(pending_account, cancelled_pages, route);
            return ApplyOutcome::NewAccount(generation);
        }

        let candidate_identity = candidate_identity.expect("confirmed candidate has identity");
        // Same-account refresh/reinstall: done atomically under the control lock
        // without waiting for in-flight same-account requests (which may legitimately
        // hold the session read side while loading a page).
        {
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return ApplyOutcome::SignedOut;
            }
            if state.session_generation != expected_generation {
                return if state.session.is_some() {
                    ApplyOutcome::AccountChanged
                } else {
                    ApplyOutcome::SignedOut
                };
            }
            if let Some(current) = state.session.clone() {
                if let Some(current_identity) = current_account_identity(&state) {
                    match classify_account(&current_identity, &candidate_identity) {
                        AccountMatch::Same => {
                            return self.apply_same_account_locked(
                                &mut state,
                                current,
                                candidate,
                                profile,
                                clear_checking,
                            );
                        }
                        AccountMatch::Unverified(reason) => {
                            return ApplyOutcome::Unverified(reason.to_owned());
                        }
                        AccountMatch::Different => {}
                    }
                } else if same_session_credentials(&current, &candidate) {
                    return self.apply_same_credentials_locked(
                        &mut state,
                        current,
                        candidate,
                        profile,
                        true,
                        clear_checking,
                    );
                }
            }
        }
        // Different account, or a verified new login when there was no current
        // session: wait for in-flight requests bound to the old/absent session, then
        // start a new generation and clear every account-scoped cache before exposing
        // the new account.
        let _session_gate = self.gate_write();
        let mut state = self.lock();
        if state.sign_out_in_progress {
            return ApplyOutcome::SignedOut;
        }
        if state.session_generation != expected_generation {
            return if state.session.is_some() {
                ApplyOutcome::AccountChanged
            } else {
                ApplyOutcome::SignedOut
            };
        }
        if let Some(current) = state.session.clone() {
            if let Some(current_identity) = current_account_identity(&state) {
                match classify_account(&current_identity, &candidate_identity) {
                    AccountMatch::Same => {
                        return self.apply_same_account_locked(
                            &mut state,
                            current,
                            candidate,
                            profile,
                            clear_checking,
                        );
                    }
                    AccountMatch::Unverified(reason) => {
                        return ApplyOutcome::Unverified(reason.to_owned());
                    }
                    AccountMatch::Different => {}
                }
            } else if same_session_credentials(&current, &candidate) {
                return self.apply_same_credentials_locked(
                    &mut state,
                    current,
                    candidate,
                    profile,
                    true,
                    clear_checking,
                );
            }
        }
        let (generation, pending_account, cancelled_pages, route, session) =
            self.commit_new_account_locked(&mut state, candidate, profile, false, false, false);
        self.publish_session(SinkOp::Set, Some(session), generation);
        drop(_session_gate);
        drop(state);
        self.finish_new_account(pending_account, cancelled_pages, route);
        ApplyOutcome::NewAccount(generation)
    }

    fn context_seq_current(&self, seq: u64) -> bool {
        self.lock().context_check_seq == seq
    }

    fn context_check_failed(self: &Arc<Self>, seq: u64, reason: &str) {
        let signed_in = {
            let mut state = self.lock();
            if state.context_check_seq != seq {
                return;
            }
            let signed_in =
                state.session.is_some() || matches!(state.account, AccountState::SignedIn(_));
            if signed_in {
                let unconfirmed =
                    state.account_unconfirmed || current_account_identity(&state).is_none();
                if let Some(current) = state.session.clone() {
                    let generation = state.session_generation;
                    let invalid = current.with_account_context_valid(false);
                    state.session = Some(invalid.clone());
                    state.session_revision = state.session_revision.saturating_add(1);
                    self.publish_session(SinkOp::Set, Some(invalid), generation);
                }
                self.update_account_flags_locked(&mut state, false, unconfirmed, true);
            } else {
                self.update_account_flags_locked(&mut state, false, false, false);
            }
            signed_in
        };
        if signed_in {
            ytm_log::warn!("account confirmation failed: {reason}");
            self.toast(Toast::error(
                "We couldn't confirm your account. Likes and playlist changes are off until you try again.",
            ));
        }
    }

    fn finish_context_no_session(self: &Arc<Self>, seq: u64) {
        let _session_gate = self.gate_write();
        let (changed, cancel_account, cancelled_pages, had_session) = {
            let mut state = self.lock();
            if state.context_check_seq != seq {
                return;
            }
            let had_session = state.session.is_some();
            if !had_session && matches!(state.account, AccountState::SignedOut) {
                self.update_account_flags_locked(&mut state, false, false, false);
                return;
            }
            let session = state.session.take();
            state.session_generation = state.session_generation.saturating_add(1);
            state.session_revision = state.session_revision.saturating_add(1);
            let generation = state.session_generation;
            let cancel_account = state.pending_account.take();
            let changed = !matches!(state.account, AccountState::SignedOut);
            state.account = AccountState::SignedOut;
            let cancelled_pages = self.clear_session_scoped_state(&mut state);
            let route = state.current_route.clone();
            let old_flags =
                (state.account_checking, state.account_unconfirmed, state.account_context_invalid);
            state.account_checking = false;
            state.account_unconfirmed = false;
            state.account_context_invalid = false;
            state.pending_context = None;
            self.emit(UiEvent::PageLoading { route });
            self.emit(UiEvent::Account(AccountState::SignedOut));
            if old_flags != (false, false, false) {
                self.emit(UiEvent::AccountStatus {
                    checking: false,
                    unconfirmed: false,
                    context_invalid: false,
                });
            }
            if session.is_some() {
                self.publish_session(SinkOp::Set, None, generation);
            }
            (changed, cancel_account, cancelled_pages, had_session)
        };
        let _ = changed;
        if let Some(pending) = cancel_account {
            pending.cancel.cancel();
        }
        for pending in cancelled_pages.into_iter().flatten() {
            pending.cancel.cancel();
        }
        drop(_session_gate);
        if had_session {
            self.clear_account_scoped_persisted_state();
            self.clear_home_cache_async();
        }
    }

    fn verify_from_host_context(self: &Arc<Self>, seq: u64, context: Option<PageAccountContext>) {
        for attempt in 0..2 {
            if !self.context_seq_current(seq) {
                return;
            }
            if let Some(context) = &context
                && context.logged_in == Some(false)
                && context.session_index.is_none()
                && context.delegated_session_id.is_none()
            {
                self.finish_context_no_session(seq);
                return;
            }
            let expected_generation = self.session_generation();
            let export = self.host.refresh_session();
            if !self.context_seq_current(seq) {
                return;
            }
            match export {
                Ok(Some(candidate)) => {
                    let verified = self.verify_candidate_session(&candidate, expected_generation);
                    if !self.context_seq_current(seq) {
                        return;
                    }
                    match verified {
                        VerifiedCandidate::SignedIn(profile) => {
                            match self.apply_verified_candidate(
                                expected_generation,
                                candidate,
                                profile,
                                true,
                            ) {
                                ApplyOutcome::Unverified(reason) => {
                                    self.context_check_failed(seq, &reason)
                                }
                                ApplyOutcome::SignedOut | ApplyOutcome::AccountChanged => {
                                    let mut state = self.lock();
                                    if state.context_check_seq == seq && state.account_checking {
                                        let unconfirmed = state.account_unconfirmed;
                                        let context_invalid = if state.session.is_some() {
                                            !context.as_ref().is_some_and(|context| context.valid)
                                        } else {
                                            false
                                        };
                                        self.update_account_flags_locked(
                                            &mut state,
                                            false,
                                            unconfirmed,
                                            context_invalid,
                                        );
                                    }
                                }
                                ApplyOutcome::ContextInvalid(_) => ytm_log::warn!(
                                    "account confirmation failed: the page gave no usable account context"
                                ),
                                ApplyOutcome::SameAccount(_) | ApplyOutcome::NewAccount(_) => {}
                            }
                            return;
                        }
                        VerifiedCandidate::Rejected => {
                            self.context_check_failed(seq, "the session was rejected");
                            return;
                        }
                        VerifiedCandidate::Unverified(reason) => {
                            // Another path (startup import or a concurrent refresh)
                            // installed a newer session while this check verified an
                            // older generation. Re-check the current session instead of
                            // invalidating the one that just became valid.
                            if attempt == 0 && self.session_generation() != expected_generation {
                                continue;
                            }
                            self.context_check_failed(seq, &reason);
                            return;
                        }
                    }
                }
                Ok(None) => {
                    self.finish_context_no_session(seq);
                    return;
                }
                Err(error) => {
                    self.context_check_failed(seq, &error.to_string());
                    return;
                }
            }
        }
    }

    fn report_page_account_context(self: &Arc<Self>, context: PageAccountContext) {
        let (seq, spawn) = {
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return;
            }
            let signed_out =
                state.session.is_none() && matches!(state.account, AccountState::SignedOut);
            if signed_out && !context.valid && context.logged_in != Some(true) {
                self.update_account_flags_locked(&mut state, false, false, false);
                return;
            }
            state.context_check_seq = state.context_check_seq.saturating_add(1);
            let seq = state.context_check_seq;
            let unconfirmed = state.account_unconfirmed;
            if let Some(current) = state.session.clone()
                && current.account_context_valid()
            {
                // While the page context is being checked the account is not
                // verified: drop the engine's signed-in session until the check
                // succeeds, regardless of whether the reported values match.
                let generation = state.session_generation;
                let invalid = current.with_account_context_valid(false);
                state.session = Some(invalid.clone());
                state.session_revision = state.session_revision.saturating_add(1);
                self.publish_session(SinkOp::Set, Some(invalid), generation);
            }
            self.update_account_flags_locked(&mut state, true, unconfirmed, !context.valid);
            if state.context_verify_running {
                state.pending_context =
                    Some(PendingContextCheck { seq, context: Some(context.clone()) });
                (seq, false)
            } else {
                state.context_verify_running = true;
                (seq, true)
            }
        };
        if !spawn {
            return;
        }
        let weak = Arc::downgrade(self);
        let runner = Arc::clone(&self.runner);
        runner.spawn(
            "ytm-account-context",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.run_context_worker(seq, Some(context));
            }),
        );
    }

    fn retry_account_verification(self: &Arc<Self>) {
        if let Some(vault) = self.session_sink.vault().cloned() {
            let weak = Arc::downgrade(self);
            let runner = Arc::clone(&self.runner);
            let current = self.lock().session.clone();
            runner.spawn(
                "ytm-account-restore",
                Box::new(move || {
                    let Some(inner) = weak.upgrade() else { return };
                    match vault.load() {
                        // Only the stored copy of the session in use: a newer
                        // sign-in must not be replaced by the older one.
                        Stored::Session(stored)
                            if current.as_ref().is_none_or(|session| {
                                session.cookie_header() == stored.0.cookie_header()
                            }) =>
                        {
                            let (session, profile) = *stored;
                            inner.revalidate_stored(session, profile, &[]);
                        }
                        _ => {}
                    }
                }),
            );
            return;
        }
        self.retry_with_host();
    }

    /// Play while the account could not be checked: ask again now, at most
    /// once in [`PLAY_RECHECK_SPACING`].
    fn recheck_account_on_play(self: &Arc<Self>) {
        {
            let mut state = self.lock();
            if !state.account_context_invalid
                || state.account_checking
                || state.play_recheck.is_some_and(|at| at.elapsed() < PLAY_RECHECK_SPACING)
            {
                return;
            }
            state.play_recheck = Some(Instant::now());
        }
        self.retry_account_verification();
    }

    fn ask_to_sign_in_again(self: &Arc<Self>, message: &str) {
        let mut state = self.lock();
        if state.session.is_some() {
            return;
        }
        state.account = AccountState::Expired;
        self.emit(UiEvent::Account(AccountState::Expired));
        self.update_account_flags_locked(&mut state, false, false, false);
        let route = state.current_route.clone();
        let owed = std::mem::take(&mut state.page_owed) && !state.pages.contains_key(&route);
        drop(state);
        // Nothing was asked for during the check; ask now, signed out.
        if owed {
            self.load_route(route, false);
        }
        self.toast(Toast::error(message));
    }

    /// Installs a revalidated stored account. It is the account of the previous
    /// run, so its resume position and cached pages stay.
    fn install_restored(
        self: &Arc<Self>,
        expected_generation: u64,
        session: Session,
        profile: AccountProfile,
    ) {
        let session = session.with_account(profile.clone());
        let existing = {
            let state = self.lock();
            state.session.is_some()
        };
        if existing {
            self.apply_verified_candidate(expected_generation, session, profile, true);
            return;
        }
        self.install_first(expected_generation, session, profile, false);
    }

    fn install_unconfirmed(
        self: &Arc<Self>,
        expected_generation: u64,
        session: Session,
        profile: AccountProfile,
    ) -> Option<u64> {
        {
            let mut state = self.lock();
            if state.session_generation != expected_generation || state.sign_out_in_progress {
                return None;
            }
            if state.session.is_some() {
                self.update_account_flags_locked(&mut state, false, false, true);
                return Some(expected_generation);
            }
        }
        let session = session.with_account(profile.clone()).with_account_context_valid(false);
        self.install_first(expected_generation, session, profile, true)
    }

    fn install_first(
        self: &Arc<Self>,
        expected_generation: u64,
        session: Session,
        profile: AccountProfile,
        context_invalid: bool,
    ) -> Option<u64> {
        // There is no previous session for in-flight requests to belong to;
        // generation checks drop any signed-out answer, and a request that
        // starts using the new session waits for its delivery in
        // `run_api_refreshing`. Taking the write gate here would make start-up
        // wait for an unrelated held Home refresh.
        let mut state = self.lock();
        if state.session_generation != expected_generation
            || state.session.is_some()
            || state.sign_out_in_progress
        {
            return None;
        }
        let (generation, pending_account, cancelled_pages, route, session) = self
            .commit_new_account_locked(&mut state, session, profile, false, false, context_invalid);
        self.publish_session(SinkOp::Set, Some(session), generation);
        drop(state);
        if let Some(pending) = pending_account {
            pending.cancel.cancel();
        }
        for pending in cancelled_pages.into_iter().flatten() {
            pending.cancel.cancel();
        }
        // A page visit reads the list once it is up; show the saved one now.
        if route.is_window() {
            self.refresh_sidebar();
        } else {
            self.show_cached_sidebar();
            self.load_route(route, false);
        }
        Some(generation)
    }

    fn retry_with_host(self: &Arc<Self>) {
        let (seq, spawn) = {
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return;
            }
            state.context_check_seq = state.context_check_seq.saturating_add(1);
            let seq = state.context_check_seq;
            let unconfirmed = state.account_unconfirmed;
            let context_invalid = state.account_context_invalid;
            if let Some(current) = state.session.clone()
                && current.account_context_valid()
            {
                let generation = state.session_generation;
                let invalid = current.with_account_context_valid(false);
                state.session = Some(invalid.clone());
                state.session_revision = state.session_revision.saturating_add(1);
                self.publish_session(SinkOp::Set, Some(invalid), generation);
            }
            self.update_account_flags_locked(&mut state, true, unconfirmed, context_invalid);
            if state.context_verify_running {
                state.pending_context = Some(PendingContextCheck { seq, context: None });
                (seq, false)
            } else {
                state.context_verify_running = true;
                (seq, true)
            }
        };
        if !spawn {
            return;
        }
        let weak = Arc::downgrade(self);
        let runner = Arc::clone(&self.runner);
        runner.spawn(
            "ytm-account-context-retry",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.run_context_worker(seq, None);
            }),
        );
    }

    fn run_context_worker(self: &Arc<Self>, mut seq: u64, mut context: Option<PageAccountContext>) {
        loop {
            if context.is_none()
                && let Err(error) = self.host.prepare_context_probe()
            {
                ytm_log::warn!("could not prepare the account check: {error}");
            }
            self.verify_from_host_context(seq, context);
            let next = {
                let mut state = self.lock();
                match state.pending_context.take() {
                    Some(next) => Some(next),
                    None => {
                        state.context_verify_running = false;
                        None
                    }
                }
            };
            match next {
                Some(pending) => {
                    seq = pending.seq;
                    context = pending.context;
                }
                None => break,
            }
        }
    }

    fn install_session_from_host(self: &Arc<Self>, session: Session) -> (u64, bool) {
        let expected_generation = {
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return (state.session_generation, false);
            }
            let generation = state.session_generation;
            if !state.account_checking {
                let unconfirmed = state.account_unconfirmed;
                let context_invalid = state.account_context_invalid;
                self.update_account_flags_locked(&mut state, true, unconfirmed, context_invalid);
            }
            if let Some(current) = state.session.clone()
                && current.account_context_valid()
            {
                // Verification is in flight: refuse signed-in playback meanwhile.
                let invalid = current.with_account_context_valid(false);
                state.session = Some(invalid.clone());
                state.session_revision = state.session_revision.saturating_add(1);
                self.publish_session(SinkOp::Set, Some(invalid), generation);
            }
            generation
        };
        let verified = self.verify_candidate_session(&session, expected_generation);
        let profile = match verified {
            VerifiedCandidate::SignedIn(profile) => profile,
            VerifiedCandidate::Rejected => {
                ytm_log::warn!("account confirmation failed: the new sign-in was rejected");
                self.expire_session_at_generation(Some(expected_generation));
                return (self.session_generation(), false);
            }
            VerifiedCandidate::Unverified(reason) => {
                ytm_log::warn!("could not verify webview session: {reason}");
                self.expire_session_at_generation(Some(expected_generation));
                return (self.session_generation(), false);
            }
        };
        match self.apply_verified_candidate(expected_generation, session, profile, true) {
            ApplyOutcome::SameAccount(generation) => (generation, true),
            ApplyOutcome::NewAccount(generation) => (generation, true),
            ApplyOutcome::ContextInvalid(generation) => (generation, false),
            ApplyOutcome::Unverified(reason) => {
                ytm_log::warn!("webview session was not matched to an account: {reason}");
                self.expire_session_at_generation(Some(expected_generation));
                (self.session_generation(), false)
            }
            ApplyOutcome::SignedOut | ApplyOutcome::AccountChanged => {
                let mut state = self.lock();
                if state.session_generation == expected_generation && state.account_checking {
                    let unconfirmed = state.account_unconfirmed;
                    let context_invalid = state.account_context_invalid;
                    self.update_account_flags_locked(
                        &mut state,
                        false,
                        unconfirmed,
                        context_invalid,
                    );
                }
                (state.session_generation, false)
            }
        }
    }

    fn verify_and_install_refresh(
        self: &Arc<Self>,
        expected_generation: u64,
        candidate: Session,
    ) -> RefreshOutcome {
        {
            let state = self.lock();
            if state.session.is_none() || state.sign_out_in_progress {
                return RefreshOutcome::SignedOut;
            }
            if state.session_generation != expected_generation {
                return RefreshOutcome::AccountChanged;
            }
        }
        let verified = self.verify_candidate_session(&candidate, expected_generation);
        match verified {
            VerifiedCandidate::SignedIn(profile) => {
                let candidate = self.with_checked_cookies(candidate);
                match self.apply_verified_candidate(expected_generation, candidate, profile, false)
                {
                    ApplyOutcome::SameAccount(_) => RefreshOutcome::Refreshed,
                    ApplyOutcome::NewAccount(_) => RefreshOutcome::AccountChanged,
                    ApplyOutcome::Unverified(reason) => RefreshOutcome::Unverified(reason),
                    ApplyOutcome::SignedOut => RefreshOutcome::SignedOut,
                    ApplyOutcome::AccountChanged => RefreshOutcome::AccountChanged,
                    ApplyOutcome::ContextInvalid(_) => RefreshOutcome::ContextInvalid,
                }
            }
            VerifiedCandidate::Rejected => RefreshOutcome::Rejected,
            VerifiedCandidate::Unverified(reason) => {
                let state = self.lock();
                if state.session.is_none() || state.sign_out_in_progress {
                    return RefreshOutcome::SignedOut;
                }
                if state.session_generation != expected_generation {
                    return RefreshOutcome::AccountChanged;
                }
                drop(state);
                ytm_log::warn!("refreshed session could not be verified: {reason}");
                RefreshOutcome::Unverified(reason)
            }
        }
    }

    /// Single-flight, rate-limited fresh export from the player/webview profile.
    ///
    /// Only one caller at a time asks the player; parallel callers wait for that
    /// flight and reuse its result. A verified same-account refresh keeps the
    /// session generation and may retry once; a different account becomes an
    /// account change that clears state and never retries; an unverified export
    /// is not installed and never retried.
    fn ensure_session_refreshed(
        self: &Arc<Self>,
        expected_generation: u64,
        request_revision: u64,
    ) -> RefreshOutcome {
        let mut gate = self.refresh_gate.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            {
                let state = self.lock();
                if state.session.is_none() || state.sign_out_in_progress {
                    return RefreshOutcome::SignedOut;
                }
                if state.session_generation != expected_generation {
                    return RefreshOutcome::AccountChanged;
                }
                if state.session_revision > request_revision {
                    return RefreshOutcome::AlreadyFresh;
                }
            }
            if gate.in_flight {
                let flight = gate.flight_id;
                let wait_deadline = Instant::now() + self.session_timeout();
                while gate.in_flight && gate.flight_id == flight {
                    {
                        let state = self.lock();
                        if state.session.is_none() || state.sign_out_in_progress {
                            return RefreshOutcome::SignedOut;
                        }
                        if state.session_generation != expected_generation {
                            return RefreshOutcome::AccountChanged;
                        }
                    }
                    let Some(remaining) = wait_deadline.checked_duration_since(Instant::now())
                    else {
                        return RefreshOutcome::Failed(
                            "timed out waiting for the session refresh".into(),
                        );
                    };
                    let wait_for = remaining.min(Duration::from_millis(25));
                    let (guard, _) = self
                        .refresh_cv
                        .wait_timeout(gate, wait_for)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    gate = guard;
                }
                if gate.last_completed_flight == flight
                    && gate.last_attempt_generation == expected_generation
                {
                    let outcome = gate.last_outcome.clone().unwrap_or_else(|| {
                        RefreshOutcome::Failed("refresh ended without an outcome".into())
                    });
                    let apply_guard =
                        matches!(outcome, RefreshOutcome::Refreshed | RefreshOutcome::AlreadyFresh);
                    if apply_guard {
                        let (state_generation, signed_in, sign_out_in_progress) = {
                            let state = self.lock();
                            (
                                state.session_generation,
                                state.session.is_some(),
                                state.sign_out_in_progress,
                            )
                        };
                        return waiter_outcome_after_wait(
                            outcome,
                            expected_generation,
                            state_generation,
                            signed_in,
                            sign_out_in_progress,
                        );
                    }
                    return outcome;
                }
                continue;
            }
            if let Some(started) = gate.last_attempt
                && gate.last_attempt_generation == expected_generation
                && started.elapsed() < self.refresh_min_interval()
            {
                return match gate.last_outcome {
                    Some(RefreshOutcome::Unreachable) => RefreshOutcome::Unreachable,
                    _ => RefreshOutcome::RateLimited,
                };
            }
            gate.in_flight = true;
            gate.flight_id = gate.flight_id.wrapping_add(1);
            let flight_id = gate.flight_id;
            gate.last_attempt = Some(Instant::now());
            gate.last_attempt_generation = expected_generation;
            gate.last_outcome = None;
            drop(gate);

            // With a stored sign-in the client renews it itself.
            let outcome = if self.session_sink.vault().is_some() {
                self.renew_after_rejection(expected_generation)
            } else {
                let export = self.host.refresh_session();
                match export {
                    Ok(Some(session)) => {
                        self.verify_and_install_refresh(expected_generation, session)
                    }
                    Ok(None) => {
                        let state = self.lock();
                        if state.session.is_none() || state.sign_out_in_progress {
                            RefreshOutcome::SignedOut
                        } else if state.session_generation != expected_generation {
                            RefreshOutcome::AccountChanged
                        } else {
                            RefreshOutcome::NoSession
                        }
                    }
                    Err(error) => {
                        ytm_log::debug!("webview session refresh failed: {error}");
                        let state = self.lock();
                        if state.session.is_none() || state.sign_out_in_progress {
                            RefreshOutcome::SignedOut
                        } else if state.session_generation != expected_generation {
                            RefreshOutcome::AccountChanged
                        } else {
                            RefreshOutcome::Failed(error.to_string())
                        }
                    }
                }
            };
            let mut gate = self.refresh_gate.lock().unwrap_or_else(PoisonError::into_inner);
            gate.in_flight = false;
            gate.last_attempt = Some(Instant::now());
            gate.last_attempt_generation = expected_generation;
            gate.last_completed_flight = flight_id;
            gate.last_outcome = Some(outcome.clone());
            self.refresh_cv.notify_all();
            return outcome;
        }
    }

    fn write_block_reason(&self) -> Option<&'static str> {
        let state = self.lock();
        if state.account_checking {
            Some("Your account is still being checked. Try again in a moment.")
        } else if state.account_unconfirmed {
            Some("Signed in, but the account could not be confirmed yet. Try again.")
        } else if state.account_context_invalid
            || state.session.as_ref().is_some_and(|session| !session.account_context_valid())
        {
            Some("We couldn't confirm your account details. Try again.")
        } else {
            None
        }
    }

    /// Runs one API call bound to an immutable session snapshot with one
    /// refresh+retry after a signed-out/unauthorised result. The snapshot's
    /// generation is checked before the first send, in the refresh waiter and
    /// again immediately before the retry.
    fn run_api_with_refresh<T, F>(
        self: &Arc<Self>,
        snapshot: RequestSession,
        write: bool,
        mut call: F,
    ) -> Result<T, ApiError>
    where
        F: FnMut() -> Result<T, ApiError>,
    {
        let result = self.run_api_refreshing(snapshot, write, &mut call);
        if write && result.is_ok() {
            self.lock().pages.mark_stale();
        }
        result
    }

    fn run_api_refreshing<T, F>(
        self: &Arc<Self>,
        snapshot: RequestSession,
        write: bool,
        mut call: F,
    ) -> Result<T, ApiError>
    where
        F: FnMut() -> Result<T, ApiError>,
    {
        let request_revision = self.lock().session_revision;
        let first = loop {
            self.wait_for_session_delivery();
            let _session_gate = self.gate_read();
            if self.session_delivery_pending() {
                continue;
            }
            if !self.request_session_current(&snapshot) {
                return Err(ApiError::Cancelled);
            }
            if write && let Some(reason) = self.write_block_reason() {
                return Err(ApiError::Unavailable(reason.to_owned()));
            }
            break call();
        };
        if !matches!(&first, Err(error) if is_auth_failure(error)) {
            return first;
        }
        let had_session = snapshot.session.is_some() && {
            let state = self.lock();
            state.session.is_some() && state.session_generation == snapshot.generation
        };
        if !had_session {
            return first;
        }
        match self.ensure_session_refreshed(snapshot.generation, request_revision) {
            RefreshOutcome::Refreshed | RefreshOutcome::AlreadyFresh => loop {
                self.wait_for_session_delivery();
                let _session_gate = self.gate_read();
                if self.session_delivery_pending() {
                    continue;
                }
                if !self.request_session_current(&snapshot) {
                    return Err(ApiError::Cancelled);
                }
                if write && let Some(reason) = self.write_block_reason() {
                    return Err(ApiError::Unavailable(reason.to_owned()));
                }
                break call();
            },
            RefreshOutcome::ContextInvalid => Err(ApiError::Unavailable(
                "We couldn't confirm your account details. Try again.".to_owned(),
            )),
            RefreshOutcome::Unreachable => Err(self.kept_after_failed_renewal()),
            _ => match first {
                Err(error) if is_auth_failure(&error) && !error.requires_sign_in() => {
                    Err(ApiError::SessionExpired)
                }
                other => other,
            },
        }
    }

    fn run_account_with_refresh<F>(
        self: &Arc<Self>,
        snapshot: RequestSession,
        mut call: F,
    ) -> Result<AccountState, ApiError>
    where
        F: FnMut() -> Result<AccountState, ApiError>,
    {
        let request_revision = self.lock().session_revision;
        let had_session = snapshot.session.is_some() && {
            let state = self.lock();
            state.session.is_some() && state.session_generation == snapshot.generation
        };
        let first = loop {
            self.wait_for_session_delivery();
            let _session_gate = self.gate_read();
            if self.session_delivery_pending() {
                continue;
            }
            if !self.request_session_current(&snapshot) {
                return Err(ApiError::Cancelled);
            }
            break call();
        };
        let auth_failed = match &first {
            Err(error) => is_auth_failure(error),
            Ok(AccountState::Expired) => had_session,
            Ok(AccountState::SignedOut) => had_session,
            _ => false,
        };
        if !auth_failed || !had_session {
            return match first {
                Ok(AccountState::Expired) if had_session => Err(ApiError::SessionExpired),
                Ok(AccountState::SignedOut) if had_session => Err(ApiError::NotSignedIn),
                other => other,
            };
        }
        let refresh = self.ensure_session_refreshed(snapshot.generation, request_revision);
        if matches!(refresh, RefreshOutcome::Unreachable) {
            return Err(self.kept_after_failed_renewal());
        }
        if matches!(refresh, RefreshOutcome::ContextInvalid) {
            return Err(ApiError::Unavailable(
                "We couldn't confirm your account details. Try again.".to_owned(),
            ));
        }
        let retry = matches!(refresh, RefreshOutcome::Refreshed | RefreshOutcome::AlreadyFresh)
            && {
                let _session_gate = self.gate_read();
                self.request_session_current(&snapshot)
            };
        let result = if retry {
            loop {
                self.wait_for_session_delivery();
                let _session_gate = self.gate_read();
                if self.session_delivery_pending() {
                    continue;
                }
                if !self.request_session_current(&snapshot) {
                    return Err(ApiError::Cancelled);
                }
                break call();
            }
        } else {
            first
        };
        match result {
            Ok(AccountState::Expired) if had_session => Err(ApiError::SessionExpired),
            Ok(AccountState::SignedOut) if had_session => Err(ApiError::NotSignedIn),
            Err(error) if !retry && is_auth_failure(&error) && !error.requires_sign_in() => {
                Err(ApiError::SessionExpired)
            }
            other => other,
        }
    }

    fn session_generation(&self) -> u64 {
        self.lock().session_generation
    }

    /// Whether work started at `generation` still belongs to the current session.
    /// A requested sign-out ends it at once, although clearing the session runs
    /// later: a write that fails in between must not be reported as an expiry.
    fn session_is_current(&self, generation: u64) -> bool {
        let state = self.lock();
        state.session_generation == generation && !state.sign_out_in_progress
    }

    fn current_route_is_home(&self) -> bool {
        self.lock().current_route == Route::Home
    }

    fn current_route(&self) -> Route {
        self.lock().current_route.clone()
    }

    fn player_availability(&self) -> PlayerAvailability {
        self.lock().availability.clone()
    }

    fn emit(&self, event: UiEvent) {
        if let UiEvent::Focus(view) = &event
            && let Some(discover) = self.discover.get()
        {
            let lists = view.groups.iter().flat_map(|group| group.playlists.iter());
            discover.focus_lists(lists.map(|list| list.id.clone()).collect());
        }
        // Sign-in, sign-out and account checks change whose data discovery uses.
        if matches!(event, UiEvent::Account(_) | UiEvent::AccountStatus { .. })
            && let Some(discover) = self.discover.get()
        {
            discover.poke();
        }
        match &event {
            UiEvent::PageLoaded { .. } => {
                self.startup_step(warm::Step::Home, StartupStepState::Done)
            }
            UiEvent::PageFailed { .. } => {
                self.startup_step(warm::Step::Home, StartupStepState::Failed)
            }
            _ => {}
        }
        let step = match &event {
            UiEvent::PlayerState(state) => self.player_step(state),
            _ => PlayerStep::Change,
        };
        if STATE_LOCKS_HELD.get() == 0 {
            match step {
                PlayerStep::Same => {}
                PlayerStep::Position => self.channel.push_progress(event),
                PlayerStep::Change => self.channel.push(event),
            }
        } else {
            // The wake callback runs after the lock is released.
            self.channel.enqueue(event);
            WAKE_PENDING.set(true);
        }
    }

    /// What `state` adds to the one sent before it.
    fn player_step(&self, state: &PlayerState) -> PlayerStep {
        let mut sent = self.sent_player.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(last) = sent.as_mut() {
            let position = last.video_progress;
            last.video_progress = state.video_progress;
            if last == state {
                let now = state.video_progress;
                let playing = state.track_state != VideoState::Paused;
                // Within one second nothing on screen changes.
                if now.floor() == position.floor() && (now != position || !playing) {
                    return PlayerStep::Same;
                }
                // A seek must be drawn at once: nothing may follow it.
                let jumped = !playing || now < position || now - position > 2.0;
                return if jumped { PlayerStep::Change } else { PlayerStep::Position };
            }
        }
        *sent = Some(state.clone());
        PlayerStep::Change
    }

    fn toast(&self, toast: Toast) {
        self.emit(UiEvent::Toast(toast));
    }

    /// The player's state without the optimistic ratings. Anything that is sent on
    /// goes through `emit_rated_state`, which applies them in order.
    fn unrated_player_state(&self) -> PlayerState {
        let mut state = self.backend.state();
        if state.track.is_none()
            && let Some(restored) = self.lock().restored.clone()
        {
            state = restored;
        }
        state
    }

    fn player_state_with_overrides(&self) -> PlayerState {
        let mut state = self.unrated_player_state();
        if let Some(track) = state.track.as_mut()
            && let Some(status) = self.lock().like_overrides.get(&track.id)
        {
            track.like_status = *status;
        }
        state
    }

    fn emit_player_state(&self) {
        let state = self.unrated_player_state();
        self.emit_rated_state(state);
    }

    fn emit_rated_state(&self, mut state: PlayerState) {
        let _order = self.rated_emit.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(track) = state.track.as_mut()
            && let Some(status) = self.lock().like_overrides.get(&track.id)
        {
            track.like_status = *status;
        }
        self.sidebar_player(&state);
        self.sync_queue_page(&state);
        self.emit(UiEvent::PlayerState(Box::new(state)));
    }

    fn set_availability(&self, availability: PlayerAvailability, notify: bool) {
        let changed = {
            let mut state = self.lock();
            if state.availability == availability {
                false
            } else {
                state.availability = availability.clone();
                true
            }
        };
        if notify && changed {
            self.emit(UiEvent::PlayerAvailability(availability));
        }
    }

    fn on_bus_event(self: &Arc<Self>, event: &Event) {
        match event {
            Event::PlayerState(state) => {
                let offered = {
                    let mut control = self.lock();
                    if state.track_state == VideoState::Playing {
                        control.offered = false;
                    }
                    control.offered
                };
                // Keep the saved resume track up to date (state.lastVideoId/PlaylistId).
                if let Some(track) = state.track.as_ref().filter(|_| !offered) {
                    let playlist = state.playlist_id.as_deref().unwrap_or("");
                    let _ = self.state.set_last_track(&track.id, playlist);
                    let mut url = format!("https://music.youtube.com/watch?v={}", track.id);
                    if !playlist.is_empty() {
                        url.push_str("&list=");
                        url.push_str(playlist);
                    }
                    let _ = self.state.set_last_url(&url);
                }
                if !offered {
                    self.resume.observe(state);
                }
                let mut adjusted = (**state).clone();
                {
                    let mut control = self.lock();
                    if adjusted.track.is_some() {
                        control.restored = None;
                    } else if let Some(restored) = control.restored.clone() {
                        adjusted = restored;
                    }
                }
                if self.player_availability() != PlayerAvailability::Running
                    && !matches!(self.player_availability(), PlayerAvailability::Unavailable { .. })
                {
                    self.set_availability(PlayerAvailability::Running, true);
                }
                if let Some(discover) = self.discover.get() {
                    discover.player(&adjusted);
                }
                self.emit_rated_state(adjusted);
            }
            Event::ViewStatus(ViewStatus::Ready) | Event::ViewRecreated => {
                self.set_availability(PlayerAvailability::Running, true);
            }
            Event::ViewStatus(ViewStatus::LoadFailed) => {
                ytm_log::warn!("player view reported load failed");
                self.player_unavailable("YouTube Music couldn't be loaded. Try again.".to_string());
            }
            Event::ViewLoadFailed { code, description } => {
                ytm_log::warn!("player view load failed (code {code}): {description}");
                self.player_unavailable("YouTube Music couldn't be loaded. Try again.".to_string());
            }
            Event::ViewUnresponsive(true) => {
                ytm_log::warn!("player view reported unresponsive");
                self.toast(Toast::error("Playback stopped responding. Try again."));
            }
            Event::WindowBounds { window, bounds } => {
                if let Some(bounds) = bounds {
                    match window.as_str() {
                        "main" => {
                            let _ = self.state.set_window_bounds(*bounds);
                        }
                        "miniplayer" => {
                            let _ = self.state.set_miniplayer_bounds(*bounds);
                        }
                        _ => {}
                    }
                }
            }
            Event::IntegrationState { name, state } => {
                if let IntegrationState::Failed(reason) = state {
                    ytm_log::error!("integration {name} failed: {reason}");
                    self.toast(Toast::error(format!(
                        "Couldn't turn on {name}. Check Settings for details."
                    )));
                }
            }
            Event::PlaybackSignal(PlaybackSignal::EndOfQueue) => {
                if !self.play_first_recommendation()
                    && let Some(discover) = self.discover.get()
                {
                    discover.end_of_queue();
                }
            }
            Event::PlaybackSignal(PlaybackSignal::NewPlayback)
            | Event::PlaylistCreated { .. }
            | Event::PlaylistDeleted { .. }
            | Event::SettingChanged { .. }
            | Event::SettingsReloaded { .. }
            | Event::ViewStatus(_)
            | Event::ViewUnresponsive(false)
            | Event::ExternalRequest { .. } => {}
        }
    }

    fn player_unavailable(&self, reason: String) {
        // Host failures are logged with their safe reason but are never treated as an
        // application crash: the native UI stays usable and only the playback area
        // shows the failure plus an explicit retry.
        ytm_log::error!("Player unavailable: {reason}");
        let was_available =
            !matches!(self.player_availability(), PlayerAvailability::Unavailable { .. });
        self.set_availability(PlayerAvailability::Unavailable { reason: reason.clone() }, true);
        if was_available {
            self.toast(Toast::error(format!("Playback unavailable: {reason}")));
        }
        // Treat playback as paused when the host is gone (architecture §6).
        let mut state = self.unrated_player_state();
        if state.track.is_some() {
            state.track_state = ytm_core::VideoState::Paused;
        }
        self.emit_rated_state(state);
    }

    fn dispatch(self: &Arc<Self>, action: UiAction) {
        match action {
            UiAction::Navigate(route) => self.navigate(route),
            UiAction::PrefetchRoute { route } => self.prefetch_hovered(route),
            UiAction::PrefetchVisible { routes } => self.prefetch_visible(routes),
            UiAction::Back => {
                self.go_back();
            }
            UiAction::Forward => {
                self.go_forward();
            }
            UiAction::Refresh => {
                let route = self.current_route();
                if self.waits_for_account() {
                    return;
                }
                self.emit(UiEvent::Navigated {
                    route: route.clone(),
                    kind: NavigationKind::Reload,
                });
                self.load_route(route.clone(), true);
                if route == Route::Home {
                    self.refresh_account();
                }
            }
            UiAction::LoadMore => self.load_more(),
            UiAction::SetMood(mood) => self.set_mood(mood),
            UiAction::RefreshFocus => self.refresh_focus(),

            UiAction::PlayPause => self.execute_commands(vec![Command::PlayPause]),
            UiAction::Play => self.execute_commands(vec![Command::Play]),
            UiAction::Pause => self.execute_commands(vec![Command::Pause]),
            UiAction::Next => self.execute_commands(vec![Command::Next]),
            UiAction::Previous => self.execute_commands(vec![Command::Previous]),
            UiAction::SeekTo(seconds) => {
                let state = self.backend.state();
                let duration = state
                    .track
                    .as_ref()
                    .map(|track| f64::from(track.duration_seconds))
                    .unwrap_or(0.0);
                if !seconds.is_finite() || seconds < 0.0 {
                    self.toast(Toast::error("That position is outside the track."));
                    return;
                }
                let buffered = state.clamp_seek(seconds);
                let clamped = if duration > 0.0 { buffered.min(duration) } else { buffered };
                self.execute_commands(vec![Command::SeekTo(clamped)]);
            }
            UiAction::SetVolume(volume) => {
                if volume > 100 {
                    self.toast(Toast::error("Volume must be between 0 and 100."));
                    return;
                }
                self.execute_commands(vec![Command::SetVolume(volume)]);
            }
            UiAction::SetPlaybackSpeed(speed) => {
                if !speed.is_finite()
                    || !(ytm_core::speed::MIN_PLAYBACK_SPEED..=ytm_core::speed::MAX_PLAYBACK_SPEED)
                        .contains(&speed)
                {
                    self.toast(Toast::error("Playback speed must be between 0.5x and 2x."));
                    return;
                }
                if let Err(error) = self.store.set("playback.speed", serde_json::json!(speed)) {
                    ytm_log::warn!("could not save playback speed: {error}");
                    self.toast(Toast::error("Couldn't save the playback speed. Try again."));
                }
            }
            UiAction::ToggleMute => self.execute_commands(vec![Command::ToggleMute]),
            UiAction::PlayPlaylist { playlist_id } => self.play_playlist(playlist_id),
            UiAction::PlayHomeMix { id } => {
                if let Some(discover) = self.discover.get() {
                    discover.play_mix(id);
                }
            }
            UiAction::LoadSidebarPlaylists => self.refresh_sidebar(),
            UiAction::ToggleShuffle => self.execute_commands(vec![Command::Shuffle]),
            UiAction::SetSleepTimer { minutes } => self.set_sleep_timer(
                minutes.map(|minutes| Duration::from_secs(u64::from(minutes) * 60)),
            ),
            UiAction::CycleRepeatMode => self.execute_commands(vec![Command::CycleRepeatMode]),
            UiAction::PlayTrack { video_id, playlist_id, as_video, queue_index } => {
                if video_id.trim().is_empty() {
                    self.toast(Toast::error("That track can't be played."));
                    return;
                }
                if let Some(row) = queue_index
                    && self.play_queue_row(&video_id, row)
                {
                    return;
                }
                let mut commands = self.episode_commands(&video_id);
                commands.push(Command::Navigate(NavigateTarget {
                    video_id,
                    playlist_id,
                    as_video,
                }));
                commands.push(Command::Play);
                self.execute_commands(commands);
            }
            UiAction::QueueAdd { video_id } => {
                let mut commands = self.episode_commands(&video_id);
                commands.push(Command::QueueAdd(QueueAddRequest {
                    video_id,
                    playlist_id: None,
                    index: None,
                }));
                self.execute_commands(commands);
            }
            UiAction::QueueRemove { index } => self.queue_remove(index),
            UiAction::QueueMove { from_index, to_index } => {
                self.queue_move(from_index, to_index);
            }
            UiAction::ClearQueue => self.clear_queue(),
            UiAction::UndoClearQueue => self.undo_clear_queue(),
            UiAction::PlayNext { video_id, queue_index } => self.play_next(video_id, queue_index),
            UiAction::SetNotInterested { video_id, on, queue_index } => {
                self.lock().pages.mark_stale();
                if let Some(discover) = self.discover.get() {
                    discover.set_not_interested(video_id, on, queue_index);
                }
            }
            UiAction::UndoNotInterested => self.undo_not_interested(),
            UiAction::HideHomeCard { card, video_id } => {
                self.lock().pages.mark_stale();
                if let Some(discover) = self.discover.get() {
                    if let Some(video_id) = video_id {
                        discover.set_not_interested(video_id, true, None);
                    }
                    discover.hide_home_card(card);
                }
            }
            UiAction::HideHomeShelf { shelf } => {
                self.lock().pages.mark_stale();
                if let Some(discover) = self.discover.get() {
                    discover.hide_home_shelf(shelf);
                }
            }

            UiAction::SetLike { target, state } => self.set_like(target, state, None),
            UiAction::AddToPlaylist { playlist_id, video_id } => {
                if let Some(discover) = self.discover.get() {
                    discover.rated(&video_id, Feedback::AddToPlaylist);
                }
                let snapshot = self.request_session_snapshot();
                let api = Arc::clone(&self.api);
                let weak = Arc::downgrade(self);
                let runner = Arc::clone(&self.runner);
                runner.spawn(
                    "ytm-api-write",
                    Box::new(move || {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        let cancel = Cancellation::new();
                        let result = inner.run_api_with_refresh(snapshot.clone(), true, || {
                            block_on(api.add_to_playlist(&playlist_id, &video_id, &cancel))
                        });
                        if inner.session_is_current(snapshot.generation) {
                            inner.finish_generic_write(
                                result,
                                "Couldn't add to playlist",
                                Some("Added to playlist".to_string()),
                                snapshot.generation,
                            );
                        } else if result.is_err() {
                            inner.write_not_done("Couldn't add to playlist");
                        }
                    }),
                );
            }
            UiAction::DeletePlaylist { playlist_id } => {
                let snapshot = self.request_session_snapshot();
                let api = Arc::clone(&self.api);
                let weak = Arc::downgrade(self);
                let runner = Arc::clone(&self.runner);
                runner.spawn(
                    "ytm-api-write",
                    Box::new(move || {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        let cancel = Cancellation::new();
                        let result = inner.run_api_with_refresh(snapshot.clone(), true, || {
                            let request = DeletePlaylistRequest::new(
                                playlist_id.clone(),
                                ConfirmDelete::CONFIRM,
                            );
                            block_on(api.delete_playlist(request, &cancel))
                        });
                        if inner.session_is_current(snapshot.generation) {
                            match result {
                                Ok(()) => {
                                    inner.bus.publish(&Event::PlaylistDeleted {
                                        playlist_id: playlist_id.clone(),
                                    });
                                    inner.toast(Toast::success("Deleted playlist"));
                                    let mut removed = Vec::new();
                                    for id in [
                                        playlist_id.clone(),
                                        normalize_playlist_id(&playlist_id).to_owned(),
                                        format!("VL{}", normalize_playlist_id(&playlist_id)),
                                    ] {
                                        let route = Route::Playlist { id };
                                        inner.lock().pages.remove(&route);
                                        if !removed.contains(&route) {
                                            removed.push(route);
                                        }
                                    }
                                    inner.remove_page_copies_async(removed);
                                    inner.refresh_sidebar();
                                    let on_deleted = matches!(
                                        inner.current_route(),
                                        Route::Playlist { id } if id == playlist_id
                                    );
                                    if on_deleted {
                                        inner.navigate(Route::Home);
                                    }
                                }
                                Err(error) => inner.write_error(
                                    &error,
                                    "Couldn't delete playlist",
                                    Some(snapshot.generation),
                                ),
                            }
                        } else if result.is_err() {
                            inner.write_not_done("Couldn't delete playlist");
                        }
                    }),
                );
            }
            UiAction::CreatePlaylist(request) => {
                let snapshot = self.request_session_snapshot();
                let api = Arc::clone(&self.api);
                let weak = Arc::downgrade(self);
                let runner = Arc::clone(&self.runner);
                runner.spawn(
                    "ytm-api-write",
                    Box::new(move || {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        let cancel = Cancellation::new();
                        let result = inner.run_api_with_refresh(snapshot.clone(), true, || {
                            block_on(api.create_playlist(request.clone(), &cancel))
                        });
                        if inner.session_is_current(snapshot.generation) {
                            match result {
                                Ok(summary) => {
                                    inner.bus.publish(&Event::PlaylistCreated {
                                        title: summary.title.clone(),
                                        id: summary.id.clone(),
                                    });
                                    inner.toast(Toast::success(format!(
                                        "Created playlist '{}'",
                                        summary.title
                                    )));
                                    inner.refresh_sidebar();
                                }
                                Err(error) => inner.write_error(
                                    &error,
                                    "Couldn't create playlist",
                                    Some(snapshot.generation),
                                ),
                            }
                        } else if result.is_err() {
                            inner.write_not_done("Couldn't create playlist");
                        }
                    }),
                );
            }
            UiAction::EditPlaylist { playlist_id, edit } => {
                let playlist_id = playlist_id.strip_prefix("VL").unwrap_or(&playlist_id).to_owned();
                let snapshot = self.request_session_snapshot();
                let api = Arc::clone(&self.api);
                let weak = Arc::downgrade(self);
                let runner = Arc::clone(&self.runner);
                let removal = match &edit {
                    PlaylistEdit::RemoveVideo { video_id, set_video_id } => self
                        .remove_playlist_row_optimistically(
                            &playlist_id,
                            video_id,
                            set_video_id.as_deref(),
                        ),
                    _ => None,
                };
                let context = playlist_edit_context(&edit);
                let success_message = match &edit {
                    PlaylistEdit::RemoveVideo { .. } => "Removed from playlist".to_string(),
                    _ => "Playlist updated".to_string(),
                };
                let edit_for_task = edit.clone();
                runner.spawn(
                    "ytm-api-write",
                    Box::new(move || {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        let cancel = Cancellation::new();
                        let mut resolved = edit_for_task;
                        if playlist_edit_needs_set_ids(&resolved) {
                            let fetched =
                                inner.run_api_with_refresh(snapshot.clone(), false, || {
                                    block_on(api.playlist(&playlist_id, None, &cancel))
                                });
                            let resolution = match fetched {
                                Ok(page) => resolve_playlist_edit_set_ids(&mut resolved, &page),
                                Err(error) => {
                                    if let Some(removal) = removal.as_ref() {
                                        inner.restore_removed_playlist_row(removal);
                                    }
                                    if inner.session_is_current(snapshot.generation) {
                                        inner.playlist_edit_error(
                                            &error,
                                            context,
                                            Some(snapshot.generation),
                                        );
                                    }
                                    return;
                                }
                            };
                            if let Err(reason) = resolution {
                                if let Some(removal) = removal.as_ref() {
                                    inner.restore_removed_playlist_row(removal);
                                }
                                if inner.session_is_current(snapshot.generation) {
                                    inner.playlist_edit_failed_reason(
                                        &reason,
                                        context,
                                        snapshot.generation,
                                    );
                                }
                                return;
                            }
                        }
                        let result = inner.run_api_with_refresh(snapshot.clone(), true, || {
                            block_on(api.edit_playlist(&playlist_id, resolved.clone(), &cancel))
                        });
                        if inner.session_is_current(snapshot.generation) {
                            match result {
                                Ok(()) => inner.finish_playlist_edit_success(
                                    &playlist_id,
                                    &resolved,
                                    Some(success_message),
                                ),
                                Err(error) => {
                                    if let Some(removal) = removal.as_ref() {
                                        inner.restore_removed_playlist_row(removal);
                                    }
                                    inner.playlist_edit_error(
                                        &error,
                                        context,
                                        Some(snapshot.generation),
                                    );
                                }
                            }
                        } else {
                            if let Some(removal) = removal.as_ref() {
                                inner.restore_removed_playlist_row(removal);
                            }
                            if result.is_err() {
                                inner.write_not_done(context);
                            }
                        }
                    }),
                );
            }
            UiAction::SetLibrary { target, add } => {
                let snapshot = self.request_session_snapshot();
                let api = Arc::clone(&self.api);
                let weak = Arc::downgrade(self);
                let runner = Arc::clone(&self.runner);
                runner.spawn(
                    "ytm-api-write",
                    Box::new(move || {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        let cancel = Cancellation::new();
                        let result = inner.run_api_with_refresh(snapshot.clone(), true, || {
                            block_on(api.set_library(&target, add, &cancel))
                        });
                        if inner.session_is_current(snapshot.generation) {
                            let success =
                                if add { "Added to library" } else { "Removed from library" };
                            inner.finish_generic_write(
                                result,
                                "Couldn't update your library",
                                Some(success.to_string()),
                                snapshot.generation,
                            );
                            inner.refresh_sidebar();
                        } else if result.is_err() {
                            inner.write_not_done("Couldn't update your library");
                        }
                    }),
                );
            }

            UiAction::OpenSignIn => self.start_sign_in(),
            UiAction::DismissSignInConfirmation => self.dismiss_sign_in_confirmation(),
            UiAction::SignOut => self.sign_out(),
            UiAction::OpenSettings => self.navigate(Route::Settings),
            UiAction::CloseSettings => {
                if self.current_route() == Route::Settings {
                    self.go_back();
                }
            }
            UiAction::MinimizeWindow => self.lifecycle.minimize(),
            UiAction::ToggleMaximizeWindow => self.lifecycle.toggle_maximize(),
            UiAction::CloseWindow => {
                let decision = self.lifecycle.request_close(None, None);
                if decision == crate::lifecycle::CloseDecision::HideToTray {
                    self.release_for_tray_hide();
                }
            }
            UiAction::RetryStream => self.retry_stream(),
            UiAction::RetryAccountVerification => self.retry_account_verification(),
            UiAction::SetAlwaysOnTop { always_on_top } => {
                self.lifecycle.set_always_on_top(always_on_top);
            }
            UiAction::ResolveSongLinks { video_id } => self.resolve_song_links(video_id),
            // Handled by the runtime (authorization broker, services, import prompt).
            UiAction::RespondAuthorization { .. }
            | UiAction::DismissIntegrationError { .. }
            | UiAction::ResolveLegacyImport { .. } => {}
        }
    }

    /// Pauses once the time is up. It only ever pauses: nothing starts again.
    fn set_sleep_timer(self: &Arc<Self>, after: Option<Duration>) {
        let id = self.sleep_timer.fetch_add(1, Ordering::SeqCst) + 1;
        let Some(after) = after else {
            return;
        };
        let weak = Arc::downgrade(self);
        // Its own thread: nothing should wait an hour for it at shutdown.
        let spawned =
            std::thread::Builder::new().name("ytm-sleep-timer".to_owned()).spawn(move || {
                let until = Instant::now() + after;
                loop {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    if inner.sleep_timer.load(Ordering::SeqCst) != id {
                        return;
                    }
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        inner.execute_commands(vec![Command::Pause]);
                        inner.toast(Toast::success("Sleep timer: playback paused."));
                        return;
                    }
                    drop(inner);
                    std::thread::sleep(left.min(Duration::from_millis(500)));
                }
            });
        if spawned.is_err() {
            self.toast(Toast::error("The sleep timer couldn't be started."));
        }
    }

    fn retry_stream(self: &Arc<Self>) {
        self.queue_player_job(PlayerJob::Retry);
    }

    fn queue_player_job(&self, job: PlayerJob) {
        if self.player_tx.lock().unwrap_or_else(PoisonError::into_inner).send(job).is_err() {
            ytm_log::warn!("player command queue is closed");
        }
    }

    fn go_back(self: &Arc<Self>) {
        let new_route = {
            let mut state = self.lock();
            let route = state.history.back();
            if let Some(route) = &route {
                state.current_route = route.clone();
            }
            route
        };
        if let Some(route) = new_route {
            self.emit(UiEvent::Navigated { route: route.clone(), kind: NavigationKind::Back });
            if route.is_window() {
                self.cancel_pending_page();
            } else {
                self.visit(route);
            }
        }
    }

    fn go_forward(self: &Arc<Self>) {
        let new_route = {
            let mut state = self.lock();
            let route = state.history.forward();
            if let Some(route) = &route {
                state.current_route = route.clone();
            }
            route
        };
        if let Some(route) = new_route {
            self.emit(UiEvent::Navigated { route: route.clone(), kind: NavigationKind::Forward });
            if route.is_window() {
                self.cancel_pending_page();
            } else {
                self.visit(route);
            }
        }
    }

    fn start_sign_in(&self) {
        let sign_in = Arc::clone(&self.sign_in.read().unwrap_or_else(PoisonError::into_inner));
        if let Err(error) = sign_in.start_sign_in() {
            ytm_log::warn!("could not start sign-in: {error}");
            self.toast(Toast::info("Sign-in isn't available in this build."));
        }
    }

    fn navigate(self: &Arc<Self>, route: Route) {
        // Sign-in is an action, not a page: stay where the user is.
        if route == Route::SignIn {
            self.start_sign_in();
            return;
        }
        {
            let mut state = self.lock();
            state.history.push(route.clone());
            state.current_route = route.clone();
        }
        self.emit(UiEvent::Navigated { route: route.clone(), kind: NavigationKind::Push });
        if route.is_window() {
            self.cancel_pending_page();
            return;
        }
        self.visit(route);
    }

    fn clear_session_scoped_state(&self, state: &mut ControlState) -> [Option<Pending>; 2] {
        state.generation = state.generation.saturating_add(1);
        state.pages.clear();
        for job in state.prefetching.values() {
            job.cancel.cancel();
        }
        state.prefetching.clear();
        state.prefetch_queue.clear();
        state.prefetch_stopped = false;
        state.prefetch_offline_until = None;
        state.like_overrides.clear();
        state.pending_likes.clear();
        // The first sign-in check of a launch must not drop what was restored.
        if state.restored.is_none() {
            state.tray_released = None;
        }
        [state.pending_page.take(), state.pending_more.take()]
    }

    fn cancel_pending_page(&self) {
        let pending = {
            let mut state = self.lock();
            state.generation = state.generation.saturating_add(1);
            let page = state.pending_page.take();
            let more = state.pending_more.take();
            let cancelled = u64::from(page.is_some()) + u64::from(more.is_some());
            if cancelled > 0 {
                state.cancelled_requests = state.cancelled_requests.saturating_add(cancelled);
                state.stale_dropped = state.stale_dropped.saturating_add(cancelled);
            }
            (page, more)
        };
        for pending in [pending.0, pending.1].into_iter().flatten() {
            pending.cancel.cancel();
        }
    }

    fn load_route(self: &Arc<Self>, route: Route, show_loading: bool) {
        if route.is_window() {
            return;
        }
        // Supersede any in-flight page/load-more request.
        let cancelled = {
            let mut state = self.lock();
            state.generation = state.generation.saturating_add(1);
            let page = state.pending_page.take();
            let more = state.pending_more.take();
            (page, more)
        };
        let cancelled_shown = cancelled.0.as_ref().is_some_and(|pending| pending.shown);
        let mut cancelled_count = 0u64;
        for pending in [cancelled.0, cancelled.1].into_iter().flatten() {
            pending.cancel.cancel();
            cancelled_count += 1;
        }
        let cancel = Cancellation::new();
        // A reload still on screen as loading must not be held back.
        let asked = show_loading || cancelled_shown;
        let (id, snapshot) = {
            let mut state = self.lock();
            let generation = state.generation;
            let snapshot = RequestSession {
                generation: state.session_generation,
                session: state.session.clone(),
            };
            let id = state.next_id;
            state.next_id += 1;
            if cancelled_count > 0 {
                state.stale_dropped = state.stale_dropped.saturating_add(cancelled_count);
                state.cancelled_requests = state.cancelled_requests.saturating_add(cancelled_count);
            }
            state.pending_page =
                Some(Pending { id, cancel: cancel.clone(), generation, shown: asked });
            (id, snapshot)
        };
        let generation = self.lock().generation;
        if show_loading {
            self.emit(UiEvent::PageLoading { route: route.clone() });
        }
        let empty_page = match &route {
            Route::Search { query, filter } if query.trim().is_empty() => {
                Some(UiLoadedPage::Search(SearchPage {
                    query: query.clone(),
                    filter: *filter,
                    shelves: Vec::new(),
                    continuation: None,
                }))
            }
            Route::Queue => {
                let player = self.backend.state();
                let video_id = player.track.as_ref().map(|track| track.id.clone());
                let playlist_id = player.playlist_id.clone();
                if video_id.is_none()
                    && playlist_id.as_deref().is_none_or(|id| id.trim().is_empty())
                {
                    Some(UiLoadedPage::Queue(QueuePage {
                        own_uploads: Vec::new(),
                        episodes: Vec::new(),
                        current: None,
                        up_next: Vec::new(),
                        continuation: None,
                        album_versions: Vec::new(),
                        recommendations: Vec::new(),
                    }))
                } else {
                    None
                }
            }
            _ => None,
        };
        let queue_request = if matches!(route, Route::Queue) {
            let player = self.backend.state();
            Some((player.track.as_ref().map(|track| track.id.clone()), player.playlist_id))
        } else {
            None
        };
        let api = Arc::clone(&self.api);
        let weak = Arc::downgrade(self);
        let runner = Arc::clone(&self.runner);
        let route_for_task = route.clone();
        runner.spawn(
            "ytm-api-page",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let result = if let Some(page) = empty_page.clone() {
                    Ok(page)
                } else {
                    inner.run_api_with_refresh(snapshot.clone(), false, || {
                        if let Some((video_id, playlist_id)) = queue_request.as_ref() {
                            let playlist_id =
                                playlist_id.as_deref().map(str::trim).filter(|id| !id.is_empty());
                            block_on(api.queue(video_id.as_deref(), playlist_id, None, &cancel))
                                .map(UiLoadedPage::Queue)
                        } else {
                            fetch_page(&*api, &route_for_task, None, &cancel)
                        }
                    })
                };
                let result = result.map(|page| match page {
                    UiLoadedPage::Queue(mut page) => {
                        if let Some((_, Some(playlist_id))) = queue_request.as_ref() {
                            inner.attach_playlist_recommendations(&mut page, playlist_id);
                        }
                        UiLoadedPage::Queue(page)
                    }
                    other => other,
                });
                inner.finish_page(
                    id,
                    generation,
                    snapshot.generation,
                    snapshot.session.clone(),
                    route_for_task,
                    result,
                );
            }),
        );
    }

    /// What to tell the player before it takes `video_id` from the page shown.
    fn episode_commands(&self, video_id: &str) -> Vec<Command> {
        let state = self.lock();
        let episodes = state
            .pages
            .get(&state.current_route)
            .map(|page| episodes_on_page(page, video_id))
            .unwrap_or_default();
        if episodes.is_empty() { Vec::new() } else { vec![Command::Episodes(episodes)] }
    }

    /// Asks the watch page once for the playing song's artists and album.
    fn resolve_song_links(self: &Arc<Self>, video_id: String) {
        let snapshot = self.request_session_snapshot();
        let api = Arc::clone(&self.api);
        let weak = Arc::downgrade(self);
        let runner = Arc::clone(&self.runner);
        runner.spawn(
            "ytm-api-page",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                let cancel = Cancellation::new();
                let result = inner.run_api_with_refresh(snapshot.clone(), false, || {
                    block_on(api.queue(Some(&video_id), None, None, &cancel))
                });
                // A failure leaves what the player knows; the next open retries.
                let Ok(page) = result else { return };
                let Some(song) = page.current.filter(|track| track.video_id == video_id) else {
                    return;
                };
                if inner.session_is_current(snapshot.generation) {
                    inner.emit(UiEvent::SongLinks(Box::new(song_links(song))));
                }
            }),
        );
    }

    fn load_more(self: &Arc<Self>) {
        self.start_load_more(false);
    }

    fn start_load_more(self: &Arc<Self>, auto: bool) {
        let (route, continuation, existing) = {
            let state = self.lock();
            let route = state.current_route.clone();
            let Some(existing) = state.pages.get(&route).cloned() else {
                return;
            };
            let continuation = page_continuation(&existing);
            (route, continuation, existing)
        };
        let Some(page_token) = continuation else {
            return;
        };
        if route.is_window() {
            return;
        }
        let cancelled = {
            let mut state = self.lock();
            let previous = state.pending_more.take();
            (previous, state.generation)
        };
        if let Some(previous) = cancelled.0 {
            previous.cancel.cancel();
            let mut state = self.lock();
            state.cancelled_requests = state.cancelled_requests.saturating_add(1);
        }
        let generation = cancelled.1;
        let cancel = Cancellation::new();
        let (id, snapshot) = {
            let mut state = self.lock();
            let id = state.next_id;
            state.next_id += 1;
            let snapshot = RequestSession {
                generation: state.session_generation,
                session: state.session.clone(),
            };
            state.pending_more =
                Some(Pending { id, cancel: cancel.clone(), generation, shown: false });
            (id, snapshot)
        };
        let api = Arc::clone(&self.api);
        let weak = Arc::downgrade(self);
        let runner = Arc::clone(&self.runner);
        let route_for_task = route.clone();
        runner.spawn(
            "ytm-api-more",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let result = inner.run_api_with_refresh(snapshot.clone(), false, || {
                    fetch_page(&*api, &route_for_task, Some(page_token.clone()), &cancel)
                });
                inner.finish_load_more(
                    id,
                    generation,
                    snapshot.generation,
                    snapshot.session.clone(),
                    route_for_task,
                    existing,
                    result,
                    auto,
                );
            }),
        );
    }

    fn finish_page(
        self: &Arc<Self>,
        id: u64,
        generation: u64,
        session_generation: u64,
        request_session: Option<Session>,
        route: Route,
        result: Result<ytm_ui::LoadedPage, ApiError>,
    ) {
        match result {
            Ok(page) => {
                let _session_gate = self.gate_read();
                let mut asked = false;
                let mut held = false;
                let accepted = {
                    let mut state = self.lock();
                    let matches = state.pending_page.as_ref().is_some_and(|pending| {
                        pending.id == id && pending.generation == generation
                    });
                    if matches {
                        asked = state.pending_page.take().is_some_and(|pending| pending.shown);
                    }
                    let accepted = matches
                        && state.current_route == route
                        && state.generation == generation
                        && state.session_generation == session_generation;
                    if !accepted {
                        state.stale_dropped = state.stale_dropped.saturating_add(1);
                    }
                    let changed = accepted && {
                        let owner = request_session
                            .clone()
                            .unwrap_or_else(|| Session::from_cookie_header(""));
                        state.pages.set_owner(&HomeCache::account_key(&owner));
                        if route == Route::Home {
                            state.home_auto_pages = 0;
                        }
                        // A page already up is not swapped by a quiet answer;
                        // the queue follows the player and is.
                        if !asked && route != Route::Queue && state.pages.may_hold(&route) {
                            held = state.pages.hold(&route, &page);
                            false
                        } else {
                            state.pages.refreshed(&route, &page)
                        }
                    };
                    accepted.then_some(changed)
                };
                let Some(changed) = accepted else {
                    return;
                };
                self.notify_artwork_prefetch(&page);
                if let UiLoadedPage::Home(home) = &page
                    && let Some(discover) = self.discover.get()
                {
                    discover.home(home);
                } else if let Some(discover) = self.discover.get() {
                    discover.page(&page);
                }
                if let Some(discover) = self.discover.get() {
                    discover.online(true);
                }
                ytm_log::debug!("page loaded: {route:?}");
                let queue = route == Route::Queue;
                if changed || asked {
                    self.emit(UiEvent::PageLoaded { route: route.clone(), page: page.clone() });
                } else {
                    self.startup_step(warm::Step::Home, StartupStepState::Done);
                }
                // After the page is shown: the write waits for the disk.
                self.save_page_copy(&route, &page, request_session.as_ref());
                if queue {
                    self.resync_queue_page(true);
                }
                // Further pages belong under the answer they follow.
                if route == Route::Home && !held {
                    self.maybe_auto_continue_home();
                }
                self.sidebar_page_shown();
            }
            Err(error) => {
                // A page that fails must not keep the list from being read.
                self.sidebar_page_shown();
                if matches!(error, ApiError::Offline | ApiError::Network(_))
                    && let Some(discover) = self.discover.get()
                {
                    discover.online(false);
                }
                let mut asked = false;
                let accepted = {
                    let mut state = self.lock();
                    if !error.is_cancelled() && state.session_generation == session_generation {
                        Self::note_request_error(&mut state, &error);
                        state.pages.stale(&route);
                    }
                    let matches = state.pending_page.as_ref().is_some_and(|pending| {
                        pending.id == id && pending.generation == generation
                    });
                    if matches {
                        asked = state.pending_page.take().is_some_and(|pending| pending.shown);
                    }
                    let accepted = matches
                        && state.current_route == route
                        && state.generation == generation
                        && state.session_generation == session_generation;
                    if !accepted {
                        state.stale_dropped = state.stale_dropped.saturating_add(1);
                    }
                    accepted
                };
                if !accepted || error.is_cancelled() {
                    return;
                }
                ytm_log::warn!("page failed: {route:?}: {error}");
                if error.requires_sign_in() {
                    self.handle_sign_in_error(&error, Some(session_generation));
                }
                {
                    let state = self.lock();
                    // A different account may have been installed while the failure
                    // was handled (its PageLoading must not be replaced by this error).
                    if state.session_generation != session_generation
                        && matches!(state.account, AccountState::SignedIn(_))
                    {
                        return;
                    }
                    // Stopped: a page that was already there stays.
                    if error.is_stopped()
                        && let Some(page) = self.kept_page(&state, &route)
                    {
                        self.emit(UiEvent::PageLoaded { route, page });
                        return;
                    }
                    if !asked && state.pages.contains_key(&route) {
                        self.startup_step(warm::Step::Home, StartupStepState::Done);
                        return;
                    }
                    self.emit(UiEvent::PageFailed { route, error });
                }
            }
        }
    }

    fn kept_page(&self, state: &ControlState, route: &Route) -> Option<UiLoadedPage> {
        state.pages.get(route).cloned().or_else(|| {
            // The cached Home shown at start-up, read the same way start-up does.
            (*route == Route::Home)
                .then_some(self.home_cache.as_ref())
                .flatten()
                .and_then(|cache| cache.load_for_session(&Session::from_cookie_header("")))
                .map(UiLoadedPage::Home)
        })
    }

    /// Fetches the next Home page ahead while the user is looking at the first
    /// one, bounded and only for the start-up Home load.
    fn maybe_auto_continue_home(self: &Arc<Self>) {
        let next = {
            let mut state = self.lock();
            if state.auto_home
                && state.current_route == Route::Home
                && !state.sign_out_in_progress
                && !state.prefetch_stopped
                && state.pending_more.is_none()
                && state.home_auto_pages < HOME_AUTO_PAGES
                && state.pages.get(&Route::Home).and_then(page_continuation).is_some()
            {
                state.home_auto_pages += 1;
                true
            } else {
                false
            }
        };
        if next {
            self.start_load_more(true);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_load_more(
        self: &Arc<Self>,
        id: u64,
        generation: u64,
        session_generation: u64,
        request_session: Option<Session>,
        route: Route,
        existing: UiLoadedPage,
        result: Result<UiLoadedPage, ApiError>,
        auto: bool,
    ) {
        let (accepted, existing) = {
            let mut state = self.lock();
            let matches = state
                .pending_more
                .as_ref()
                .is_some_and(|pending| pending.id == id && pending.generation == generation);
            if matches {
                state.pending_more = None;
            }
            let ok = matches
                && state.current_route == route
                && state.generation == generation
                && state.session_generation == session_generation;
            if !ok {
                state.stale_dropped = state.stale_dropped.saturating_add(1);
            }
            (ok, existing)
        };
        if !accepted {
            return;
        }
        match result {
            Ok(next) => {
                // What a further queue page adds is also given to the player.
                let further: Vec<QueueEntry> = match &next {
                    UiLoadedPage::Queue(page) => page.up_next.clone(),
                    _ => Vec::new(),
                };
                let _session_gate = self.gate_read();
                match merge_pages(existing, next) {
                    Some(merged) => {
                        let mut state = self.lock();
                        if state.current_route != route
                            || state.generation != generation
                            || state.session_generation != session_generation
                        {
                            state.stale_dropped = state.stale_dropped.saturating_add(1);
                            return;
                        }
                        state.pages.extend(route.clone(), merged.clone());
                        if let UiLoadedPage::Home(home) = &merged
                            && let Some(discover) = self.discover.get()
                        {
                            discover.home_shown(home);
                        }
                        self.save_page_copy(&route, &merged, request_session.as_ref());
                        self.emit(UiEvent::PageLoaded { route: route.clone(), page: merged });
                        let queue = route == Route::Queue;
                        drop(state);
                        if !auto {
                            self.emit(UiEvent::LoadMoreFinished { route: route.clone(), ok: true });
                        }
                        if queue {
                            self.queue_further_songs(&further);
                            self.resync_queue_page(false);
                        } else if route == Route::Home {
                            self.maybe_auto_continue_home();
                        }
                    }
                    None => {
                        if !auto {
                            self.toast(Toast::error("Couldn't add the next page. Try again."));
                            self.emit(UiEvent::LoadMoreFinished { route, ok: false });
                        }
                    }
                }
            }
            Err(error) => {
                if error.is_cancelled() {
                    return;
                }
                if error.requires_sign_in() {
                    self.handle_sign_in_error(&error, Some(session_generation));
                }
                {
                    let state = self.lock();
                    if state.session_generation != session_generation
                        && matches!(state.account, AccountState::SignedIn(_))
                    {
                        return;
                    }
                }
                if auto {
                    ytm_log::debug!("Home continuation ahead could not load: {error}");
                } else {
                    ytm_log::warn!("could not load more: {error}");
                    self.toast(Toast::error(format!(
                        "Couldn't load more. {}",
                        Self::plain_api_error(&error)
                    )));
                    self.emit(UiEvent::LoadMoreFinished { route, ok: false });
                }
            }
        }
    }

    fn handle_sign_in_error(self: &Arc<Self>, error: &ApiError, expected_generation: Option<u64>) {
        match error {
            ApiError::SessionExpired => self.expire_session_at_generation(expected_generation),
            ApiError::NotSignedIn => {
                let can_modify = {
                    let state = self.lock();
                    if let Some(expected) = expected_generation
                        && (state.session_generation != expected || state.sign_out_in_progress)
                    {
                        false
                    } else {
                        true
                    }
                };
                if !can_modify {
                    return;
                }
                if self.has_live_account() {
                    self.expire_session_at_generation(expected_generation);
                } else {
                    let mut state = self.lock();
                    if let Some(expected) = expected_generation
                        && (state.session_generation != expected || state.sign_out_in_progress)
                    {
                        return;
                    }
                    if !matches!(state.account, AccountState::SignedOut | AccountState::Expired) {
                        let route = state.current_route.clone();
                        state.account = AccountState::SignedOut;
                        self.emit(UiEvent::PageLoading { route });
                        self.emit(UiEvent::Account(AccountState::SignedOut));
                    }
                }
            }
            _ => {}
        }
    }

    fn has_live_account(&self) -> bool {
        let state = self.lock();
        state.session.is_some() || matches!(state.account, AccountState::SignedIn(_))
    }

    fn refresh_account(self: &Arc<Self>) {
        let (id, cancel, snapshot, superseded) = {
            let mut state = self.lock();
            let superseded = state.pending_account.take();
            let cancel = Cancellation::new();
            let id = state.next_id;
            state.next_id += 1;
            let session_generation = state.session_generation;
            let snapshot =
                RequestSession { generation: session_generation, session: state.session.clone() };
            state.pending_account = Some(Pending {
                id,
                cancel: cancel.clone(),
                generation: session_generation,
                shown: false,
            });
            (id, cancel, snapshot, superseded)
        };
        if let Some(previous) = superseded {
            previous.cancel.cancel();
        }
        let api = Arc::clone(&self.api);
        let weak = Arc::downgrade(self);
        let runner = Arc::clone(&self.runner);
        runner.spawn(
            "ytm-api-account",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let result = inner
                    .run_account_with_refresh(snapshot.clone(), || block_on(api.account(&cancel)));
                inner.finish_account(id, result);
            }),
        );
    }

    fn finish_account(self: &Arc<Self>, id: u64, result: Result<AccountState, ApiError>) {
        match result {
            Ok(account) => {
                let _session_gate = self.gate_read();
                let mut state = self.lock();
                let matches = state.pending_account.as_ref().is_some_and(|pending| {
                    pending.id == id && pending.generation == state.session_generation
                });
                if !matches {
                    return;
                }
                state.pending_account = None;
                // An account read while there is no session must not erase the
                // recoverable "sign in again" state left by an unverified refresh or
                // import. A different account installed meanwhile wins because its
                // session generation no longer matches the pending request.
                if matches!(account, AccountState::SignedOut)
                    && matches!(state.account, AccountState::Expired)
                    && state.session.is_none()
                {
                    return;
                }
                state.account = account.clone();
                if let AccountState::SignedIn(profile) = &account
                    && let Some(current) = state.session.clone()
                    && current.account() != Some(profile)
                {
                    let updated = current.with_account(profile.clone());
                    state.session = Some(updated.clone());
                    let generation = state.session_generation;
                    self.publish_session(SinkOp::Rotate, Some(updated), generation);
                    // Delivery happens when the state lock drops; not under the gate.
                    drop(_session_gate);
                }
                self.emit(UiEvent::Account(account.clone()));
                if let AccountState::SignedIn(profile) = &account {
                    let checking = state.account_checking;
                    let unconfirmed = stable_account_id(profile).is_none();
                    let context_invalid = state
                        .session
                        .as_ref()
                        .is_some_and(|session| !session.account_context_valid());
                    self.update_account_flags_locked(
                        &mut state,
                        checking,
                        unconfirmed,
                        context_invalid,
                    );
                }
            }
            Err(error) => {
                let expected_generation = {
                    let mut state = self.lock();
                    let matches = state.pending_account.as_ref().is_some_and(|pending| {
                        pending.id == id && pending.generation == state.session_generation
                    });
                    if !matches {
                        return;
                    }
                    state.pending_account = None;
                    state.session_generation
                };
                if error.is_cancelled() {
                    return;
                }
                if error.requires_sign_in() {
                    self.handle_sign_in_error(&error, Some(expected_generation));
                } else {
                    {
                        let state = self.lock();
                        if state.session_generation != expected_generation
                            && matches!(state.account, AccountState::SignedIn(_))
                        {
                            return;
                        }
                    }
                    ytm_log::warn!("could not refresh account: {error}");
                    self.toast(Toast::error(format!(
                        "Couldn't refresh your account. {}",
                        Self::plain_api_error(&error)
                    )));
                }
            }
        }
    }

    /// Clears persisted resume state that belongs to the previous account so it
    /// cannot reappear when a different account signs in on the same machine.
    fn clear_account_scoped_persisted_state(&self) {
        self.forget_saved_playback();
        let dropped = {
            let mut state = self.lock();
            state.tray_released = None;
            state.restored.take()
        };
        if let Some(restored) = dropped {
            self.emit_empty_player(&restored);
        }
    }

    /// The on-disk half; safe to call with the control lock held.
    fn forget_saved_playback(&self) {
        let _ = self.state.update(StateUpdate::new().last_url("").last_track("", ""));
        self.resume.forget_track();
    }

    fn emit_empty_player(&self, restored: &PlayerState) {
        let state = PlayerState {
            volume: restored.volume,
            muted: restored.muted,
            ..PlayerState::default()
        };
        self.emit(UiEvent::PlayerState(Box::new(state)));
        // Showing saved state does not mean the player is running.
        self.emit(UiEvent::PlayerAvailability(PlayerAvailability::Idle));
    }

    fn clear_home_cache_async(self: &Arc<Self>) {
        self.forget_sidebar();
        self.clear_page_copies_async(None);
    }

    fn set_session(self: &Arc<Self>, session: Session) -> u64 {
        self.install_session_from_host(session).0
    }

    fn set_session_rotated(self: &Arc<Self>, session: Session) -> u64 {
        let _session_gate = self.gate_write();
        let (generation, profile, cancel_account, merged) = {
            let mut state = self.lock();
            let merged = state
                .session
                .as_ref()
                .map(|current| merge_session_metadata(current, session.clone()))
                .unwrap_or(session);
            state.session.replace(merged.clone());
            state.session_generation = state.session_generation.saturating_add(1);
            state.session_revision = state.session_revision.saturating_add(1);
            let generation = state.session_generation;
            let profile = merged.account().cloned();
            let cancel_account = state.pending_account.take();
            self.publish_session(SinkOp::Rotate, Some(merged.clone()), generation);
            if let Some(profile) = &profile {
                self.emit(UiEvent::Account(AccountState::SignedIn(profile.clone())));
            }
            // Unlocked first, so the sink is updated outside the gate.
            drop(_session_gate);
            (generation, profile, cancel_account, merged)
        };
        let _ = (profile, merged);
        if let Some(pending) = cancel_account {
            pending.cancel.cancel();
        }
        generation
    }

    fn rotate_if_current(
        self: &Arc<Self>,
        session: Session,
        expected_generation: u64,
    ) -> Option<u64> {
        {
            let state = self.lock();
            if state.session_generation != expected_generation {
                return None;
            }
        }
        Some(self.set_session_rotated(session))
    }

    fn sign_out(self: &Arc<Self>) {
        let next_generation = {
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return;
            }
            state.sign_out_in_progress = true;
            state.context_check_seq = state.context_check_seq.saturating_add(1);
            state.pending_context = None;
            // Cancel background reads before the sign-out waits on the session gate.
            for job in state.prefetching.values() {
                job.cancel.cancel();
            }
            state.session_generation.saturating_add(1)
        };
        let host = Arc::clone(&self.host);
        let weak = Arc::downgrade(self);
        let runner = Arc::clone(&self.runner);
        let stored = self.session_sink.vault().is_some();
        self.withdraw_sign_in_confirmation();
        // Kept whatever happens next, a quit a moment later included.
        if stored {
            self.session_sink.forget_now(next_generation);
        }
        runner.spawn(
            "ytm-host-sign-out",
            Box::new(move || {
                if stored {
                    // Our store holds the sign-in, so no web view is needed to
                    // sign out; clearing one that exists is best effort.
                    if let Some(inner) = weak.upgrade() {
                        inner.finish_sign_out(Ok(()));
                    }
                    if let Err(error) = host.sign_out() {
                        ytm_log::warn!("could not clear the sign-in web view: {error}");
                    }
                    return;
                }
                let result = host.sign_out();
                if let Some(inner) = weak.upgrade() {
                    inner.finish_sign_out(result);
                }
            }),
        );
    }

    fn finish_sign_out(self: &Arc<Self>, result: Result<(), CoreError>) {
        if let Err(error) = result {
            self.lock().sign_out_in_progress = false;
            ytm_log::warn!("host sign-out failed: {error}");
            self.toast(Toast::error("Couldn't sign out. Try again."));
            return;
        }
        let _session_gate = self.gate_write();
        let (shown, cancel_account, cancelled_pages) = {
            let mut state = self.lock();
            state.sign_out_in_progress = false;
            let session = state.session.take();
            state.session_generation = state.session_generation.saturating_add(1);
            state.session_revision = state.session_revision.saturating_add(1);
            let generation = state.session_generation;
            let cancel_account = state.pending_account.take();
            let changed = !matches!(state.account, AccountState::SignedOut);
            state.account = AccountState::SignedOut;
            let cancelled_pages = self.clear_session_scoped_state(&mut state);
            let route = state.current_route.clone();
            let old_flags =
                (state.account_checking, state.account_unconfirmed, state.account_context_invalid);
            state.account_checking = false;
            state.account_unconfirmed = false;
            state.account_context_invalid = false;
            state.pending_context = None;
            // During the start-up check the remembered account is on screen
            // with no session yet.
            let shown = session.is_some() || old_flags.0;
            if changed || shown {
                self.emit(UiEvent::PageLoading { route });
                self.emit(UiEvent::Account(AccountState::SignedOut));
            }
            if old_flags != (false, false, false) {
                self.emit(UiEvent::AccountStatus {
                    checking: false,
                    unconfirmed: false,
                    context_invalid: false,
                });
            }
            if session.is_some() || self.session_sink.vault().is_some() {
                self.publish_session(SinkOp::Set, None, generation);
            }
            (shown, cancel_account, cancelled_pages)
        };
        if let Some(pending) = cancel_account {
            pending.cancel.cancel();
        }
        for pending in cancelled_pages.into_iter().flatten() {
            pending.cancel.cancel();
        }
        drop(_session_gate);
        if shown {
            self.clear_account_scoped_persisted_state();
            self.clear_home_cache_async();
        }
        // A signed-out library/history view is now account-only; no extra event is
        // needed here because the UI branches on Account.
    }

    fn expire_session(self: &Arc<Self>) {
        self.expire_session_at_generation(None);
    }

    fn expire_session_at_generation(self: &Arc<Self>, expected_generation: Option<u64>) {
        {
            let state = self.lock();
            for job in state.prefetching.values() {
                job.cancel.cancel();
            }
        }
        let _session_gate = self.gate_write();
        let (session, cancel_account, already_expired, cancelled_pages) = {
            let mut state = self.lock();
            if let Some(expected) = expected_generation
                && (state.session_generation != expected || state.sign_out_in_progress)
            {
                return;
            }
            let already_expired =
                matches!(state.account, AccountState::Expired) && state.session.is_none();
            state.context_check_seq = state.context_check_seq.saturating_add(1);
            state.pending_context = None;
            let session = state.session.take();
            state.session_generation = state.session_generation.saturating_add(1);
            state.session_revision = state.session_revision.saturating_add(1);
            let generation = state.session_generation;
            let cancel_account = state.pending_account.take();
            state.account = AccountState::Expired;
            self.session_sink.sign_in_expired();
            let cancelled_pages = self.clear_session_scoped_state(&mut state);
            let route = state.current_route.clone();
            let old_flags =
                (state.account_checking, state.account_unconfirmed, state.account_context_invalid);
            state.account_checking = false;
            state.account_unconfirmed = false;
            state.account_context_invalid = false;
            if !already_expired {
                self.emit(UiEvent::PageLoading { route });
                self.emit(UiEvent::Account(AccountState::Expired));
            }
            if old_flags != (false, false, false) {
                self.emit(UiEvent::AccountStatus {
                    checking: false,
                    unconfirmed: false,
                    context_invalid: false,
                });
            }
            if session.is_some() {
                self.publish_session(SinkOp::Set, None, generation);
            }
            (session, cancel_account, already_expired, cancelled_pages)
        };
        if let Some(pending) = cancel_account {
            pending.cancel.cancel();
        }
        for pending in cancelled_pages.into_iter().flatten() {
            pending.cancel.cancel();
        }
        drop(_session_gate);
        if session.is_some() {
            self.clear_account_scoped_persisted_state();
            self.clear_home_cache_async();
        }
        if !already_expired {
            ytm_log::warn!("sign-in expired; sign-in required");
            self.toast(Toast::error("Your sign-in expired. Sign in again."));
        }
    }

    fn set_like(
        self: &Arc<Self>,
        target: LikeTarget,
        state: LikeState,
        previous_like: Option<LikeState>,
    ) {
        let key = like_target_key(&target);
        let video_id = target_video_id(&target);
        let new_status = like_state_to_status(state);
        let previous = video_id.as_ref().and_then(|video_id| {
            let current = self.player_state_with_overrides();
            current
                .track
                .as_ref()
                .filter(|track| track.id == *video_id)
                .map(|track| track.like_status)
        });
        let previous_like = previous_like.or_else(|| previous.map(like_status_to_state));
        if let Some(video_id) = &video_id {
            self.discover_rated_like(video_id, state, previous_like);
        }
        let (id, snapshot, gate) = {
            let mut control = self.lock();
            let id = control.next_write_id;
            control.next_write_id += 1;
            let snapshot = RequestSession {
                generation: control.session_generation,
                session: control.session.clone(),
            };
            let (confirmed_override, confirmed_like) = match control.pending_likes.get(&key) {
                Some(pending) => (pending.confirmed_override, pending.confirmed_like),
                None => (
                    video_id.as_ref().and_then(|id| control.like_overrides.get(id).copied()),
                    previous_like,
                ),
            };
            control
                .pending_likes
                .insert(key.clone(), LikePending { id, confirmed_override, confirmed_like });
            let gate = Arc::clone(control.like_gates.entry(key.clone()).or_default());
            if let Some(video_id) = &video_id {
                control.like_overrides.insert(video_id.clone(), new_status);
            }
            (id, snapshot, gate)
        };
        if let Some(video_id) = &video_id {
            self.lock().pages.rate(video_id, state);
        }
        self.emit(UiEvent::LikeChanged { target: target.clone(), state });
        if video_id.is_some() {
            self.emit_player_state();
        }
        let api = Arc::clone(&self.api);
        let weak = Arc::downgrade(self);
        let runner = Arc::clone(&self.runner);
        let target_for_task = target.clone();
        runner.spawn(
            "ytm-api-like",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let _turn = gate.lock().unwrap_or_else(PoisonError::into_inner);
                // A later click replaced this one while it waited: only the last is sent.
                if inner.session_is_current(snapshot.generation)
                    && inner.lock().pending_likes.get(&key).is_none_or(|pending| pending.id != id)
                {
                    return;
                }
                let cancel = Cancellation::new();
                let result = inner.run_api_with_refresh(snapshot.clone(), true, || {
                    block_on(api.set_like(&target_for_task, state, &cancel))
                });
                if !inner.session_is_current(snapshot.generation) {
                    if result.is_err() {
                        // The pages belong to another account now; only the player
                        // bar still shows the optimistic rating.
                        inner.emit_player_state();
                        inner.write_not_done("Couldn't update your like");
                    }
                    return;
                }
                inner.finish_like(id, snapshot.generation, key, target, video_id, state, result);
            }),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_like(
        self: &Arc<Self>,
        id: u64,
        session_generation: u64,
        key: String,
        target: LikeTarget,
        video_id: Option<String>,
        sent: LikeState,
        result: Result<(), ApiError>,
    ) {
        match result {
            Ok(()) => {
                // Liking a playlist saves it to the library.
                if key.starts_with("playlist:") {
                    self.refresh_sidebar();
                }
                let _session_gate = self.gate_read();
                let emit = {
                    let mut state = self.lock();
                    if state.session_generation != session_generation {
                        return;
                    }
                    let new_status = like_state_to_status(sent);
                    let Some(pending) = state.pending_likes.get_mut(&key) else {
                        return;
                    };
                    if pending.id != id {
                        // A later click is waiting: this is now what it falls back to.
                        pending.confirmed_override = video_id.is_some().then_some(new_status);
                        pending.confirmed_like = Some(sent);
                        return;
                    }
                    state.pending_likes.remove(&key);
                    if let Some(video_id) = video_id {
                        state.like_overrides.insert(video_id, new_status);
                        true
                    } else {
                        false
                    }
                };
                if emit {
                    self.emit_player_state();
                }
            }
            Err(error) => {
                if error.is_cancelled() {
                    return;
                }
                let confirmed_like = {
                    let _session_gate = self.gate_read();
                    let pending = {
                        let mut state = self.lock();
                        if state.session_generation != session_generation
                            || state.pending_likes.get(&key).is_none_or(|p| p.id != id)
                        {
                            return;
                        }
                        let Some(pending) = state.pending_likes.remove(&key) else {
                            return;
                        };
                        if let Some(video_id) = video_id.clone() {
                            match pending.confirmed_override {
                                Some(status) => state.like_overrides.insert(video_id, status),
                                None => state.like_overrides.remove(&video_id),
                            };
                        }
                        pending
                    };
                    if video_id.is_some() {
                        self.emit_player_state();
                    }
                    pending.confirmed_like
                };
                if let Some(state) = confirmed_like {
                    if let Some(video_id) = &video_id {
                        self.lock().pages.rate(video_id, state);
                    }
                    self.emit(UiEvent::LikeChanged { target, state });
                }
                if error.requires_sign_in() {
                    self.handle_sign_in_error(&error, Some(session_generation));
                }
                ytm_log::warn!("could not update like: {error}");
                self.toast(Toast::error(format!(
                    "Couldn't update your like. {}",
                    Self::plain_api_error(&error)
                )));
            }
        }
    }

    fn finish_generic_write(
        self: &Arc<Self>,
        result: Result<(), ApiError>,
        error_context: &'static str,
        success_message: Option<String>,
        generation: u64,
    ) {
        match result {
            Ok(()) => {
                if let Some(message) = success_message {
                    self.toast(Toast::success(message));
                }
            }
            Err(error) => self.write_error(&error, error_context, Some(generation)),
        }
    }

    fn remove_playlist_row_optimistically(
        self: &Arc<Self>,
        playlist_id: &str,
        video_id: &str,
        set_video_id: Option<&str>,
    ) -> Option<RemovedPlaylistRow> {
        let wanted = normalize_playlist_id(playlist_id).to_owned();
        let route = {
            let state = self.lock();
            state
                .pages
                .keys()
                .find(|route| {
                    matches!(route, Route::Playlist { id } if normalize_playlist_id(id) == wanted)
                })
                .cloned()?
        };
        let (updated, row, index) = {
            let mut state = self.lock();
            let UiLoadedPage::Playlist(page) = state.pages.get_mut(&route)? else {
                return None;
            };
            let index = match set_video_id.map(str::trim).filter(|id| !id.is_empty()) {
                Some(set) => page
                    .tracks
                    .iter()
                    .position(|track| track.set_video_id.as_deref() == Some(set))?,
                None => {
                    let mut matches = page
                        .tracks
                        .iter()
                        .enumerate()
                        .filter(|(_, track)| track.video_id == video_id);
                    let (index, _) = matches.next()?;
                    if matches.next().is_some() {
                        return None;
                    }
                    index
                }
            };
            let row = page.tracks.remove(index);
            page.track_count = page.track_count.saturating_sub(1);
            page.duration_secs = page.duration_secs.saturating_sub(row.duration_secs.unwrap_or(0));
            (page.clone(), row, index)
        };
        self.emit(UiEvent::PageLoaded {
            route: route.clone(),
            page: UiLoadedPage::Playlist(updated),
        });
        Some(RemovedPlaylistRow { route, row, index })
    }

    fn restore_removed_playlist_row(&self, removal: &RemovedPlaylistRow) {
        let updated = {
            let mut state = self.lock();
            let Some(UiLoadedPage::Playlist(page)) = state.pages.get_mut(&removal.route) else {
                return;
            };
            let already =
                page.tracks.iter().any(|track| match removal.row.set_video_id.as_deref() {
                    Some(set) => track.set_video_id.as_deref() == Some(set),
                    None => track.video_id == removal.row.video_id,
                });
            if !already {
                let index = removal.index.min(page.tracks.len());
                page.tracks.insert(index, removal.row.clone());
                page.track_count = page.track_count.saturating_add(1);
                page.duration_secs =
                    page.duration_secs.saturating_add(removal.row.duration_secs.unwrap_or(0));
            }
            page.clone()
        };
        self.emit(UiEvent::PageLoaded {
            route: removal.route.clone(),
            page: UiLoadedPage::Playlist(updated),
        });
    }

    fn cached_playlist_count(&self, playlist_id: &str) -> Option<u32> {
        let wanted = normalize_playlist_id(playlist_id);
        let state = self.lock();
        state.pages.iter().find_map(|(route, page)| match (route, page) {
            (Route::Playlist { id }, UiLoadedPage::Playlist(page))
                if normalize_playlist_id(id) == wanted =>
            {
                Some(page.track_count)
            }
            _ => None,
        })
    }

    fn apply_local_playlist_move(&self, playlist_id: &str, edit: &PlaylistEdit) {
        let PlaylistEdit::MoveVideo { set_video_id: Some(set), before_set_video_id, .. } = edit
        else {
            return;
        };
        let wanted = normalize_playlist_id(playlist_id).to_owned();
        let updated = {
            let mut state = self.lock();
            let Some(route) = state.pages.keys().find(|route| {
                matches!(route, Route::Playlist { id } if normalize_playlist_id(id) == wanted)
            }).cloned() else {
                return;
            };
            let Some(UiLoadedPage::Playlist(page)) = state.pages.get_mut(&route) else {
                return;
            };
            let Some(position) =
                page.tracks.iter().position(|track| track.set_video_id.as_deref() == Some(set))
            else {
                return;
            };
            let row = page.tracks.remove(position);
            match before_set_video_id.as_deref() {
                Some(before) => {
                    if let Some(target) = page
                        .tracks
                        .iter()
                        .position(|track| track.set_video_id.as_deref() == Some(before))
                    {
                        page.tracks.insert(target, row);
                    } else {
                        page.tracks.push(row);
                    }
                }
                None => page.tracks.push(row),
            }
            (route, page.clone())
        };
        self.emit(UiEvent::PageLoaded {
            route: updated.0,
            page: UiLoadedPage::Playlist(updated.1),
        });
    }

    fn apply_local_playlist_details(
        &self,
        playlist_id: &str,
        title: Option<&str>,
        description: Option<&str>,
    ) {
        let wanted = normalize_playlist_id(playlist_id).to_owned();
        let updated = {
            let mut state = self.lock();
            let Some(route) = state.pages.keys().find(|route| {
                matches!(route, Route::Playlist { id } if normalize_playlist_id(id) == wanted)
            }).cloned() else {
                return;
            };
            let Some(UiLoadedPage::Playlist(page)) = state.pages.get_mut(&route) else {
                return;
            };
            if let Some(title) = title {
                page.title = title.trim().to_owned();
            }
            if let Some(description) = description {
                page.description = Some(description.to_owned());
            }
            (route, page.clone())
        };
        self.emit(UiEvent::PageLoaded {
            route: updated.0,
            page: UiLoadedPage::Playlist(updated.1),
        });
    }

    fn invalidate_home_after_playlist_edit(&self) {
        {
            let mut state = self.lock();
            state.pages.remove(&Route::Home);
        }
        if let Some(cache) = &self.home_cache {
            let _ = cache.clear();
        }
    }

    fn finish_playlist_edit_success(
        self: &Arc<Self>,
        playlist_id: &str,
        edit: &PlaylistEdit,
        success_message: Option<String>,
    ) {
        match edit {
            PlaylistEdit::RemoveVideo { .. } => {
                let count = self.cached_playlist_count(playlist_id);
                self.update_sidebar_playlist_count(playlist_id, count);
            }
            PlaylistEdit::MoveVideo { .. } => self.apply_local_playlist_move(playlist_id, edit),
            PlaylistEdit::UpdateDetails { title, description, .. } => {
                self.apply_local_playlist_details(
                    playlist_id,
                    title.as_deref(),
                    description.as_deref(),
                );
            }
            PlaylistEdit::AddVideo { .. } => {}
        }
        self.invalidate_home_after_playlist_edit();
        let normalized = normalize_playlist_id(playlist_id).to_owned();
        let mut removed = vec![Route::Playlist { id: playlist_id.to_owned() }];
        for id in [normalized.clone(), format!("VL{normalized}")] {
            let route = Route::Playlist { id };
            if !removed.contains(&route) {
                removed.push(route);
            }
        }
        self.remove_page_copies_async(removed);
        if let Some(message) = success_message {
            self.toast(Toast::success(message));
        }
        self.refresh_sidebar();
    }

    fn playlist_edit_reason(error: &ApiError) -> String {
        match error {
            ApiError::Server { status: 400, message } if message.starts_with("YouTube Music") => {
                message.clone()
            }
            other => Self::plain_api_error(other),
        }
    }

    fn playlist_edit_error(
        self: &Arc<Self>,
        error: &ApiError,
        context: &str,
        generation: Option<u64>,
    ) {
        if error.is_cancelled() {
            return;
        }
        if let Some(generation) = generation
            && !self.session_is_current(generation)
        {
            return;
        }
        if error.requires_sign_in() {
            self.handle_sign_in_error(error, generation);
        }
        ytm_log::warn!("{context} failed: {error}");
        self.toast(Toast::error(format!("{context}. {}", Self::playlist_edit_reason(error))));
    }

    fn playlist_edit_failed_reason(self: &Arc<Self>, reason: &str, context: &str, generation: u64) {
        if !self.session_is_current(generation) {
            return;
        }
        ytm_log::warn!("{context} failed: {reason}");
        self.toast(Toast::error(format!("{context}. {reason}")));
    }

    fn plain_api_error(error: &ApiError) -> String {
        match error {
            ApiError::Offline => "Check your internet connection and try again.".into(),
            ApiError::Network(_) => {
                "Couldn't reach YouTube Music. Check your internet connection and try again.".into()
            }
            ApiError::NotSignedIn => "Sign in to do that.".into(),
            ApiError::SessionExpired => "Your sign-in expired. Sign in again.".into(),
            ApiError::NotFound(_) => "That item isn't available anymore.".into(),
            ApiError::RateLimited { retry_after_secs: Some(secs) } => {
                format!("YouTube Music is busy. Try again in about {secs} seconds.")
            }
            ApiError::RateLimited { retry_after_secs: None } => {
                "YouTube Music is busy. Try again in a moment.".into()
            }
            ApiError::Cancelled => "Cancelled.".into(),
            ApiError::InvalidArgument(_) => "That didn't work. Please try again.".into(),
            ApiError::Parse(_) => {
                "YouTube Music sent something the app couldn't read. Try again.".into()
            }
            ApiError::Unavailable(_) if error.is_stopped() => {
                crate::engine::failure_message("stopped").into()
            }
            ApiError::Unavailable(reason) => {
                if reason.starts_with("Your account")
                    || reason.starts_with("Signed in")
                    || reason.starts_with("We couldn't")
                    || reason.starts_with("Sign in")
                {
                    reason.clone()
                } else {
                    "That isn't available right now.".into()
                }
            }
            ApiError::Server { status, .. } if *status == 429 => {
                "YouTube Music is busy. Try again in a moment.".into()
            }
            ApiError::Server { status, .. } if *status == 401 || *status == 403 => {
                "YouTube Music didn't allow that.".into()
            }
            ApiError::Server { .. } => "YouTube Music had a problem. Try again in a moment.".into(),
        }
    }

    fn write_not_done(self: &Arc<Self>, context: &str) {
        ytm_log::warn!("{context}: account or session changed before the write finished");
        self.toast(Toast::error(format!("{context} — your account changed before that finished.")));
    }

    fn write_error(self: &Arc<Self>, error: &ApiError, context: &str, generation: Option<u64>) {
        if error.is_cancelled() {
            return;
        }
        if let Some(generation) = generation
            && !self.session_is_current(generation)
        {
            return;
        }
        if error.requires_sign_in() {
            self.handle_sign_in_error(error, generation);
        }
        ytm_log::warn!("{context} failed: {error}");
        self.toast(Toast::error(format!("{context}. {}", Self::plain_api_error(error))));
    }

    fn prepare_player_start(&self) -> PlayerStart {
        let host_failed = self.host.host_failed();
        let mut state = self.lock();
        let unavailable = matches!(state.availability, PlayerAvailability::Unavailable { .. });
        if self.backend.is_started() && !state.player_release_pending {
            if host_failed || unavailable {
                state.availability = PlayerAvailability::Starting;
                return PlayerStart::RestartHost;
            }
            state.availability = PlayerAvailability::Running;
            return PlayerStart::None;
        }
        state.availability = PlayerAvailability::Starting;
        PlayerStart::Start
    }

    fn start_budget_allows(&self) -> bool {
        let now = Instant::now();
        let mut state = self.lock();
        let window = self.restart_policy.window;
        state.restart_attempts.retain(|at| now.duration_since(*at) <= window);
        if state.restart_attempts.len() >= self.restart_policy.max_attempts {
            return false;
        }
        state.restart_attempts.push(now);
        true
    }

    fn release_for_tray_hide(self: &Arc<Self>) {
        let state = self.player_state_with_overrides();
        let active = matches!(
            state.track_state,
            ytm_core::VideoState::Playing | ytm_core::VideoState::Buffering
        ) || state.ad_playing;
        if active || !self.backend.is_started() {
            return;
        }
        {
            let mut guard = self.lock();
            if guard.player_release_pending {
                return;
            }
            guard.player_release_pending = true;
        }
        if let Some(track) = state.track.as_ref() {
            self.lock().tray_released =
                Some((track.id.clone(), state.playlist_id.clone(), state.video_progress));
        }
        self.queue_player_job(PlayerJob::ReleaseIdle);
    }

    /// Removes everything after the current song without touching playback.
    fn clear_queue(self: &Arc<Self>) {
        let now = Instant::now();
        let player = self.unrated_player_state();
        let tail = queue_tail_items(&player);
        let (items, entries, updated_page, cancelled_more, restored_changed) = {
            let mut state = self.lock();
            let page_entries = match state.pages.get(&Route::Queue) {
                Some(UiLoadedPage::Queue(page)) => page.up_next.clone(),
                _ => Vec::new(),
            };
            let (items, entries) = merge_queue_snapshot(tail, page_entries);
            let cancelled_more = state.pending_more.take();
            if let Some(pending) = &cancelled_more {
                pending.cancel.cancel();
                state.cancelled_requests = state.cancelled_requests.saturating_add(1);
                state.stale_dropped = state.stale_dropped.saturating_add(1);
            }
            let mut updated_page = None;
            if let Some(UiLoadedPage::Queue(page)) = state.pages.get_mut(&Route::Queue) {
                page.up_next.clear();
                page.recommendations.clear();
                page.continuation = None;
                page.album_versions.clear();
                updated_page = Some(page.clone());
            }
            if !items.is_empty() || !entries.is_empty() {
                state.queue_undo = Some(ClearedQueueUndo {
                    items: items.clone(),
                    entries: entries.clone(),
                    expires_at: now + UNDO_LIFETIME,
                });
            } else {
                state.queue_undo = None;
            }
            let mut restored_changed = None;
            if !self.backend.is_started()
                && let Some(restored) = state.restored.as_mut()
                && restored.track.is_some()
                && let Some(queue) = restored.queue.as_mut()
            {
                truncate_queue(queue);
                restored_changed = Some((restored.clone(), state.offered));
            }
            (items, entries, updated_page, cancelled_more.is_some(), restored_changed)
        };
        let had_undo = !items.is_empty() || !entries.is_empty();
        if let Some(page) = updated_page {
            self.emit(UiEvent::PageLoaded { route: Route::Queue, page: UiLoadedPage::Queue(page) });
        }
        if cancelled_more {
            self.emit(UiEvent::LoadMoreFinished { route: Route::Queue, ok: false });
        }
        if let Some((changed, offered)) = restored_changed {
            if !offered {
                self.resume.observe(&changed);
            }
            self.emit(UiEvent::PlayerState(Box::new(changed)));
        } else if self.backend.is_started() {
            self.execute_commands(vec![Command::ClearQueue]);
        }
        if let Some(discover) = self.discover.get() {
            discover.queue_cleared();
        }
        if had_undo {
            self.toast(
                Toast::success("Queue cleared")
                    .with_action(ytm_ui::ToastAction::UndoClearQueue)
                    .lasting(UNDO_LIFETIME),
            );
        }
    }

    fn undo_clear_queue(self: &Arc<Self>) {
        let now = Instant::now();
        let undo = {
            let mut state = self.lock();
            state.queue_undo.take().filter(|undo| undo.expires_at > now)
        };
        let Some(undo) = undo else { return };
        let player = self.unrated_player_state();
        let current_id = player.track.as_ref().map(|track| track.id.clone());
        let items: Vec<QueueItem> = undo
            .items
            .into_iter()
            .filter(|item| Some(&item.video_id) != current_id.as_ref())
            .collect();
        let entries: Vec<QueueEntry> = undo
            .entries
            .into_iter()
            .filter(|entry| Some(&entry.track.video_id) != current_id.as_ref())
            .collect();
        let updated_page = {
            let mut state = self.lock();
            match state.pages.get_mut(&Route::Queue) {
                Some(UiLoadedPage::Queue(page)) => {
                    page.up_next.extend(entries);
                    Some(page.clone())
                }
                _ => None,
            }
        };
        if let Some(page) = updated_page {
            self.emit(UiEvent::PageLoaded { route: Route::Queue, page: UiLoadedPage::Queue(page) });
        }
        if !items.is_empty() {
            let command = Command::QueueRestore { items, index: None };
            if self.backend.is_started() {
                self.execute_commands(vec![command]);
            } else {
                let _ = self.edit_saved_queue(&command);
            }
        }
    }

    /// The player's index of queue page row `row`: `None` without a queue page
    /// or a player queue (the row number is then the player's own), and
    /// `Some(None)` for a row the player does not hold.
    fn page_row_in_player(&self, queue: &Queue, row: usize) -> Option<Option<usize>> {
        let ids: Vec<&str> = queue
            .items
            .iter()
            .chain(queue.automix_items.iter())
            .map(|item| item.video_id.as_str())
            .collect();
        if ids.is_empty() {
            return None;
        }
        let state = self.lock();
        let Some(UiLoadedPage::Queue(page)) = state.pages.get(&Route::Queue) else { return None };
        let rows: Vec<&str> =
            page.up_next.iter().map(|entry| entry.track.video_id.as_str()).collect();
        Some(player_queue_index(&rows, row, &ids, queue.selected_item_index))
    }

    fn edit_queue_with(self: &Arc<Self>, command: Command) {
        if self.backend.is_started() || !self.edit_saved_queue(&command) {
            self.execute_commands(vec![command]);
        }
    }

    /// Removes a row of the queue page.
    fn queue_remove(self: &Arc<Self>, row: usize) {
        let queue = self.unrated_player_state().queue.unwrap_or_default();
        match self.page_row_in_player(&queue, row) {
            Some(Some(index)) => self.edit_queue_with(Command::QueueRemove(index)),
            None => self.edit_queue_with(Command::QueueRemove(row)),
            // Only the page has it.
            Some(None) => self.edit_queue_page(|rows| {
                if row < rows.len() {
                    rows.remove(row);
                }
            }),
        }
    }

    /// Moves a row of the queue page. The page follows the player's queue once
    /// that has changed (see [`Self::sync_queue_page`]).
    fn queue_move(self: &Arc<Self>, from_row: usize, to_row: usize) {
        if from_row == to_row {
            return;
        }
        let queue = self.unrated_player_state().queue.unwrap_or_default();
        let last = queue.items.len().saturating_sub(1);
        let Some(from) = self.page_row_in_player(&queue, from_row) else {
            self.edit_queue_with(Command::QueueMove { from_index: from_row, to_index: to_row });
            return;
        };
        let to = self.page_row_in_player(&queue, to_row).flatten();
        match (from, to) {
            (Some(from), _) if from > last => {
                self.toast(Toast::error("That song can't be moved."));
                return;
            }
            (Some(from), to) => {
                let to = to.unwrap_or(last).min(last);
                if from != to {
                    self.edit_queue_with(Command::QueueMove { from_index: from, to_index: to });
                }
            }
            // A row only the page has, dropped among the player's songs.
            (None, Some(to)) => {
                let item = match self.lock().pages.get(&Route::Queue) {
                    Some(UiLoadedPage::Queue(page)) => {
                        page.up_next.get(from_row).map(queue_entry_to_item)
                    }
                    _ => None,
                };
                let Some(item) = item else { return };
                self.edit_queue_with(Command::QueueRestore {
                    items: vec![item],
                    index: Some(to.min(queue.items.len())),
                });
            }
            (None, None) => self.edit_queue_page(|rows| {
                if from_row < rows.len() && to_row < rows.len() {
                    let entry = rows.remove(from_row);
                    rows.insert(to_row, entry);
                }
            }),
        }
        if let Some(discover) = self.discover.get() {
            discover.queue_edited();
        }
    }

    /// Changes the rows of the queue page alone and shows them.
    fn edit_queue_page(&self, edit: impl FnOnce(&mut Vec<QueueEntry>)) {
        let page = match self.lock().pages.get_mut(&Route::Queue) {
            Some(UiLoadedPage::Queue(page)) => {
                edit(&mut page.up_next);
                Some(page.clone())
            }
            _ => None,
        };
        if let Some(page) = page {
            self.emit(UiEvent::PageLoaded { route: Route::Queue, page: UiLoadedPage::Queue(page) });
        }
    }

    /// Lists the queue page in the order the player will play: its songs after
    /// the current one, then any page rows it has never held (a further page).
    fn sync_queue_page(&self, player: &PlayerState) {
        self.order_queue_page(player, false);
    }

    /// Copies the playlist page's separate recommended-songs shelf onto the
    /// queue page as suggestions under its "Up next" separator. They stay out
    /// of `up_next`, so they are not counted, removed, moved or played as queue
    /// entries. Songs already queued are left out.
    fn attach_playlist_recommendations(&self, page: &mut QueuePage, playlist_id: &str) {
        let normalized = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        let recommended = {
            let state = self.lock();
            [normalized.to_owned(), playlist_id.to_owned()].into_iter().find_map(|id| {
                match state.pages.get(&Route::Playlist { id }) {
                    Some(UiLoadedPage::Playlist(playlist)) => {
                        Some(playlist.recommendations.clone())
                    }
                    _ => None,
                }
            })
        };
        let Some(recommended) = recommended else { return };
        let queued: HashSet<&str> = page
            .current
            .iter()
            .map(|track| track.video_id.as_str())
            .chain(page.up_next.iter().map(|entry| entry.track.video_id.as_str()))
            .collect();
        let mut seen = HashSet::new();
        page.recommendations = recommended
            .into_iter()
            .filter(|track| {
                !queued.contains(track.video_id.as_str()) && seen.insert(track.video_id.clone())
            })
            .collect();
    }

    /// Makes the queue page show what the player holds: the playing song in the
    /// card and the songs after it, in the order they will play. `fresh`: the
    /// page was just fetched.
    fn order_queue_page(&self, player: &PlayerState, fresh: bool) {
        let Some(queue) = player.queue.as_ref().filter(|queue| !queue.items.is_empty()) else {
            return;
        };
        let held: Vec<String> = queue
            .items
            .iter()
            .chain(queue.automix_items.iter())
            .map(|item| item.video_id.clone())
            .collect();
        let tail = queue_tail_items(player);
        // The list of the song just chosen may still be on its way to the
        // player; until then the fetched rows stand in for it.
        let waiting = tail.is_empty()
            && queue.items.len() == 1
            && player.track_state == VideoState::Buffering;
        let automatic = self.discover.get().map(|d| d.auto_ids()).unwrap_or_default();
        let page = {
            let mut state = self.lock();
            let seen = (queue.selected_item_index, held);
            let moved = state.queue_seen.as_ref() != Some(&seen);
            let drift = state.queue_drift.take();
            let stale = match state.pages.get(&Route::Queue) {
                Some(UiLoadedPage::Queue(page)) => Some((
                    player.track.as_ref().is_some_and(|track| {
                        page.current.as_ref().is_none_or(|current| current.video_id != track.id)
                    }),
                    !waiting
                        && (page.up_next.len() < tail.len()
                            || page
                                .up_next
                                .iter()
                                .zip(&tail)
                                .any(|(entry, item)| entry.track.video_id != item.video_id)),
                    page.up_next.len(),
                )),
                _ => None,
            };
            let Some((card_stale, rows_stale, shown)) = stale else {
                state.queue_seen = Some(seen);
                return;
            };
            if !moved && !fresh && !card_stale && !rows_stale {
                return;
            }
            // An edit may be on its way to the player, so only a difference
            // that lasts is one.
            if !moved && !fresh && !card_stale {
                let since = drift.unwrap_or_else(Instant::now);
                if since.elapsed() < QUEUE_DRIFT_LIMIT {
                    state.queue_drift = Some(since);
                    return;
                }
                ytm_log::warn!(
                    "queue view differed from the player, resynced: rows={shown} expected={}",
                    tail.len()
                );
            }
            let known_ids = state.queue_seen.replace(seen.clone()).map(|(_, ids)| ids);
            let Some(UiLoadedPage::Queue(page)) = state.pages.get_mut(&Route::Queue) else {
                return;
            };
            let before = page.clone();
            if !waiting {
                let mut rows = std::mem::take(&mut page.up_next);
                page.up_next = tail
                    .iter()
                    .map(|item| {
                        let mut entry = match rows
                            .iter()
                            .position(|entry| entry.track.video_id == item.video_id)
                        {
                            Some(at) => rows.remove(at),
                            None => queue_item_to_entry(item),
                        };
                        entry.selected = false;
                        entry
                    })
                    .collect();
                // Further songs on their way to the player stay until it has them.
                if !fresh {
                    rows.retain(|entry| {
                        let id = &entry.track.video_id;
                        !seen.1.contains(id)
                            && !known_ids.as_ref().is_some_and(|ids| ids.contains(id))
                    });
                    page.up_next.extend(rows);
                }
            }
            for entry in &mut page.up_next {
                if automatic.contains(&entry.track.video_id) {
                    entry.source = Some(ytm_api::AUTOPLAY_SOURCE.to_owned());
                }
            }
            if card_stale && let Some(track) = player.track.as_ref() {
                let known = before
                    .up_next
                    .iter()
                    .map(|entry| &entry.track)
                    .chain(&before.recommendations)
                    .find(|known| known.video_id == track.id)
                    .cloned();
                page.current = Some(known.unwrap_or_else(|| {
                    let mut item = QueueItem::new(track.id.clone(), track.title.clone());
                    item.author = track.author.clone();
                    item.duration = track.duration_seconds;
                    item.thumbnails = track.thumbnails.clone();
                    queue_item_to_entry(&item).track
                }));
            }
            page.recommendations.retain(|track| !seen.1.contains(&track.video_id));
            (*page != before).then(|| page.clone())
        };
        if let Some(page) = page {
            self.emit(UiEvent::PageLoaded { route: Route::Queue, page: UiLoadedPage::Queue(page) });
        }
    }

    /// Plays row `row` of the queue page: a song after the current one, or one
    /// of the recommendations below them (which first joins the queue, with
    /// those before it). False when the player has no queue to do it in.
    fn play_queue_row(self: &Arc<Self>, video_id: &str, row: usize) -> bool {
        let Some(queue) = self.unrated_player_state().queue.filter(|q| !q.items.is_empty()) else {
            return false;
        };
        let (rows, recommended) = match self.lock().pages.get(&Route::Queue) {
            Some(UiLoadedPage::Queue(page)) => (page.up_next.len(), page.recommendations.clone()),
            _ => return false,
        };
        let mut commands = self.episode_commands(video_id);
        if row < rows {
            let Some(Some(index)) = self.page_row_in_player(&queue, row) else {
                ytm_log::warn!("queue view differed from the player, resynced: row={row}");
                self.resync_queue_page(false);
                return false;
            };
            commands.push(Command::PlayQueueIndex(index));
        } else {
            let Some(at) = recommended.iter().position(|track| track.video_id == video_id) else {
                return false;
            };
            // At a fixed place: a radio page arriving meanwhile goes behind
            // them and the index below still names the clicked song.
            commands.push(Command::QueueRestore {
                items: recommended[..=at].iter().map(recommended_item).collect(),
                index: Some(queue.items.len()),
            });
            commands.push(Command::PlayQueueIndex(queue.items.len() + at));
        }
        commands.push(Command::Play);
        self.execute_commands(commands);
        true
    }

    /// The queue ran out: the first recommendation shown below it plays next.
    fn play_first_recommendation(self: &Arc<Self>) -> bool {
        let on = |key: &str| self.store.get_bool(key).unwrap_or(true);
        if !on(crate::discover::AUTOPLAY_KEY) || !on(crate::discover::LEARN_KEY) {
            return false;
        }
        let first = match self.lock().pages.get(&Route::Queue) {
            Some(UiLoadedPage::Queue(page)) if page.up_next.is_empty() => {
                page.recommendations.first().map(|track| track.video_id.clone())
            }
            _ => None,
        };
        first.is_some_and(|video_id| self.play_queue_row(&video_id, 0))
    }

    /// Appends the songs of a further queue page to the player's queue, so that
    /// what the page lists is what plays. Songs it holds already stay as they are.
    fn queue_further_songs(self: &Arc<Self>, further: &[QueueEntry]) {
        let player = self.unrated_player_state();
        let Some(queue) = player.queue.as_ref().filter(|queue| !queue.items.is_empty()) else {
            return;
        };
        let mut held: HashSet<&str> = queue
            .items
            .iter()
            .chain(&queue.automix_items)
            .map(|item| item.video_id.as_str())
            .collect();
        let items: Vec<QueueItem> = further
            .iter()
            .filter(|entry| held.insert(entry.track.video_id.as_str()))
            .map(queue_entry_to_item)
            .collect();
        if items.is_empty() {
            return;
        }
        let command = Command::QueueRestore { items, index: None };
        if self.backend.is_started() {
            self.execute_commands(vec![command]);
        } else {
            let _ = self.edit_saved_queue(&command);
        }
    }

    /// Syncs the queue page after it was fetched or extended.
    fn resync_queue_page(&self, fresh: bool) {
        self.lock().queue_seen = None;
        let player = self.unrated_player_state();
        self.order_queue_page(&player, fresh);
    }

    /// Inserts a song right after the current one, or moves its queue row entry.
    fn play_next(self: &Arc<Self>, video_id: String, queue_index: Option<usize>) {
        if video_id.trim().is_empty() {
            self.toast(Toast::error("That track can't be played."));
            return;
        }
        let player = self.unrated_player_state();
        if player.track.is_none() {
            self.execute_commands(vec![
                Command::Navigate(NavigateTarget::video(video_id)),
                Command::Play,
            ]);
            self.toast(Toast::success("Playing next"));
            return;
        }
        let queue = player.queue.clone().unwrap_or_default();
        let current_index = queue.selected_item_index;
        let insert_at =
            if queue.items.is_empty() { 0 } else { (current_index + 1).min(queue.items.len()) };
        let mut command = None;
        if let Some(ui_index) = queue_index {
            let candidate = current_index.saturating_add(1).saturating_add(ui_index);
            let source = if queue.items.get(candidate).is_some_and(|item| item.video_id == video_id)
            {
                Some(candidate)
            } else {
                queue
                    .items
                    .iter()
                    .enumerate()
                    .skip(current_index.saturating_add(1))
                    .find(|(_, item)| item.video_id == video_id)
                    .map(|(index, _)| index)
            };
            if let Some(from_index) = source {
                let to_index = if queue.items.is_empty() {
                    0
                } else {
                    (current_index + 1).min(queue.items.len() - 1)
                };
                if from_index != to_index {
                    command = Some(Command::QueueMove { from_index, to_index });
                }
            } else {
                command = Some(Command::QueueAdd(QueueAddRequest {
                    video_id: video_id.clone(),
                    playlist_id: None,
                    index: Some(insert_at),
                }));
            }
        } else {
            command = Some(Command::QueueAdd(QueueAddRequest {
                video_id: video_id.clone(),
                playlist_id: None,
                index: Some(insert_at),
            }));
        }
        if let Some(command) = command
            && (self.backend.is_started() || !self.edit_saved_queue(&command))
        {
            self.execute_commands(vec![command]);
        }
        if let Some(discover) = self.discover.get() {
            discover.queue_edited();
        }
        self.toast(Toast::success("Playing next"));
    }

    fn not_interested_removed(
        &self,
        video_id: &str,
        index: usize,
        item: QueueItem,
        queue_index: Option<usize>,
    ) {
        let now = Instant::now();
        let updated_page = {
            let mut state = self.lock();
            let mut page_index = None;
            let mut entry = None;
            if let Some(UiLoadedPage::Queue(page)) = state.pages.get_mut(&Route::Queue) {
                let found = queue_index
                    .filter(|index| {
                        *index < page.up_next.len()
                            && page.up_next[*index].track.video_id == video_id
                    })
                    .or_else(|| {
                        page.up_next.iter().position(|entry| entry.track.video_id == video_id)
                    });
                if let Some(index) = found {
                    page_index = Some(index);
                    entry = Some(page.up_next.remove(index));
                }
            }
            let entry = entry.unwrap_or_else(|| queue_item_to_entry(&item));
            state.skipped_undo = None;
            state.not_interested_undo = Some(NotInterestedUndo {
                video_id: video_id.to_owned(),
                index,
                item,
                entry,
                page_index,
                expires_at: now + UNDO_LIFETIME,
            });
            match state.pages.get(&Route::Queue) {
                Some(UiLoadedPage::Queue(page)) => Some(page.clone()),
                _ => None,
            }
        };
        if let Some(page) = updated_page {
            self.emit(UiEvent::PageLoaded { route: Route::Queue, page: UiLoadedPage::Queue(page) });
        }
        self.toast(
            Toast::info("Removed from queue. You'll get fewer like this.")
                .with_action(ytm_ui::ToastAction::UndoNotInterested)
                .lasting(UNDO_LIFETIME),
        );
    }

    /// "Not interested" on the playing song: the next one starts, with the
    /// player's own short fade. With nothing to go to, playback stops.
    fn skip_not_interested(self: &Arc<Self>, video_id: &str) {
        let state = self.backend.state();
        if state.track.as_ref().is_none_or(|track| track.id != video_id) {
            return;
        }
        {
            let mut control = self.lock();
            control.not_interested_undo = None;
            control.skipped_undo = Some((video_id.to_owned(), Instant::now() + UNDO_LIFETIME));
        }
        // Repeating a queue of this one song would start it again.
        let only_this = state.queue.as_ref().is_some_and(|queue| {
            queue.repeat_mode == ytm_core::RepeatMode::All
                && queue.items.len() <= 1
                && queue.automix_items.is_empty()
        });
        self.execute_commands(vec![if only_this { Command::Pause } else { Command::Next }]);
        self.toast(
            Toast::info("Skipped. You'll get fewer like this.")
                .with_action(ytm_ui::ToastAction::UndoNotInterested)
                .lasting(UNDO_LIFETIME),
        );
    }

    fn undo_not_interested(self: &Arc<Self>) {
        self.lock().pages.mark_stale();
        let now = Instant::now();
        // After a skip only the mark is cleared: no jumping back.
        let skipped = self.lock().skipped_undo.take().filter(|(_, until)| *until > now);
        if let Some((video_id, _)) = skipped {
            if let Some(discover) = self.discover.get() {
                discover.set_not_interested(video_id, false, None);
            }
            return;
        }
        let undo = {
            let mut state = self.lock();
            state.not_interested_undo.take().filter(|undo| undo.expires_at > now)
        };
        let Some(undo) = undo else { return };
        if let Some(discover) = self.discover.get() {
            discover.set_not_interested(undo.video_id.clone(), false, None);
        }
        let player = self.unrated_player_state();
        let selected = player.queue.as_ref().map(|queue| queue.selected_item_index).unwrap_or(0);
        let len = player.queue.as_ref().map(|queue| queue.items.len()).unwrap_or(0);
        let target_index = if player.track.is_some() {
            undo.index.max(selected.saturating_add(1)).min(len)
        } else {
            undo.index.min(len)
        };
        let updated_page = {
            let mut state = self.lock();
            match state.pages.get_mut(&Route::Queue) {
                Some(UiLoadedPage::Queue(page)) => {
                    let at = undo.page_index.unwrap_or(page.up_next.len()).min(page.up_next.len());
                    page.up_next.insert(at, undo.entry);
                    Some(page.clone())
                }
                _ => None,
            }
        };
        if let Some(page) = updated_page {
            self.emit(UiEvent::PageLoaded { route: Route::Queue, page: UiLoadedPage::Queue(page) });
        }
        let command = Command::QueueRestore { items: vec![undo.item], index: Some(target_index) };
        if self.backend.is_started() {
            self.execute_commands(vec![command]);
        } else {
            let _ = self.edit_saved_queue(&command);
        }
        if let Some(discover) = self.discover.get() {
            discover.queue_edited();
        }
    }

    /// Handles `toggleLike`/`toggleDislike` through the verified native API
    /// instead of the player webview. Returns `false` for commands that are not
    /// account-mutating so they keep using the player backend.
    fn handle_account_command(self: &Arc<Self>, command: Command) -> bool {
        let (desired, target) = match &command {
            Command::ToggleLike => (LikeState::Liked, LikeState::Indifferent),
            Command::ToggleDislike => (LikeState::Disliked, LikeState::Indifferent),
            _ => return false,
        };
        let state = self.player_state_with_overrides();
        let Some(track) = state.track else {
            return true;
        };
        if track.id.trim().is_empty() {
            return true;
        }
        let next = if matches!(
            (&command, track.like_status),
            (Command::ToggleLike, LikeStatus::Like) | (Command::ToggleDislike, LikeStatus::Dislike)
        ) {
            target
        } else {
            desired
        };
        let previous = Some(like_status_to_state(track.like_status));
        self.set_like(LikeTarget::track(track.id), next, previous);
        true
    }

    fn execute_commands(self: &Arc<Self>, mut commands: Vec<Command>) {
        ytm_log::debug!("player commands: {commands:?}");
        self.discover_user_commands(&mut commands);
        if commands.iter().any(crate::engine::starts_playback) {
            self.recheck_account_on_play();
        }
        let mut player_commands = Vec::with_capacity(commands.len());
        for command in commands.drain(..) {
            match command {
                Command::ToggleLike | Command::ToggleDislike => {
                    if !player_commands.is_empty() {
                        self.queue_player_commands(std::mem::take(&mut player_commands));
                    }
                    let _ = self.handle_account_command(command);
                }
                other => player_commands.push(other),
            }
        }
        if player_commands.is_empty() {
            return;
        }
        self.queue_player_commands(player_commands);
    }

    /// Replaces the queue with `snapshot` and plays it. A restored queue asks
    /// YouTube for no radio around it.
    fn load_queue(self: &Arc<Self>, snapshot: PlayerState) {
        self.recheck_account_on_play();
        self.lock().tray_released = None;
        let start = self.prepare_player_start();
        if start != PlayerStart::None {
            self.emit(UiEvent::PlayerAvailability(PlayerAvailability::Starting));
        }
        let restore = Some(Box::new(snapshot));
        self.queue_player_job(PlayerJob::Commands { commands: Vec::new(), start, restore });
    }

    fn queue_player_commands(self: &Arc<Self>, mut commands: Vec<Command>) {
        if self.adjust_restored_volume(&commands) && !self.backend.is_started() {
            return;
        }
        let (released, release_pending, restored) = {
            let mut state = self.lock();
            let restored = state.restored.clone();
            (state.tray_released.take(), state.player_release_pending, restored)
        };
        let mut restore = None;
        if let Some((video_id, playlist_id, position)) = released
            && (release_pending || restored.is_some() || !self.backend.is_started())
            && !commands.iter().any(|command| matches!(command, Command::Navigate(_)))
        {
            // Loading the track starts it, so a toggle would pause it again.
            for command in &mut commands {
                if matches!(command, Command::PlayPause) {
                    *command = Command::Play;
                }
            }
            let has_queue = |state: &&PlayerState| {
                state.queue.as_ref().is_some_and(|queue| !queue.items.is_empty())
                    && state.track.as_ref().is_some_and(|track| track.id == video_id)
            };
            if let Some(saved) = restored.as_ref().filter(has_queue) {
                let mut snapshot = saved.clone();
                if commands.contains(&Command::Play) {
                    snapshot.track_state = ytm_core::VideoState::Playing;
                }
                restore = Some(Box::new(snapshot));
            } else {
                commands.insert(
                    0,
                    Command::Navigate(NavigateTarget { video_id, playlist_id, as_video: false }),
                );
                if position > 0.0 {
                    commands.insert(1, Command::SeekTo(position));
                }
            }
        }
        // Nothing has reported yet: give the engine the saved volume with the load.
        if let Some((volume, muted)) = restored.map(|r| (r.volume, r.muted))
            && commands.iter().any(|command| matches!(command, Command::Navigate(_)))
        {
            if muted {
                commands.insert(0, Command::Mute);
            }
            commands.insert(0, Command::SetVolume(volume));
        }
        let start = self.prepare_player_start();
        if start != PlayerStart::None {
            self.emit(UiEvent::PlayerAvailability(PlayerAvailability::Starting));
        }
        self.queue_player_job(PlayerJob::Commands { commands, start, restore });
    }

    /// Applies volume commands to the restored state without starting the host.
    fn adjust_restored_volume(&self, commands: &[Command]) -> bool {
        let volume_only = |command: &Command| {
            matches!(
                command,
                Command::SetVolume(_)
                    | Command::VolumeUp
                    | Command::VolumeDown
                    | Command::Mute
                    | Command::Unmute
                    | Command::ToggleMute
            )
        };
        if !commands.iter().all(volume_only) {
            return false;
        }
        let state = {
            let mut control = self.lock();
            if control.availability != PlayerAvailability::Idle {
                return false;
            }
            let Some(restored) = control.restored.as_mut() else {
                return false;
            };
            for command in commands {
                match command {
                    Command::SetVolume(volume) => restored.volume = (*volume).min(100),
                    Command::VolumeUp => {
                        restored.volume = Command::step_volume(restored.volume, true);
                    }
                    Command::VolumeDown => {
                        restored.volume = Command::step_volume(restored.volume, false);
                    }
                    Command::Mute => restored.muted = true,
                    Command::Unmute => restored.muted = false,
                    Command::ToggleMute => restored.muted = !restored.muted,
                    _ => {}
                }
            }
            restored.clone()
        };
        self.resume.set_volume(state.volume, state.muted);
        self.emit(UiEvent::PlayerState(Box::new(state)));
        self.emit(UiEvent::PlayerAvailability(self.player_availability()));
        true
    }

    /// Shows the saved volume and, with "Bring back my last song", the saved
    /// track. Never starts the player host.
    fn restore_player_view(&self) {
        if self.backend.is_started() || self.lock().restored.is_some() {
            return;
        }
        let setting = |key: &str| self.store.get_bool(key).unwrap_or(true);
        let restored =
            self.resume.player_state(after_update() || setting("playback.continueWhereYouLeftOff"));
        {
            let mut state = self.lock();
            if state.availability != PlayerAvailability::Idle {
                return;
            }
            if let Some(track) = restored.track.as_ref()
                && setting("playback.continueWhereYouLeftOffPaused")
            {
                state.tray_released =
                    Some((track.id.clone(), restored.playlist_id.clone(), restored.video_progress));
            }
            state.restored = Some(restored.clone());
            state.offered = false;
        }
        self.emit(UiEvent::PlayerState(Box::new(restored)));
        self.emit(UiEvent::PlayerAvailability(PlayerAvailability::Idle));
    }

    fn resume_playback(self: &Arc<Self>) -> bool {
        self.restore_player_view();
        let continue_where = after_update()
            || self.store.get_bool("playback.continueWhereYouLeftOff").unwrap_or(true);
        if !continue_where {
            return false;
        }
        let paused = self.store.get_bool("playback.continueWhereYouLeftOffPaused").unwrap_or(true);
        let saved = self.resume.player_state(true);
        let (video_id, playlist_id, position) = match saved.track {
            // Paused: the saved track is already on screen; Play loads it.
            Some(_) if paused => return true,
            // Playing with a saved queue: the same path as Play on the restored
            // track, so the queue goes to the engine with it.
            Some(track) if saved.queue.as_ref().is_some_and(|queue| !queue.items.is_empty()) => {
                self.lock().tray_released =
                    Some((track.id, saved.playlist_id, saved.video_progress));
                self.execute_commands(vec![Command::Play]);
                return true;
            }
            Some(track) => (track.id, saved.playlist_id.unwrap_or_default(), saved.video_progress),
            // Saved by an older version: only the ids exist.
            None => match self.state.resume_track(true) {
                Some((video_id, playlist_id)) => (video_id, playlist_id, 0.0),
                None => return false,
            },
        };
        if video_id.trim().is_empty() {
            return false;
        }
        let target = NavigateTarget {
            video_id,
            playlist_id: if playlist_id.trim().is_empty() { None } else { Some(playlist_id) },
            as_video: false,
        };
        let mut commands = vec![Command::Navigate(target)];
        if position > 0.0 {
            commands.push(Command::SeekTo(position));
        }
        if !paused {
            commands.push(Command::Play);
        }
        self.execute_commands(commands);
        true
    }
}

fn normalize_playlist_id(id: &str) -> &str {
    id.strip_prefix("VL").unwrap_or(id)
}

fn missing_set_id(value: &Option<String>) -> bool {
    value.as_deref().map(str::trim).filter(|id| !id.is_empty()).is_none()
}

fn playlist_edit_needs_set_ids(edit: &PlaylistEdit) -> bool {
    match edit {
        PlaylistEdit::RemoveVideo { set_video_id, .. } => missing_set_id(set_video_id),
        PlaylistEdit::MoveVideo { before_video_id, set_video_id, before_set_video_id, .. } => {
            missing_set_id(set_video_id)
                || (before_video_id.is_some() && missing_set_id(before_set_video_id))
        }
        _ => false,
    }
}

fn find_unique_playlist_set_id(
    page: &ytm_api::PlaylistPage,
    video_id: &str,
) -> Result<String, String> {
    let mut matches = page.tracks.iter().filter(|track| track.video_id == video_id);
    let Some(track) = matches.next() else {
        return Err("YouTube Music didn't list this song in the playlist anymore.".to_owned());
    };
    if matches.next().is_some() {
        return Err("YouTube Music didn't identify which copy of this song to edit.".to_owned());
    }
    track
        .set_video_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "YouTube Music didn't identify this playlist entry.".to_owned())
}

fn resolve_playlist_edit_set_ids(
    edit: &mut PlaylistEdit,
    page: &ytm_api::PlaylistPage,
) -> Result<(), String> {
    match edit {
        PlaylistEdit::RemoveVideo { video_id, set_video_id } => {
            if missing_set_id(set_video_id) {
                *set_video_id = Some(find_unique_playlist_set_id(page, video_id)?);
            }
        }
        PlaylistEdit::MoveVideo {
            video_id,
            before_video_id,
            set_video_id,
            before_set_video_id,
        } => {
            if missing_set_id(set_video_id) {
                *set_video_id = Some(find_unique_playlist_set_id(page, video_id)?);
            }
            if let Some(before) = before_video_id.as_deref()
                && missing_set_id(before_set_video_id)
            {
                *before_set_video_id = Some(find_unique_playlist_set_id(page, before)?);
            }
        }
        _ => {}
    }
    Ok(())
}

fn playlist_edit_context(edit: &PlaylistEdit) -> &'static str {
    match edit {
        PlaylistEdit::RemoveVideo { .. } => "Couldn't remove this song from the playlist",
        PlaylistEdit::MoveVideo { .. } => "Couldn't move this song in the playlist",
        PlaylistEdit::AddVideo { .. } => "Couldn't add to the playlist",
        PlaylistEdit::UpdateDetails { .. } => "Couldn't edit playlist",
    }
}

/// The episodes `page` says `video_id` is one of, as `(video id, show name)`;
/// empty when it is not known to be an episode.
fn episodes_on_page(page: &UiLoadedPage, video_id: &str) -> Vec<(String, String)> {
    let shelves = match page {
        UiLoadedPage::Playlist(playlist) => {
            let Some(podcast) = &playlist.podcast else { return Vec::new() };
            if !podcast.episodes.iter().any(|episode| episode.video_id == video_id) {
                return Vec::new();
            }
            return podcast
                .episodes
                .iter()
                .map(|episode| {
                    let show = if playlist.id.starts_with("MPSP") {
                        playlist.title.clone()
                    } else {
                        playlist
                            .tracks
                            .iter()
                            .find(|track| track.video_id == episode.video_id)
                            .map(ytm_api::Track::artist_names)
                            .unwrap_or_default()
                    };
                    (episode.video_id.clone(), show)
                })
                .collect();
        }
        UiLoadedPage::Home(home) => &home.shelves,
        UiLoadedPage::Search(search) => &search.shelves,
        UiLoadedPage::Explore(explore) => &explore.shelves,
        _ => return Vec::new(),
    };
    shelves
        .iter()
        .flat_map(|shelf| &shelf.items)
        .find(|item| {
            item.kind == ytm_api::ItemKind::Episode && item.playable_video_id() == Some(video_id)
        })
        .map(|item| {
            // The parser puts a linked show's name last and keeps its page id.
            let show = item
                .browse_id
                .as_deref()
                .filter(|id| id.starts_with("MPSP"))
                .and_then(|_| item.subtitle.rsplit(" • ").next())
                .unwrap_or_default();
            vec![(video_id.to_owned(), show.to_owned())]
        })
        .unwrap_or_default()
}

/// Where row `row` of the queue page is in the player's queue. Of several
/// copies of the song, the one whose neighbours match the page best wins, then
/// one after the current song.
fn player_queue_index(rows: &[&str], row: usize, ids: &[&str], current: usize) -> Option<usize> {
    const NEAR: usize = 4;
    let id = *rows.get(row)?;
    let score = |at: usize| {
        (row.saturating_sub(NEAR)..(row + NEAR + 1).min(rows.len()))
            .filter(|&other| {
                (at + other).checked_sub(row).and_then(|i| ids.get(i)) == Some(&rows[other])
            })
            .count()
    };
    (0..ids.len())
        .filter(|&at| ids[at] == id)
        .max_by_key(|&at| (score(at), at > current, std::cmp::Reverse(at)))
}

fn queue_tail_items(state: &PlayerState) -> Vec<QueueItem> {
    let Some(queue) = state.queue.as_ref() else { return Vec::new() };
    let start = (queue.selected_item_index + 1).min(queue.items.len());
    let mut items = queue.items[start..].to_vec();
    items.extend(queue.automix_items.iter().cloned());
    items
}

fn truncate_queue(queue: &mut Queue) {
    let keep = if queue.items.is_empty() {
        0
    } else {
        (queue.selected_item_index + 1).min(queue.items.len())
    };
    queue.items.truncate(keep);
    queue.automix_items.clear();
    queue.autoplay = false;
    queue.is_generating = false;
    queue.is_infinite = false;
    if queue.items.is_empty() {
        queue.selected_item_index = 0;
    } else {
        queue.selected_item_index = queue.selected_item_index.min(queue.items.len() - 1);
    }
}

fn merge_queue_snapshot(
    mut items: Vec<QueueItem>,
    page_entries: Vec<QueueEntry>,
) -> (Vec<QueueItem>, Vec<QueueEntry>) {
    if items.is_empty() {
        if page_entries.is_empty() {
            return (items, page_entries);
        }
        let items = page_entries.iter().map(queue_entry_to_item).collect();
        return (items, page_entries);
    }
    if page_entries.len() >= items.len()
        && page_entries
            .iter()
            .zip(items.iter())
            .all(|(entry, item)| entry.track.video_id == item.video_id)
    {
        items.extend(page_entries[items.len()..].iter().map(queue_entry_to_item));
        return (items, page_entries);
    }
    if !page_entries.is_empty()
        && page_entries.len() < items.len()
        && items
            .iter()
            .zip(page_entries.iter())
            .all(|(item, entry)| entry.track.video_id == item.video_id)
    {
        let mut entries = page_entries;
        entries.extend(items[entries.len()..].iter().map(queue_item_to_entry));
        return (items, entries);
    }
    let entries = items.iter().map(queue_item_to_entry).collect();
    (items, entries)
}

/// How long the queue page may differ from an unchanged player queue.
const QUEUE_DRIFT_LIMIT: Duration = Duration::from_secs(2);

fn recommended_item(track: &ytm_api::Track) -> QueueItem {
    queue_entry_to_item(&QueueEntry { track: track.clone(), selected: false, source: None })
}

fn queue_item_to_entry(item: &QueueItem) -> QueueEntry {
    let artists = if item.author.is_empty() {
        Vec::new()
    } else {
        vec![ytm_api::ArtistRef { id: None, name: item.author.clone() }]
    };
    let artwork = item
        .thumbnails
        .last()
        .map(|thumb| ytm_api::Artwork::url(thumb.url.clone(), thumb.width, thumb.height));
    QueueEntry {
        track: ytm_api::Track {
            video_id: item.video_id.clone(),
            title: item.title.clone(),
            artists,
            album: None,
            duration_secs: (item.duration > 0).then_some(item.duration),
            artwork,
            explicit: false,
            is_video: false,
            like: ytm_api::LikeState::Unknown,
            in_library: false,
            set_video_id: None,
            play_count: None,
        },
        selected: item.selected,
        source: None,
    }
}

fn queue_entry_to_item(entry: &QueueEntry) -> QueueItem {
    let thumbnails = entry
        .track
        .artwork
        .as_ref()
        .and_then(|art| {
            art.url_str().map(|url| {
                vec![ytm_core::Thumbnail {
                    url: url.to_owned(),
                    width: art.width,
                    height: art.height,
                }]
            })
        })
        .unwrap_or_default();
    QueueItem {
        video_id: entry.track.video_id.clone(),
        title: entry.track.title.clone(),
        author: entry.track.artist_names(),
        duration: entry.track.duration_secs.unwrap_or(0),
        selected: entry.selected,
        thumbnails,
        counterparts: None,
        podcast: None,
    }
}

fn fetch_page(
    api: &dyn MusicApi,
    route: &Route,
    page: Option<PageToken>,
    cancel: &Cancellation,
) -> Result<UiLoadedPage, ApiError> {
    match route {
        Route::Home => block_on(api.home(page, cancel)).map(UiLoadedPage::Home),
        Route::Explore => block_on(api.explore(cancel)).map(UiLoadedPage::Explore),
        Route::ExploreDetail { browse_id, params, .. } => {
            block_on(api.explore_detail(browse_id, params.as_deref(), cancel))
                .map(UiLoadedPage::Explore)
        }
        Route::Search { query, filter } => {
            block_on(api.search(query, *filter, page, cancel)).map(UiLoadedPage::Search)
        }
        Route::Artist { id } => block_on(api.artist(id, cancel)).map(UiLoadedPage::Artist),
        Route::Album { id } => block_on(api.album(id, cancel)).map(UiLoadedPage::Album),
        Route::Playlist { id } => {
            block_on(api.playlist(id, page, cancel)).map(UiLoadedPage::Playlist)
        }
        Route::Library { section } => {
            block_on(api.library(*section, page, cancel)).map(UiLoadedPage::Library)
        }
        Route::History => block_on(api.history(page, cancel)).map(UiLoadedPage::History),
        Route::Queue => block_on(api.queue(None, None, page, cancel)).map(UiLoadedPage::Queue),
        Route::Lyrics { video_id } => {
            block_on(api.lyrics_link(video_id, cancel)).map(UiLoadedPage::Lyrics)
        }
        Route::Settings | Route::SignIn => {
            Err(ApiError::InvalidArgument("window route has no page payload".to_string()))
        }
    }
}

fn page_continuation(page: &UiLoadedPage) -> Option<PageToken> {
    match page {
        UiLoadedPage::Home(home) => home.continuation.clone(),
        UiLoadedPage::Explore(explore) => explore.continuation.clone(),
        UiLoadedPage::Search(search) => search.continuation.clone(),
        UiLoadedPage::Artist(artist) => artist.continuation.clone(),
        UiLoadedPage::Album(album) => album.continuation.clone(),
        UiLoadedPage::Playlist(playlist) => playlist.continuation.clone(),
        UiLoadedPage::Library(library) => library.continuation.clone(),
        UiLoadedPage::History(history) => history.continuation.clone(),
        UiLoadedPage::Queue(queue) => queue.continuation.clone(),
        UiLoadedPage::Lyrics(_) => None,
    }
}

/// Merges a next page into the page already shown, preserving its first page.
fn merge_pages(existing: UiLoadedPage, next: UiLoadedPage) -> Option<UiLoadedPage> {
    match (existing, next) {
        (UiLoadedPage::Home(mut a), UiLoadedPage::Home(b)) => {
            a.shelves.extend(b.shelves);
            a.continuation = b.continuation;
            Some(UiLoadedPage::Home(a))
        }
        (UiLoadedPage::Explore(mut a), UiLoadedPage::Explore(b)) => {
            a.shelves.extend(b.shelves);
            a.categories.extend(b.categories);
            a.continuation = b.continuation;
            Some(UiLoadedPage::Explore(a))
        }
        (UiLoadedPage::Search(mut a), UiLoadedPage::Search(b)) => {
            a.shelves.extend(b.shelves);
            a.continuation = b.continuation;
            Some(UiLoadedPage::Search(a))
        }
        (UiLoadedPage::Artist(mut a), UiLoadedPage::Artist(b)) => {
            a.top_tracks.extend(b.top_tracks);
            a.continuation = b.continuation;
            Some(UiLoadedPage::Artist(a))
        }
        (UiLoadedPage::Album(mut a), UiLoadedPage::Album(b)) => {
            a.tracks.extend(b.tracks);
            a.continuation = b.continuation;
            Some(UiLoadedPage::Album(a))
        }
        (UiLoadedPage::Playlist(mut a), UiLoadedPage::Playlist(mut b)) => {
            if let Some(more) = b.podcast.take() {
                // A continuation does not repeat the show's name.
                let show = a.tracks.first().map(|track| track.artists.clone()).unwrap_or_default();
                for track in b.tracks.iter_mut().filter(|track| track.artists.is_empty()) {
                    track.artists.clone_from(&show);
                }
                let into = a.podcast.get_or_insert_default();
                into.episodes.extend(more.episodes);
                into.skipped += more.skipped;
            }
            a.tracks.extend(b.tracks);
            for track in b.recommendations {
                if !a.recommendations.iter().any(|kept| kept.video_id == track.video_id) {
                    a.recommendations.push(track);
                }
            }
            a.continuation = b.continuation;
            Some(UiLoadedPage::Playlist(a))
        }
        (UiLoadedPage::Library(mut a), UiLoadedPage::Library(b)) => {
            a.items.extend(b.items);
            a.tracks.extend(b.tracks);
            a.continuation = b.continuation;
            Some(UiLoadedPage::Library(a))
        }
        (UiLoadedPage::History(mut a), UiLoadedPage::History(b)) => {
            a.groups.extend(b.groups);
            a.continuation = b.continuation;
            Some(UiLoadedPage::History(a))
        }
        (UiLoadedPage::Queue(mut a), UiLoadedPage::Queue(b)) => {
            a.up_next.extend(b.up_next);
            for track in b.recommendations {
                if !a.recommendations.iter().any(|kept| kept.video_id == track.video_id) {
                    a.recommendations.push(track);
                }
            }
            a.continuation = b.continuation;
            Some(UiLoadedPage::Queue(a))
        }
        _ => None,
    }
}

fn song_links(track: ytm_api::Track) -> ytm_ui::view_model::SongLinks {
    ytm_ui::view_model::SongLinks {
        video_id: track.video_id,
        artists: track.artists.into_iter().map(|a| (a.id, a.name)).collect(),
        album: track.album.and_then(|album| Some((album.id?, album.title))),
    }
}

/// An update restarted the app: the song and queue come back whatever the setting says.
fn after_update() -> bool {
    std::env::var_os("YTMD_AFTER_UPDATE").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(kind: StableAccountId, auth_user: u32, page_id: Option<&str>) -> AccountIdentity {
        AccountIdentity { stable: kind, auth_user, page_id: page_id.map(str::to_owned) }
    }

    #[test]
    fn refresh_waiter_never_accepts_a_fresh_outcome_after_generation_or_signout_change() {
        assert_eq!(
            waiter_outcome_after_wait(RefreshOutcome::Refreshed, 3, 4, true, false),
            RefreshOutcome::AccountChanged
        );
        assert_eq!(
            waiter_outcome_after_wait(RefreshOutcome::AlreadyFresh, 3, 4, true, false),
            RefreshOutcome::AccountChanged
        );
        assert_eq!(
            waiter_outcome_after_wait(RefreshOutcome::Refreshed, 3, 3, false, false),
            RefreshOutcome::SignedOut
        );
        assert_eq!(
            waiter_outcome_after_wait(RefreshOutcome::Refreshed, 3, 3, true, true),
            RefreshOutcome::SignedOut
        );
        assert_eq!(
            waiter_outcome_after_wait(RefreshOutcome::Refreshed, 3, 3, true, false),
            RefreshOutcome::Refreshed
        );
        assert_eq!(
            waiter_outcome_after_wait(RefreshOutcome::AccountChanged, 3, 4, true, false),
            RefreshOutcome::AccountChanged
        );
    }

    #[test]
    fn account_classification_uses_stable_identity_and_context_not_display_name() {
        let channel_a = identity(StableAccountId::Channel("UC_A".into()), 0, None);
        let channel_a2 = identity(StableAccountId::Channel("UC_A".into()), 0, None);
        let channel_b = identity(StableAccountId::Channel("UC_B".into()), 0, None);
        assert_eq!(classify_account(&channel_a, &channel_a2), AccountMatch::Same);
        assert_eq!(classify_account(&channel_a, &channel_b), AccountMatch::Different);

        let handle_a = identity(StableAccountId::Handle("@a".into()), 0, None);
        let handle_a2 = identity(StableAccountId::Handle("@a".into()), 0, None);
        let handle_b = identity(StableAccountId::Handle("@b".into()), 0, None);
        assert_eq!(classify_account(&handle_a, &handle_a2), AccountMatch::Same);
        assert_eq!(classify_account(&handle_a, &handle_b), AccountMatch::Different);
        assert!(matches!(classify_account(&channel_a, &handle_a), AccountMatch::Unverified(_)));

        let other_slot = identity(StableAccountId::Channel("UC_A".into()), 1, None);
        assert_eq!(classify_account(&channel_a, &other_slot), AccountMatch::Different);
        let brand = identity(StableAccountId::Channel("UC_A".into()), 0, Some("PAGE"));
        assert_eq!(classify_account(&channel_a, &brand), AccountMatch::Different);
        assert_eq!(classify_account(&brand, &brand), AccountMatch::Same);
    }

    #[test]
    fn account_identity_debug_redacts_stable_id_handle_and_page_id() {
        let by_channel = identity(
            StableAccountId::Channel("UC_SYNTHETIC_CHANNEL".into()),
            1,
            Some("SYNTHETIC_PAGE_ID"),
        );
        let debug = format!("{by_channel:?}");
        assert!(!debug.contains("UC_SYNTHETIC_CHANNEL"), "{debug}");
        assert!(!debug.contains("SYNTHETIC_PAGE_ID"), "{debug}");
        let by_handle = identity(StableAccountId::Handle("@synthetic_handle".into()), 0, None);
        let debug = format!("{by_handle:?}");
        assert!(!debug.contains("@synthetic_handle"), "{debug}");
    }
}
