//! Service wiring: fixed-order integrations, companion authorization, lyrics and updater.
//!
//! Every integration is enabled/disabled through one reconcile loop driven by the
//! settings store. `enable`/`disable` calls are wrapped in `catch_unwind` so a
//! panicking or failing integration only produces the "Integration Error" notice and
//! never stops the others or the UI. The reconcile work runs on a dedicated worker
//! thread so a slow integration cannot block the UI thread.

use std::collections::HashMap;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ytm_api::testing::block_on;
use ytm_api::{ApiError, Cancellation, LibrarySection, MusicApi};
use ytm_companion::{
    AuthorizationRequest, Authorizer, CompanionConfig, CompanionServer, CompanionStatus,
    MdnsStatus, Playlist, PlaylistSource,
};
use ytm_core::event::IntegrationState;
use ytm_core::{
    BoxFuture, CoreError, Event, EventBus, Integration, PlayerBackend, PlayerState, Subscription,
};
use ytm_discord::{DiscordOptions, DiscordPresence};
use ytm_lyrics::{Lyrics, LyricsConfig, LyricsEvent, LyricsService, LyricsSubscription};
use ytm_os::{OsLayer, OsLayerConfig, RequestSink, ShortcutTable, SingleInstance};
use ytm_store::{SettingsStore, StoreEvent, StoreSubscription, document::KeyChange};
use ytm_ui::view_model::{
    AuthorizationRequestView, IntegrationErrorView, LyricsDocumentView, LyricsLineView,
    UpdaterStateView,
};
use ytm_ui::{Notice, UiEvent};
use ytm_update::apply;
use ytm_update::{
    AutoUpdaterFlags, Changelog, StagedUpdate, UpdateClient, UpdateConfig, UpdateError, UpdateState,
};

use crate::channel::UiChannel;
use crate::controller::Controller;
use crate::lifecycle::Lifecycle;
use crate::runner::TaskRunner;
use crate::secret_status::{SecretStatus, SecretStatusCache};

/// How long the companion status watcher waits for `Starting` to settle.
pub const COMPANION_STATUS_WAIT: Duration = Duration::from_secs(5);

/// Wraps the companion authorizer so a successful approval triggers a background
/// refresh of the cached companion token list once the server writes the token.
struct RefreshOnAuthorize {
    inner: Arc<dyn Authorizer>,
    status: SecretStatusCache,
}

impl Authorizer for RefreshOnAuthorize {
    fn authorize(&self, request: AuthorizationRequest) -> BoxFuture<'_, bool> {
        let inner = Arc::clone(&self.inner);
        let status = self.status.clone();
        let app_id = request.app_id.clone();
        Box::pin(async move {
            let baseline = status.companion_token_ids();
            let allowed = inner.authorize(request).await;
            if allowed {
                status.refresh_after_companion_approval(app_id, baseline);
            }
            allowed
        })
    }
}

/// A UI-backed [`Authorizer`] for the companion server.
///
/// `authorize` queues the request, wakes the UI and resolves when [`resolve`] is called
/// with the user's Allow/Deny. A request is denied on timeout, on [`close`] and when
/// the future is dropped (the server does that on its 30 s timeout or when the client
/// disconnects), matching spec F262/§26.7.
///
/// [`resolve`]: AuthorizeBroker::resolve
/// [`close`]: AuthorizeBroker::close
#[derive(Clone)]
pub struct AuthorizeBroker {
    inner: Arc<AuthorizeInner>,
}

struct AuthorizeInner {
    timeout: Duration,
    channel: UiChannel,
    pending: Mutex<Vec<Arc<PendingAuth>>>,
}

struct PendingAuth {
    request: AuthorizationRequest,
    decision: Mutex<Option<bool>>,
    wakers: Mutex<Vec<Waker>>,
    timer_done: Mutex<bool>,
    timer_cv: Condvar,
}

impl std::fmt::Debug for AuthorizeBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizeBroker").field("pending", &self.pending().len()).finish()
    }
}

impl AuthorizeBroker {
    /// Creates a broker with the given timeout and UI wake channel.
    pub fn new(timeout: Duration, channel: UiChannel) -> Self {
        Self {
            inner: Arc::new(AuthorizeInner { timeout, channel, pending: Mutex::new(Vec::new()) }),
        }
    }

    /// The requests currently waiting for the user.
    pub fn pending(&self) -> Vec<AuthorizationRequest> {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|entry| entry.request.clone())
            .collect()
    }

    /// Whether a request id is still pending.
    pub fn is_pending(&self, request_id: &str) -> bool {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|entry| entry.request.request_id == request_id)
    }

    /// Resolves one request with the user's decision. Returns `false` if it was
    /// already resolved or timed out.
    pub fn resolve(&self, request_id: &str, allow: bool) -> bool {
        self.inner.resolve(request_id, allow)
    }

    /// Treats a closed window as Deny.
    pub fn close(&self, request_id: &str) -> bool {
        self.inner.resolve(request_id, false)
    }

    /// Denies every pending request (window closed / shutdown).
    pub fn close_all(&self) {
        let ids: Vec<String> = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|entry| entry.request.request_id.clone())
            .collect();
        for id in ids {
            self.inner.resolve(&id, false);
        }
    }
}

impl AuthorizeInner {
    fn resolve(&self, request_id: &str, allow: bool) -> bool {
        let entry = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(index) =
                pending.iter().position(|entry| entry.request.request_id == request_id)
            else {
                return false;
            };
            pending.remove(index)
        };
        {
            let mut decision = entry.decision.lock().unwrap_or_else(PoisonError::into_inner);
            *decision = Some(allow);
        }
        {
            let mut done = entry.timer_done.lock().unwrap_or_else(PoisonError::into_inner);
            *done = true;
            entry.timer_cv.notify_all();
        }
        let wakers: Vec<Waker> = {
            let mut wakers = entry.wakers.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *wakers)
        };
        for waker in wakers {
            waker.wake();
        }
        self.channel.push(UiEvent::AuthorizationResolved {
            request_id: request_id.to_string(),
            allowed: allow,
        });
        true
    }
}

impl Authorizer for AuthorizeBroker {
    fn authorize(&self, request: AuthorizationRequest) -> BoxFuture<'_, bool> {
        let entry = Arc::new(PendingAuth {
            request: request.clone(),
            decision: Mutex::new(None),
            wakers: Mutex::new(Vec::new()),
            timer_done: Mutex::new(false),
            timer_cv: Condvar::new(),
        });
        self.inner.pending.lock().unwrap_or_else(PoisonError::into_inner).push(Arc::clone(&entry));
        self.inner.channel.push(UiEvent::AuthorizationRequest(AuthorizationRequestView {
            request_id: request.request_id.clone(),
            app_id: request.app_id.clone(),
            app_name: request.app_name.clone(),
            app_version: request.app_version.clone(),
            code: request.code.clone(),
        }));
        let timeout = self.inner.timeout;
        let inner = Arc::clone(&self.inner);
        let id = request.request_id.clone();
        let timer_entry = Arc::clone(&entry);
        if let Err(error) = std::thread::Builder::new()
            .name("ytm-auth-timeout".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                let done = timer_entry.timer_done.lock().unwrap_or_else(PoisonError::into_inner);
                if *done {
                    return;
                }
                let (done, _) = timer_entry
                    .timer_cv
                    .wait_timeout_while(done, timeout, |done| !*done)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let expired = !*done;
                drop(done);
                if expired {
                    inner.resolve(&id, false);
                }
            })
        {
            ytm_log::warn!("could not spawn authorization timeout timer: {error}");
        }
        Box::pin(AuthFuture {
            pending: entry,
            inner: Arc::clone(&self.inner),
            id: request.request_id,
            done: false,
        })
    }
}

struct AuthFuture {
    pending: Arc<PendingAuth>,
    inner: Arc<AuthorizeInner>,
    id: String,
    done: bool,
}

impl Future for AuthFuture {
    type Output = bool;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<bool> {
        let this = self.get_mut();
        let decision = *this.pending.decision.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = decision {
            this.done = true;
            return Poll::Ready(value);
        }
        let mut wakers = this.pending.wakers.lock().unwrap_or_else(PoisonError::into_inner);
        let decision = *this.pending.decision.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = decision {
            drop(wakers);
            this.done = true;
            return Poll::Ready(value);
        }
        wakers.push(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for AuthFuture {
    fn drop(&mut self) {
        if !self.done {
            self.inner.resolve(&self.id, false);
        }
    }
}

/// Backend view handed to the companion server so account-mutating commands
/// (`toggleLike`/`toggleDislike`) go through the controller's verified native API
/// path (session snapshot, account verification, refresh and not-done handling)
/// instead of the player webview's concurrently changing account.
struct AccountCommandBackend {
    inner: Arc<dyn PlayerBackend>,
    controller: Controller,
}

impl PlayerBackend for AccountCommandBackend {
    fn prepare(&self, video_id: &str, hover: bool) {
        self.inner.prepare(video_id, hover);
    }

    fn start(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        self.inner.start()
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        self.inner.shutdown()
    }

    fn is_started(&self) -> bool {
        self.inner.is_started()
    }

    fn on_system_resume(&self) {
        self.inner.on_system_resume();
    }

    fn state(&self) -> PlayerState {
        self.inner.state()
    }

    fn execute(&self, command: ytm_core::Command) -> BoxFuture<'_, Result<(), CoreError>> {
        if self.controller.execute_account_command(command.clone()) {
            return Box::pin(async { Ok(()) });
        }
        self.controller.note_command(&command);
        self.inner.execute(command)
    }

    fn state_events(&self) -> EventBus<Event> {
        self.inner.state_events()
    }
}

/// Playlist source backed by `MusicApi::library(Playlists)`, bound to the
/// controller's account snapshot when one is available.
struct ApiPlaylistSource {
    api: Arc<dyn MusicApi>,
    controller: Option<Controller>,
}

impl PlaylistSource for ApiPlaylistSource {
    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, CoreError>> {
        let api = Arc::clone(&self.api);
        let controller = self.controller.clone();
        Box::pin(async move {
            let page = match controller {
                Some(controller) => {
                    let api = Arc::clone(&api);
                    let run = move || {
                        controller.run_account_read(|| {
                            let cancel = Cancellation::new();
                            block_on(api.library(LibrarySection::Playlists, None, &cancel))
                        })
                    };
                    match tokio::runtime::Handle::try_current() {
                        Ok(handle) => handle
                            .spawn_blocking(run)
                            .await
                            .map_err(|error| CoreError::Backend(error.to_string()))?,
                        Err(_) => run(),
                    }
                }
                None => {
                    let cancel = Cancellation::new();
                    api.library(LibrarySection::Playlists, None, &cancel).await
                }
            }
            .map_err(|error: ApiError| CoreError::Backend(error.to_string()))?;
            Ok(page
                .items
                .into_iter()
                .map(|item| Playlist { id: item.playlist_id.unwrap_or(item.id), title: item.title })
                .collect())
        })
    }
}

/// Lyrics binding state exposed to the shell and tests.
#[derive(Debug, Clone, Default)]
pub struct LyricsStateSnapshot {
    /// Video id currently selected.
    pub video_id: Option<String>,
    /// Browse id currently requested.
    pub browse_id: Option<String>,
    /// Current lyrics document.
    pub lyrics: Option<Lyrics>,
    /// How many lyrics service events have arrived.
    pub events: u64,
    /// Kind of the last event (`loaded`, `failed`, `cancelled`).
    pub last_event: Option<&'static str>,
}

struct LyricsBindingState {
    video_id: Option<String>,
    browse_id: Option<String>,
    lyrics: Option<Lyrics>,
    lookup_generation: u64,
    events: u64,
    last_event: Option<&'static str>,
}

/// Connects player track changes to the lyrics lookup/fetch service.
pub struct LyricsBinding {
    service: LyricsService,
    state: Arc<Mutex<LyricsBindingState>>,
    _lyrics_subscription: Mutex<Option<LyricsSubscription>>,
    _bus_subscription: Mutex<Option<Subscription<Event>>>,
}

impl std::fmt::Debug for LyricsBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LyricsBinding").field("state", &self.snapshot()).finish()
    }
}

impl LyricsBinding {
    fn new(
        config: LyricsConfig,
        api: Arc<dyn MusicApi>,
        controller: Option<Controller>,
        runner: Arc<dyn TaskRunner>,
        channel: UiChannel,
        bus: &EventBus<Event>,
    ) -> Result<Self, CoreError> {
        let service = LyricsService::new(config)
            .map_err(|error| CoreError::Integration(format!("lyrics service: {error}")))?;
        let state = Arc::new(Mutex::new(LyricsBindingState {
            video_id: None,
            browse_id: None,
            lyrics: None,
            lookup_generation: 0,
            events: 0,
            last_event: None,
        }));
        let sub_state = Arc::clone(&state);
        let sub_channel = channel.clone();
        let subscription = service.subscribe(move |event| {
            let mut guard = sub_state.lock().unwrap_or_else(PoisonError::into_inner);
            let mut emitted = None;
            match event {
                LyricsEvent::Loaded { browse_id, lyrics, .. } => {
                    let video_id = guard.video_id.clone().unwrap_or_default();
                    if guard.browse_id.as_deref() == Some(browse_id.as_str()) {
                        guard.lyrics = lyrics.clone();
                    }
                    guard.events = guard.events.saturating_add(1);
                    guard.last_event = Some("loaded");
                    let document = lyrics.as_ref().map(|lyrics| match lyrics {
                        Lyrics::Timed(timed) => LyricsDocumentView {
                            video_id: video_id.clone(),
                            source: timed.source.clone(),
                            timed: true,
                            lines: timed
                                .lines
                                .iter()
                                .map(|line| LyricsLineView {
                                    text: line.text.clone(),
                                    start_ms: line.start_ms,
                                    end_ms: line.end_ms,
                                })
                                .collect(),
                        },
                        Lyrics::Plain(plain) => LyricsDocumentView {
                            video_id: video_id.clone(),
                            source: plain.source.clone(),
                            timed: false,
                            lines: plain
                                .lines
                                .iter()
                                .map(|text| LyricsLineView {
                                    text: text.clone(),
                                    start_ms: 0,
                                    end_ms: 0,
                                })
                                .collect(),
                        },
                    });
                    emitted = Some(UiEvent::LyricsLoaded { video_id, lyrics: document });
                }
                LyricsEvent::Failed { browse_id, error, .. } => {
                    let video_id = guard.video_id.clone().unwrap_or_default();
                    guard.events = guard.events.saturating_add(1);
                    guard.last_event = Some("failed");
                    if guard.browse_id.as_deref() == Some(browse_id.as_str()) {
                        emitted =
                            Some(UiEvent::LyricsFailed { video_id, error: error.to_string() });
                    }
                }
                LyricsEvent::Cancelled { .. } => {
                    guard.events = guard.events.saturating_add(1);
                    guard.last_event = Some("cancelled");
                }
            }
            drop(guard);
            if let Some(event) = emitted {
                sub_channel.push(event);
            } else {
                sub_channel.wake();
            }
        });
        let bus_state = Arc::clone(&state);
        let bus_service = service.clone();
        let bus_api = Arc::clone(&api);
        let bus_controller = controller.clone();
        let bus_runner = Arc::clone(&runner);
        let bus_channel = channel.clone();
        let bus_subscription = bus.subscribe(move |event| {
            let Event::PlayerState(player) = event else {
                return;
            };
            let video_id = player.track.as_ref().map(|track| track.id.clone());
            let (changed, generation) = {
                let mut guard = bus_state.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.video_id == video_id {
                    return;
                }
                guard.video_id = video_id.clone();
                guard.browse_id = None;
                guard.lyrics = None;
                guard.lookup_generation = guard.lookup_generation.saturating_add(1);
                (true, guard.lookup_generation)
            };
            if changed {
                bus_service.cancel();
                if let Some(video_id) = &video_id {
                    bus_channel.push(UiEvent::LyricsLoading { video_id: video_id.clone() });
                } else {
                    bus_channel.wake();
                }
            }
            let Some(video_id) = video_id else {
                return;
            };
            let task_state = Arc::clone(&bus_state);
            let task_service = bus_service.clone();
            let task_api = Arc::clone(&bus_api);
            let task_controller = bus_controller.clone();
            let task_channel = bus_channel.clone();
            bus_runner.spawn(
                "ytm-lyrics-link",
                Box::new(move || {
                    let fetch = || {
                        let cancel = Cancellation::new();
                        block_on(task_api.lyrics_link(&video_id, &cancel))
                    };
                    let result = match task_controller {
                        Some(controller) => controller.run_account_read(fetch),
                        None => fetch(),
                    };
                    let still_current = {
                        let guard = task_state.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.lookup_generation == generation
                            && guard.video_id.as_deref() == Some(video_id.as_str())
                    };
                    if !still_current {
                        return;
                    }
                    match result {
                        Ok(Some(link)) => {
                            {
                                let mut guard =
                                    task_state.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.browse_id = Some(link.browse_id.clone());
                            }
                            let _ = task_service.request(&link.browse_id);
                            task_channel.wake();
                        }
                        Ok(None) => {
                            let mut guard =
                                task_state.lock().unwrap_or_else(PoisonError::into_inner);
                            guard.browse_id = None;
                            guard.lyrics = None;
                            guard.events = guard.events.saturating_add(1);
                            guard.last_event = Some("loaded");
                            drop(guard);
                            task_channel.push(UiEvent::LyricsLoaded {
                                video_id: video_id.clone(),
                                lyrics: None,
                            });
                        }
                        Err(error) => {
                            let mut guard =
                                task_state.lock().unwrap_or_else(PoisonError::into_inner);
                            guard.browse_id = None;
                            guard.lyrics = None;
                            guard.events = guard.events.saturating_add(1);
                            guard.last_event = Some("failed");
                            drop(guard);
                            task_channel.push(UiEvent::LyricsFailed {
                                video_id: video_id.clone(),
                                error: error.to_string(),
                            });
                        }
                    }
                }),
            );
        });
        Ok(Self {
            service,
            state,
            _lyrics_subscription: Mutex::new(Some(subscription)),
            _bus_subscription: Mutex::new(Some(bus_subscription)),
        })
    }

    /// The current lyrics binding state.
    pub fn snapshot(&self) -> LyricsStateSnapshot {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        LyricsStateSnapshot {
            video_id: guard.video_id.clone(),
            browse_id: guard.browse_id.clone(),
            lyrics: guard.lyrics.clone(),
            events: guard.events,
            last_event: guard.last_event,
        }
    }

    /// The lyrics document currently shown.
    pub fn current_lyrics(&self) -> Option<Lyrics> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).lyrics.clone()
    }

    /// The underlying lyrics service.
    pub fn service(&self) -> &LyricsService {
        &self.service
    }

    /// Waits for any in-flight lyrics fetch to finish.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        self.service.wait_idle(timeout)
    }

    /// Cancels any in-flight fetch and clears the current document.
    pub fn cancel(&self) {
        self.service.cancel();
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.browse_id = None;
        guard.lyrics = None;
    }
}

/// Options for the built-in integrations, with defaults for the shipped app.
pub struct ServiceOptions {
    /// Companion server config.
    pub companion_config: CompanionConfig,
    /// Discord options.
    pub discord_options: DiscordOptions,
    /// Lyrics config.
    pub lyrics_config: LyricsConfig,
    /// Optional custom companion authorizer.
    pub authorizer: Option<Arc<dyn Authorizer>>,
    /// Optional custom playlist source.
    pub playlist_source: Option<Arc<dyn PlaylistSource>>,
    /// Icons directory for the OS layer.
    pub os_icons_dir: Option<PathBuf>,
    /// Executable path used by autostart/single-instance.
    pub os_executable: Option<PathBuf>,
    /// Whether the OS layer is enabled.
    pub enable_os: bool,
    /// Extra integrations appended after the built-ins.
    pub extra_integrations: Vec<Arc<dyn Integration>>,
    /// Updater configuration.
    pub update_config: UpdateConfig,
    /// Shared OS request sink (single instance + tray/media events).
    pub request_sink: Option<RequestSink>,
    /// Single-instance lock claimed before the window existed.
    pub single_instance: Option<Arc<SingleInstance>>,
}

impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            companion_config: CompanionConfig::default(),
            discord_options: DiscordOptions::default(),
            lyrics_config: LyricsConfig::default(),
            authorizer: None,
            playlist_source: None,
            os_icons_dir: None,
            os_executable: None,
            enable_os: true,
            extra_integrations: Vec::new(),
            update_config: UpdateConfig::from_environment(),
            request_sink: None,
            single_instance: None,
        }
    }
}

/// Options for building [`Services`].
pub struct ServicesConfig {
    /// Playback backend.
    pub backend: Arc<dyn PlayerBackend>,
    /// Settings store.
    pub store: SettingsStore,
    /// Browsing API (for playlists and lyrics links).
    pub api: Arc<dyn MusicApi>,
    /// UI event/wake channel.
    pub channel: UiChannel,
    /// Background task runner.
    pub runner: Arc<dyn TaskRunner>,
    /// Window lifecycle.
    pub lifecycle: Arc<Lifecycle>,
    /// Companion server config.
    pub companion_config: CompanionConfig,
    /// Discord options (tests shorten timings / point at a fake socket).
    pub discord_options: DiscordOptions,
    /// Lyrics config.
    pub lyrics_config: LyricsConfig,
    /// Optional custom companion authorizer; defaults to a UI broker.
    pub authorizer: Option<Arc<dyn Authorizer>>,
    /// Optional custom playlist source; defaults to `MusicApi::library`.
    pub playlist_source: Option<Arc<dyn PlaylistSource>>,
    /// Controller used to route companion account commands through the verified
    /// native session path. `None` keeps the raw player backend (tests/demo).
    pub account_commands: Option<Controller>,
    /// Icons directory for the OS layer.
    pub os_icons_dir: Option<PathBuf>,
    /// Executable path used by autostart/single-instance.
    pub os_executable: Option<PathBuf>,
    /// Whether the OS layer is enabled (default true).
    pub enable_os: bool,
    /// Extra integrations appended after the built-ins (tests, future features).
    pub extra_integrations: Vec<Arc<dyn Integration>>,
    /// Updater configuration (defaults to environment).
    pub update_config: UpdateConfig,
    /// Shared OS request sink.
    pub request_sink: Option<RequestSink>,
    /// Injected single-instance lock.
    pub single_instance: Option<Arc<SingleInstance>>,
    /// Shared flag set when the update restart should relaunch the new build.
    pub restart_requested: Arc<AtomicBool>,
    /// Shared flag set when an update install/quit was requested.
    pub quit_requested: Arc<AtomicBool>,
}

impl ServicesConfig {
    /// Minimal config with default integration options.
    pub fn new(
        backend: Arc<dyn PlayerBackend>,
        store: SettingsStore,
        api: Arc<dyn MusicApi>,
        channel: UiChannel,
        runner: Arc<dyn TaskRunner>,
        lifecycle: Arc<Lifecycle>,
    ) -> Self {
        Self {
            backend,
            store,
            api,
            channel,
            runner,
            lifecycle,
            companion_config: CompanionConfig::default(),
            discord_options: DiscordOptions::default(),
            lyrics_config: LyricsConfig::default(),
            authorizer: None,
            playlist_source: None,
            account_commands: None,
            os_icons_dir: None,
            os_executable: None,
            enable_os: true,
            extra_integrations: Vec::new(),
            update_config: UpdateConfig::from_environment(),
            request_sink: None,
            single_instance: None,
            restart_requested: Arc::new(AtomicBool::new(false)),
            quit_requested: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Shares the runtime's restart/quit flags so a worker thread can request a quit
    /// and a relaunch after installing an update.
    pub fn with_shutdown_flags(
        mut self,
        restart_requested: Arc<AtomicBool>,
        quit_requested: Arc<AtomicBool>,
    ) -> Self {
        self.restart_requested = restart_requested;
        self.quit_requested = quit_requested;
        self
    }

    /// Builds a config from shared runtime pieces and [`ServiceOptions`].
    pub fn from_options(
        backend: Arc<dyn PlayerBackend>,
        store: SettingsStore,
        api: Arc<dyn MusicApi>,
        channel: UiChannel,
        runner: Arc<dyn TaskRunner>,
        lifecycle: Arc<Lifecycle>,
        options: ServiceOptions,
    ) -> Self {
        Self {
            backend,
            store,
            api,
            channel,
            runner,
            lifecycle,
            companion_config: options.companion_config,
            discord_options: options.discord_options,
            lyrics_config: options.lyrics_config,
            authorizer: options.authorizer,
            playlist_source: options.playlist_source,
            account_commands: None,
            os_icons_dir: options.os_icons_dir,
            os_executable: options.os_executable,
            enable_os: options.enable_os,
            extra_integrations: options.extra_integrations,
            update_config: options.update_config,
            request_sink: options.request_sink,
            single_instance: options.single_instance,
            restart_requested: Arc::new(AtomicBool::new(false)),
            quit_requested: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Feeds player states to the OS layer on a dedicated thread, skipping the ones
/// that newer states replaced while it was busy. The thread ends with the sender.
fn os_state_thread(
    mut apply: impl FnMut(&PlayerState) + Send + 'static,
) -> Option<Sender<Box<PlayerState>>> {
    let (tx, rx) = mpsc::channel::<Box<PlayerState>>();
    let spawned = std::thread::Builder::new().name("ytm-os-state".to_string()).spawn(move || {
        while let Ok(mut state) = rx.recv() {
            while let Ok(newer) = rx.try_recv() {
                state = newer;
            }
            apply(&state);
        }
    });
    match spawned {
        Ok(_) => Some(tx),
        Err(error) => {
            ytm_log::warn!("no thread for OS player updates: {error}");
            None
        }
    }
}

/// Builds the updater configuration the app uses.
pub fn update_config_from_store(_store: &SettingsStore) -> UpdateConfig {
    resolve_update_config(UpdateConfig::from_environment(), _store)
}

/// Fills in the default install root on Windows for a config supplied by tests or
/// callers. The updater never reads or stores a GitHub token: the release repository is
/// public and every request is unauthenticated.
#[allow(unused_mut)]
pub fn resolve_update_config(mut config: UpdateConfig, _store: &SettingsStore) -> UpdateConfig {
    #[cfg(target_os = "windows")]
    if config.install_root.is_none()
        && let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        config.install_root = Some(dir.to_path_buf());
    }
    config
}

/// The updater state the About tab should show.
///
/// The automatic background check is silent: while it runs (and when it finds nothing)
/// the UI stays on `Idle` — no spinner, no text change, no update window and no
/// title-bar update button. Only a real result the user can act on (`Available`,
/// `Downloaded`) or a failure worth reporting (`Error`) is shown. Manual checks always
/// show their progress and result.
fn visible_update_state(client: &UpdateClient, manual_check: bool) -> UpdateState {
    let state = client.state();
    if !manual_check && matches!(state, UpdateState::Checking | UpdateState::NotAvailable) {
        UpdateState::Idle
    } else {
        state
    }
}

fn updater_view_for(
    client: &UpdateClient,
    manual_check: bool,
    blocked: Option<&str>,
) -> UpdaterStateView {
    let state = visible_update_state(client, manual_check);
    // A version that failed to install stays a quiet note, unless something newer
    // is on its way.
    let blocked = blocked.filter(|failed| {
        client.available_update().is_none_or(|found| found.version == **failed)
            && state != UpdateState::Checking
    });
    let progress = client.progress();
    let disabled_reason = client.disabled_reason();
    let flags = AutoUpdaterFlags::for_state(state, disabled_reason.is_none());
    let last_error = client.last_error();
    let available = client.available_update();
    let mut view = UpdaterStateView {
        progress: None,
        state: state.as_str().to_string(),
        disabled: flags.disabled,
        disabled_reason: disabled_reason.map(|reason| reason.to_string()),
        checking: flags.checking,
        available: flags.available,
        not_available: flags.not_available,
        downloaded: flags.downloaded,
        errored: flags.errored,
        error: last_error.as_ref().map(|error| error.user_message()),
        version: available.as_ref().map(|manifest| manifest.version.clone()),
        notes: available.as_ref().map(|manifest| manifest.notes.clone()),
        github: client.is_github_source(),
    };
    match progress {
        Some(ytm_update::Progress::Downloading { done, total }) => {
            view.progress = Some((done, total));
        }
        Some(ytm_update::Progress::Verifying) => view.state = "verifying".to_owned(),
        None => {}
    }
    if let Some(failed) = blocked {
        view.state = "failed".to_owned();
        view.version = Some(failed.to_owned());
        view.downloaded = false;
    }
    view
}

/// Pushes the updater view to the UI only when it differs from the last one published.
/// Returns whether an event was sent.
fn publish_updater_view(inner: &ServicesInner, view: UpdaterStateView) -> bool {
    let mut last = inner.last_published_updater.lock().unwrap_or_else(PoisonError::into_inner);
    if last.as_ref() == Some(&view) {
        return false;
    }
    *last = Some(view.clone());
    drop(last);
    inner.channel.push(UiEvent::UpdaterState(view));
    inner.channel.wake();
    true
}

/// Pushes the current visible updater view, deduplicated against the last one sent.
///
/// A background check that ends with nothing to show (`Idle`) publishes nothing at all,
/// so the UI is never woken for a silent check. Manual checks and actionable states
/// (`Available`, `Downloaded`, `Error`, disabled) always go through.
fn publish_current_updater_view(inner: &ServicesInner) -> bool {
    let manual = inner.update_check_manual.load(Ordering::SeqCst);
    let view = updater_view_for(&inner.updater, manual, blocked_version(inner).as_deref());
    if !manual && view.state == UpdateState::Idle.as_str() {
        return false;
    }
    publish_updater_view(inner, view)
}

/// One check and, for a newer version that has not failed before, its download.
/// True when that version is ready to install.
fn fetch_update(inner: &ServicesInner) -> bool {
    let found = match inner.updater.check() {
        Ok(ytm_update::CheckOutcome::Available(manifest)) => manifest,
        // A download that is already waiting stays ready when a later check fails.
        _ => {
            inner.updater.adopt_pending();
            return false;
        }
    };
    if blocked_version(inner).as_deref() == Some(found.version.as_str()) {
        inner.updater.updater().transition(UpdateState::Idle);
        return false;
    }
    if inner.updater.pending_staged_update().is_some_and(|s| s.version == found.version) {
        return inner.updater.adopt_pending().is_some();
    }
    match inner.updater.download_and_stage(&found) {
        Ok(_) => true,
        Err(_) => {
            inner.channel.push(UiEvent::UpdateFailed(found.version.clone()));
            false
        }
    }
}

/// Marks a still-running check as timed out so the UI leaves `Checking` and can retry.
fn update_check_timed_out(inner: &ServicesInner, generation: u64) {
    if inner
        .update_check_generation
        .compare_exchange(generation, generation + 1, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    if !inner.update_check_in_flight.swap(false, Ordering::SeqCst) {
        return;
    }
    ytm_log::warn!("update check did not finish before the deadline");
    inner.updater.record_error(&UpdateError::Timeout);
    let _ = publish_current_updater_view(inner);
}

fn blocked_version(inner: &ServicesInner) -> Option<String> {
    inner.update_blocked.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn set_blocked(inner: &ServicesInner, version: Option<String>) {
    *inner.update_blocked.lock().unwrap_or_else(PoisonError::into_inner) = version;
}

/// Where the app is installed: the configured folder, or the one the program is in.
#[cfg(target_os = "windows")]
fn update_install_root(config: &UpdateConfig) -> Option<PathBuf> {
    config
        .install_root
        .clone()
        .or_else(|| std::env::current_exe().ok().and_then(|exe| exe.parent().map(PathBuf::from)))
}

/// Settles the last update attempt at start, and returns the version not to retry.
fn settle_update_at_start(updater: &UpdateClient) -> Option<String> {
    if updater.disabled_reason().is_some() {
        return None;
    }
    let config = updater.config();
    #[cfg(target_os = "windows")]
    if let Some(install) = update_install_root(&config) {
        apply::remove_nested_copy(&install);
        remove_old_helpers();
        ytm_os::refresh_shortcut_names();
    }
    let blocked = match apply::reconcile(&config.staging_root, &config.current_version) {
        apply::Startup::Updated(version) => {
            ytm_log::info!("update: now running {version}; the update is complete");
            None
        }
        apply::Startup::Blocked(version) => {
            let step = apply::read_attempt(&config.staging_root).map(|a| a.step);
            ytm_log::warn!(
                "update: {version} did not install ({}); it will not be retried automatically",
                step.unwrap_or_default()
            );
            Some(version)
        }
        apply::Startup::Clean => None,
    };
    // The update swapped files only, so Windows still names the earlier version.
    #[cfg(target_os = "windows")]
    if let Some(install) = update_install_root(&config) {
        ytm_os::installed::refresh_installed_entry(&install, &config.current_version);
    }
    if updater
        .pending_staged_update()
        .is_some_and(|staged| Some(&staged.version) != blocked.as_ref())
        && let Some(staged) = updater.adopt_pending()
    {
        ytm_log::info!("update: {} is ready and installs when the app closes", staged.version);
    }
    blocked
}

/// Copies left in the temporary folder by earlier helpers. A running one stays.
#[cfg(target_os = "windows")]
fn remove_old_helpers() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with("vyro-update-helper-") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Spawns a temporary copy of this executable in update-helper mode, which waits for
/// this process to exit and then applies the staged update on Windows where a running
/// exe cannot be replaced. The copy lives outside the install directory so the helper
/// itself does not keep `vyro.exe` locked. Returns false if it could not be started.
pub fn spawn_update_helper(
    staging_root: &std::path::Path,
    install_root: &std::path::Path,
    restart: bool,
) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(file_name) = exe.file_name() else {
        return false;
    };
    let helper_dir = std::env::temp_dir().join(format!(
        "vyro-update-helper-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0)
    ));
    if std::fs::create_dir_all(&helper_dir).is_err() {
        return false;
    }
    let helper = helper_dir.join(file_name);
    if std::fs::copy(&exe, &helper).is_err() {
        let _ = std::fs::remove_dir_all(&helper_dir);
        return false;
    }
    let spawned = std::process::Command::new(&helper)
        .arg("--ytm-apply-update")
        .arg(staging_root)
        .arg(install_root)
        .args(restart.then_some("--restart"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok();
    if !spawned {
        let _ = std::fs::remove_dir_all(&helper_dir);
    }
    spawned
}

/// Records a failed apply: the version is not tried again on its own, and the app
/// keeps running.
fn fail_update_install(inner: &ServicesInner, version: &str, error: &UpdateError) {
    ytm_log::warn!("update: could not install {version}; keeping the app running: {error}");
    let staging = inner.updater.config().staging_root;
    let failed = apply::Attempt {
        status: apply::AttemptStatus::Failed,
        step: error.user_message(),
        ..apply::Attempt::new(version, &inner.updater.config().current_version)
    };
    let _ = apply::write_attempt(&staging, &failed);
    set_blocked(inner, Some(version.to_owned()));
    inner.updater.record_error(error);
    inner.updater.discard_pending_update();
    inner.update_applying.store(false, Ordering::SeqCst);
    inner.channel.push(UiEvent::UpdateFailed(version.to_owned()));
    inner.channel.wake();
    let _ = publish_current_updater_view(inner);
}

/// Applies the verified staged update. With `restart` the new version is started
/// afterwards. Returns true when the caller must not start the app itself.
///
/// The attempt is recorded first, so whatever happens next the same version is never
/// applied automatically a second time. On Windows a helper does the work after this
/// process has exited; elsewhere the files are replaced here.
fn apply_staged(inner: &ServicesInner, restart: bool) -> bool {
    let Some(staged) = inner.updater.quit_and_install_target() else {
        return false;
    };
    let version = staged.version;
    if blocked_version(inner).as_deref() == Some(version.as_str()) {
        return false;
    }
    if inner.update_applying.swap(true, Ordering::SeqCst) {
        return false;
    }
    let config = inner.updater.config();
    let attempt = apply::Attempt::new(&version, &config.current_version);
    if let Err(error) = apply::write_attempt(&config.staging_root, &attempt) {
        fail_update_install(inner, &version, &UpdateError::Io(error.to_string()));
        return false;
    }
    ytm_log::info!("update: applying {version}{}", if restart { " and restarting" } else { "" });
    #[cfg(target_os = "windows")]
    {
        let started = update_install_root(&config).is_some_and(|install| {
            apply::clear_ready(&config.staging_root);
            spawn_update_helper(&config.staging_root, &install, restart)
                && apply::wait_for_ready(&config.staging_root, Duration::from_secs(10))
        });
        if !started {
            let error = UpdateError::Io("the update helper did not start".to_owned());
            fail_update_install(inner, &version, &error);
        }
        started
    }
    #[cfg(not(target_os = "windows"))]
    {
        match inner.updater.install_staged_update() {
            Ok(_) => {
                let installed =
                    apply::Attempt { status: apply::AttemptStatus::Installed, ..attempt };
                let _ = apply::write_attempt(&config.staging_root, &installed);
                if restart {
                    inner.restart_requested.store(true, Ordering::SeqCst);
                }
                // The caller starts the app itself.
                false
            }
            Err(error) => {
                fail_update_install(inner, &version, &error);
                false
            }
        }
    }
}

/// "Restart now": applies the staged update and asks the app to quit. Returns false
/// (keeping the app running) when it cannot be done.
fn install_staged_and_restart(inner: &ServicesInner) -> bool {
    let handed_over = apply_staged(inner, true);
    if !handed_over && !inner.restart_requested.load(Ordering::SeqCst) {
        return false;
    }
    inner.quit_requested.store(true, Ordering::SeqCst);
    inner.lifecycle.request_quit();
    inner.channel.wake();
    true
}

enum WorkerMessage {
    Reconcile,
    Shutdown,
}

/// Work for the `ytm-settings` thread, done strictly in the order it was queued.
enum SettingsJob {
    Changed(Vec<KeyChange>),
    Run(Box<dyn FnOnce() + Send>),
}

/// Everything that follows a settings change runs here: subscribers of the bus
/// may touch the OS, the disk or locks, and the window thread waits for none of
/// them. The thread ends with the sender.
fn settings_thread(inner: Weak<ServicesInner>, jobs: mpsc::Receiver<SettingsJob>) {
    while let Ok(job) = jobs.recv() {
        let run = || match job {
            SettingsJob::Changed(changes) => {
                if let Some(inner) = inner.upgrade() {
                    inner.settings_changed(changes);
                }
            }
            SettingsJob::Run(job) => job(),
        };
        if catch_unwind(AssertUnwindSafe(run)).is_err() {
            ytm_log::warn!("a settings follow-up panicked");
        }
    }
}

struct ReconcileWorker {
    tx: Sender<WorkerMessage>,
    handle: Option<JoinHandle<()>>,
}

struct ServicesInner {
    backend: Arc<dyn PlayerBackend>,
    store: SettingsStore,
    /// Feeds the `ytm-settings` thread.
    settings_jobs: Sender<SettingsJob>,
    channel: UiChannel,
    runner: Arc<dyn TaskRunner>,
    companion: Arc<CompanionServer>,
    discord: Arc<DiscordPresence>,
    secret_status: SecretStatusCache,
    os: Arc<OsLayer>,
    native_window: Mutex<Option<ytm_os::NativeWindow>>,
    os_window_changed: AtomicBool,
    lyrics: LyricsBinding,
    broker: AuthorizeBroker,
    integrations: Vec<Arc<dyn Integration>>,
    enable_os: bool,
    os_icons_dir: Option<PathBuf>,
    os_executable: PathBuf,
    lifecycle: Arc<Lifecycle>,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    restart_requested: Arc<AtomicBool>,
    quit_requested: Arc<AtomicBool>,
    update_check_in_flight: AtomicBool,
    /// Whether the user has asked for a check (About shows progress/results only then).
    update_check_manual: AtomicBool,
    /// Bumped for every check and every timeout so stale workers cannot apply results.
    update_check_generation: AtomicU64,
    /// Last updater snapshot pushed to the UI, so identical silent states are not re-sent.
    last_published_updater: Mutex<Option<UpdaterStateView>>,
    /// Set once an apply has started, so it happens once.
    update_applying: AtomicBool,
    /// A version that failed to install and waits for "Try again".
    update_blocked: Mutex<Option<String>>,
    updater: UpdateClient,
    changelog_cache: Mutex<Option<(String, Changelog)>>,
    changelog_in_flight: Mutex<Option<String>>,
    store_subscription: Mutex<Option<StoreSubscription>>,
    integration_states: Mutex<HashMap<String, IntegrationState>>,
    worker: Mutex<Option<ReconcileWorker>>,
    reconcile_serial: Mutex<()>,
    requested: AtomicU64,
    applied: Mutex<u64>,
    applied_cv: Condvar,
    _bus_subscriptions: Mutex<Vec<Subscription<Event>>>,
    self_weak: OnceLock<Weak<ServicesInner>>,
    setup_done: AtomicBool,
}

/// The service hub.
#[derive(Clone)]
pub struct Services {
    inner: Arc<ServicesInner>,
}

impl std::fmt::Debug for Services {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Services")
            .field("integrations", &self.inner.integrations.len())
            .field("companion", &self.inner.companion.status())
            .finish()
    }
}

impl Services {
    /// Builds all integrations and attaches them to the backend bus.
    pub fn new(config: ServicesConfig) -> Result<Self, CoreError> {
        let bus = config.backend.state_events();
        let secret_status = SecretStatusCache::new(
            config.store.clone(),
            config.channel.clone(),
            Arc::clone(&config.runner),
        );
        let broker =
            AuthorizeBroker::new(ytm_companion::AUTHORIZATION_TIMEOUT, config.channel.clone());
        let authorizer: Arc<dyn Authorizer> =
            config.authorizer.clone().unwrap_or_else(|| Arc::new(broker.clone()));
        let companion_authorizer: Arc<dyn Authorizer> =
            Arc::new(RefreshOnAuthorize { inner: authorizer, status: secret_status.clone() });
        let playlists: Arc<dyn PlaylistSource> =
            config.playlist_source.clone().unwrap_or_else(|| {
                Arc::new(ApiPlaylistSource {
                    api: Arc::clone(&config.api),
                    controller: config.account_commands.clone(),
                })
            });
        let companion_backend: Arc<dyn PlayerBackend> = match config.account_commands.clone() {
            Some(controller) => {
                Arc::new(AccountCommandBackend { inner: Arc::clone(&config.backend), controller })
            }
            None => Arc::clone(&config.backend),
        };
        let companion = Arc::new(
            CompanionServer::builder(companion_backend, config.store.clone())
                .config(config.companion_config.clone())
                .authorizer(companion_authorizer)
                .playlists(playlists)
                .build(),
        );
        let discord = Arc::new(DiscordPresence::with_options(config.discord_options.clone()));
        discord.attach(&bus);

        let os_executable = config.os_executable.clone().unwrap_or_else(|| {
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from(ytm_core::identity::APP_ID))
        });
        let os_config = os_config_from_store(
            &config.store,
            config.os_icons_dir.clone(),
            os_executable.clone(),
            None,
        );
        let os = Arc::new(OsLayer::new_with_parts(
            os_config,
            config.request_sink.clone(),
            config.single_instance.clone(),
        ));
        // The OS layer talks to the shell, which can be slow: it has its own
        // thread, so no publisher (engine, player worker or UI) ever waits for it.
        let os_states = {
            let os = Arc::clone(&os);
            os_state_thread(move |state| {
                if let Err(error) = os.update_player_state(state) {
                    ytm_log::debug!("os player state update failed: {error}");
                }
            })
        };
        let os_sub = bus.subscribe(move |event| {
            if let Event::PlayerState(state) = event
                && let Some(states) = &os_states
            {
                let _ = states.send(state.clone());
            }
        });

        let lyrics = LyricsBinding::new(
            config.lyrics_config.clone(),
            Arc::clone(&config.api),
            config.account_commands.clone(),
            Arc::clone(&config.runner),
            config.channel.clone(),
            &bus,
        )?;

        let extra = config.extra_integrations.clone();
        let mut integrations: Vec<Arc<dyn Integration>> = vec![
            Arc::clone(&companion) as Arc<dyn Integration>,
            Arc::clone(&discord) as Arc<dyn Integration>,
            Arc::clone(&os) as Arc<dyn Integration>,
        ];
        integrations.extend(extra.iter().cloned());

        let lifecycle = Arc::clone(&config.lifecycle);
        let restart_requested = Arc::clone(&config.restart_requested);
        let quit_requested = Arc::clone(&config.quit_requested);
        let update_config = resolve_update_config(config.update_config, &config.store);
        let updater = UpdateClient::new(update_config);
        let (settings_jobs, settings_queue) = mpsc::channel();
        let inner = Arc::new(ServicesInner {
            settings_jobs,
            backend: config.backend,
            store: config.store,
            channel: config.channel,
            runner: config.runner,
            companion,
            discord,
            secret_status,
            os,
            native_window: Mutex::new(None),
            os_window_changed: AtomicBool::new(false),
            lyrics,
            broker,
            integrations,
            enable_os: config.enable_os,
            os_icons_dir: config.os_icons_dir,
            os_executable,
            lifecycle,
            restart_requested,
            quit_requested,
            update_check_in_flight: AtomicBool::new(false),
            update_check_manual: AtomicBool::new(false),
            update_check_generation: AtomicU64::new(0),
            last_published_updater: Mutex::new(None),
            update_applying: AtomicBool::new(false),
            update_blocked: Mutex::new(settle_update_at_start(&updater)),
            updater,
            changelog_cache: Mutex::new(None),
            changelog_in_flight: Mutex::new(None),
            store_subscription: Mutex::new(None),
            integration_states: Mutex::new(HashMap::new()),
            worker: Mutex::new(None),
            reconcile_serial: Mutex::new(()),
            requested: AtomicU64::new(0),
            applied: Mutex::new(0),
            applied_cv: Condvar::new(),
            _bus_subscriptions: Mutex::new(vec![os_sub]),
            self_weak: OnceLock::new(),
            setup_done: AtomicBool::new(false),
        });
        let _ = inner.self_weak.set(Arc::downgrade(&inner));
        let weak = Arc::downgrade(&inner);
        if let Err(error) = std::thread::Builder::new()
            .name("ytm-settings".to_string())
            .spawn(move || settings_thread(weak, settings_queue))
        {
            ytm_log::warn!("no thread for settings changes: {error}");
        }
        let weak = Arc::downgrade(&inner);
        let subscription = inner.store.subscribe(move |event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if let StoreEvent::Changed { changes, .. } = event {
                // Counted here, so `wait_idle` covers a change still queued.
                inner.requested.fetch_add(1, Ordering::SeqCst);
                let job = SettingsJob::Changed(changes.clone());
                // Without the thread, do it here rather than not at all.
                if let Err(mpsc::SendError(SettingsJob::Changed(changes))) =
                    inner.settings_jobs.send(job)
                {
                    inner.settings_changed(changes);
                }
            }
        });
        *inner.store_subscription.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(subscription);
        let services = Self { inner };
        services.inner.secret_status.refresh();
        Ok(services)
    }

    /// The companion server handle.
    pub fn companion(&self) -> &Arc<CompanionServer> {
        &self.inner.companion
    }

    /// The Discord presence handle.
    pub fn discord(&self) -> &Arc<DiscordPresence> {
        &self.inner.discord
    }

    /// The cached secret-store facts shown by the settings view.
    pub fn secret_status(&self) -> SecretStatus {
        self.inner.secret_status.snapshot()
    }

    /// Requests a background refresh of the cached secret-store facts.
    pub fn refresh_secret_status(&self) {
        self.inner.secret_status.refresh();
    }

    /// Version counter of the cached secret-store facts (changes after each load).
    pub fn secret_status_version(&self) -> u64 {
        self.inner.secret_status.version()
    }

    /// The OS layer handle.
    pub fn os(&self) -> &Arc<OsLayer> {
        &self.inner.os
    }

    /// The lyrics binding.
    pub fn lyrics(&self) -> &LyricsBinding {
        &self.inner.lyrics
    }

    /// The companion authorization broker.
    pub fn authorizer(&self) -> &AuthorizeBroker {
        &self.inner.broker
    }

    /// The updater client.
    pub fn updater(&self) -> &UpdateClient {
        &self.inner.updater
    }

    /// The updater's current state and flags as the UI shows them.
    pub fn updater_flags(&self) -> AutoUpdaterFlags {
        let client = &self.inner.updater;
        let state =
            visible_update_state(client, self.inner.update_check_manual.load(Ordering::SeqCst));
        AutoUpdaterFlags::for_state(state, client.disabled_reason().is_none())
    }

    /// The updater's current state.
    pub fn update_state(&self) -> UpdateState {
        self.inner.updater.state()
    }

    /// Cached release notes for the changelog window, if already fetched (F338).
    pub fn cached_changelog(&self, previous_version: &str) -> Option<Changelog> {
        let guard = self.inner.changelog_cache.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .as_ref()
            .filter(|(key, _)| key.as_str() == previous_version)
            .map(|(_, changelog)| changelog.clone())
    }

    /// Fetches release notes off the UI thread, once per previous version (F338).
    pub fn request_changelog(&self, previous_version: &str) {
        if self.cached_changelog(previous_version).is_some() {
            return;
        }
        {
            let mut in_flight =
                self.inner.changelog_in_flight.lock().unwrap_or_else(PoisonError::into_inner);
            if in_flight.as_deref() == Some(previous_version) {
                return;
            }
            *in_flight = Some(previous_version.to_string());
        }
        let updater = self.inner.updater.clone();
        let previous = previous_version.to_string();
        let weak = Arc::downgrade(&self.inner);
        let runner = Arc::clone(&self.inner.runner);
        runner.spawn(
            "ytm-changelog-fetch",
            Box::new(move || {
                let changelog = updater.fetch_changelog(&previous);
                if let Some(inner) = weak.upgrade() {
                    *inner.changelog_cache.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((previous.clone(), changelog));
                    *inner.changelog_in_flight.lock().unwrap_or_else(PoisonError::into_inner) =
                        None;
                    inner.channel.wake();
                }
            }),
        );
    }

    /// The staged update to install on restart, if any.
    pub fn staged_update(&self) -> Option<StagedUpdate> {
        self.inner.updater.quit_and_install_target()
    }

    /// Applies a downloaded update while the app is closing. `restart` asks for the new
    /// version to be started; true means the helper does that.
    pub fn apply_update_on_quit(&self, restart: bool) -> bool {
        apply_staged(&self.inner, restart)
    }

    /// Whether this run applied, or started applying, an update.
    pub fn update_applied(&self) -> bool {
        self.inner.update_applying.load(Ordering::SeqCst)
    }

    /// "Try again" after a failed install: forget the failure and check again.
    pub fn retry_update(self: &Arc<Self>) {
        apply::clear_attempt(&self.inner.updater.config().staging_root);
        set_blocked(&self.inner, None);
        self.inner.update_applying.store(false, Ordering::SeqCst);
        self.check_updates_manually();
    }

    /// All integrations in fixed enable order (built-ins then extras).
    pub fn integrations(&self) -> Vec<Arc<dyn Integration>> {
        self.inner.integrations.clone()
    }

    /// The last reported state for an integration, if known.
    pub fn integration_state(&self, name: &str) -> Option<IntegrationState> {
        self.inner
            .integration_states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    /// Enables/disables the companion authorization window (memory flag, F263).
    pub fn set_companion_auth_window(&self, enabled: bool) {
        self.inner.companion.set_auth_window_enabled(enabled);
    }

    /// Starts the reconcile worker and performs the first enable pass.
    ///
    /// Returns immediately; the work runs on the `ytm-services` worker thread.
    pub fn start_async(self: &Arc<Self>) {
        {
            let mut worker = self.inner.worker.lock().unwrap_or_else(PoisonError::into_inner);
            if worker.is_some() {
                return;
            }
            let (tx, rx) = mpsc::channel::<WorkerMessage>();
            let weak: Weak<ServicesInner> = Arc::downgrade(&self.inner);
            let handle = std::thread::Builder::new()
                .name("ytm-services".to_string())
                .stack_size(512 * 1024)
                .spawn(move || {
                    while let Ok(message) = rx.recv() {
                        match message {
                            WorkerMessage::Shutdown => break,
                            WorkerMessage::Reconcile => {
                                let Some(inner) = weak.upgrade() else {
                                    break;
                                };
                                inner.reconcile_inner();
                                inner.mark_applied();
                            }
                        }
                    }
                })
                .ok();
            *worker = Some(ReconcileWorker { tx, handle });
        }
        self.inner.request_reconcile();
    }

    /// Queues `job` behind every settings change made before it, off the calling
    /// thread.
    pub fn after_settings(&self, job: impl FnOnce() + Send + 'static) {
        let job = SettingsJob::Run(Box::new(job));
        if let Err(mpsc::SendError(SettingsJob::Run(job))) = self.inner.settings_jobs.send(job) {
            job();
        }
    }

    /// Reconciles synchronously (tests and shutdown helpers).
    pub fn reconcile_now(&self) {
        self.inner.requested.fetch_add(1, Ordering::SeqCst);
        self.inner.reconcile_inner();
        self.inner.mark_applied();
    }

    /// Waits until every requested reconcile has completed, up to `timeout`.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut applied = self.inner.applied.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let requested = self.inner.requested.load(Ordering::SeqCst);
            if *applied >= requested {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, _) = self
                .inner
                .applied_cv
                .wait_timeout(applied, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            applied = guard;
        }
    }

    /// Stops the reconcile worker and joins it. Must be called off the UI thread in the
    /// bounded shutdown path because a hung integration enable can hold the worker.
    pub fn stop_worker(&self) {
        let worker = self.inner.worker.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(mut worker) = worker {
            let _ = worker.tx.send(WorkerMessage::Shutdown);
            if let Some(handle) = worker.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Disables every enabled integration, isolating panics and failures.
    pub fn disable_all(&self) {
        for integration in &self.inner.integrations {
            if integration.is_enabled() {
                self.inner.disable_one(integration);
            }
        }
    }

    /// A view-model snapshot of the updater state.
    pub fn updater_view(&self) -> UpdaterStateView {
        updater_view_for(
            &self.inner.updater,
            self.inner.update_check_manual.load(Ordering::SeqCst),
            blocked_version(&self.inner).as_deref(),
        )
    }

    /// Installs the verified staged update and requests the restart/quit. Returns false
    /// (keeping the app running with an error) when there is no staged update or the
    /// install cannot happen.
    pub fn install_staged_update_and_restart(&self) -> bool {
        if self.inner.updater.quit_and_install_target().is_none() {
            return false;
        }
        install_staged_and_restart(&self.inner)
    }

    /// Checks for updates after the first frame (no-op when not configured).
    ///
    /// Everything runs off the UI thread: check, download, verify, stage, then install
    /// and restart automatically when a newer release was found. The background check
    /// is silent: no popup/window, no spinner and no state change in Settings > About or
    /// the title bar while it runs or when it finds nothing. Only an actionable result
    /// (an update ready to install/restart) or a failure worth reporting is published to
    /// the UI; a failed install shows a toast and keeps the app running with the staging
    /// marker cleared.
    pub fn check_updates_after_first_frame(self: &Arc<Self>) -> bool {
        if self.inner.updater.disabled_reason().is_some() {
            let _ = publish_current_updater_view(&self.inner);
            return false;
        }
        self.start_update_check(false)
    }

    /// Checks for updates on an explicit user action (Settings > About).
    ///
    /// The About tab shows progress only for the duration of the real check and always
    /// ends in a clear result or error. If a background startup check is already running,
    /// it is adopted so the click still shows progress and its eventual result.
    pub fn check_updates_manually(self: &Arc<Self>) -> bool {
        // From the click on, About shows the check's progress and result, including the
        // disabled-build explanation.
        self.inner.update_check_manual.store(true, Ordering::SeqCst);
        if self.inner.updater.disabled_reason().is_some() {
            let _ = publish_current_updater_view(&self.inner);
            return false;
        }
        if self.inner.update_check_in_flight.load(Ordering::Acquire) {
            let _ = publish_current_updater_view(&self.inner);
            return false;
        }
        self.start_update_check(true)
    }

    /// Starts one background check/download/stage cycle with a bounded overall deadline.
    fn start_update_check(self: &Arc<Self>, manual: bool) -> bool {
        if self
            .inner
            .update_check_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let generation = self.inner.update_check_generation.fetch_add(1, Ordering::SeqCst) + 1;
        if manual {
            self.inner.update_check_manual.store(true, Ordering::SeqCst);
            // Enter Checking synchronously so the next settings snapshot shows progress
            // immediately instead of a stale Idle/previous result while the worker starts.
            self.inner.updater.updater().transition(UpdateState::Checking);
            let _ = publish_current_updater_view(&self.inner);
        }
        // A background check is silent: it publishes nothing at start, so the UI never
        // wakes or repaints for `Checking`.
        let timeout = self.inner.updater.config().check_timeout;
        let weak = Arc::downgrade(&self.inner);
        let _ =
            std::thread::Builder::new().name("ytm-updater-watch".to_string()).spawn(move || {
                let mut last_key = String::new();
                let mut saw_progress = false;
                // Reset while bytes arrive, so only a stalled download times out.
                let mut started = Instant::now();
                let mut last_progress = None;
                loop {
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    if inner.update_check_generation.load(Ordering::SeqCst) != generation {
                        break;
                    }
                    let state = inner.updater.state();
                    if matches!(state, UpdateState::Checking | UpdateState::Available) {
                        saw_progress = true;
                    }
                    let progress = inner.updater.progress();
                    if progress != last_progress {
                        last_progress = progress;
                        started = Instant::now();
                    }
                    let manual = inner.update_check_manual.load(Ordering::SeqCst);
                    let view = updater_view_for(
                        &inner.updater,
                        manual,
                        blocked_version(&inner).as_deref(),
                    );
                    // Background checks only publish states the user can act on or that
                    // report a failure; `Idle`/`Checking`/`NotAvailable` stay hidden.
                    let visible = manual || view.state != UpdateState::Idle.as_str();
                    let key = format!(
                        "{}:{}:{}:{}:{}:{}:{:?}",
                        view.state,
                        view.available,
                        view.downloaded,
                        view.error.is_some(),
                        view.version.as_deref().unwrap_or(""),
                        manual,
                        view.progress.map(|(done, total)| done * 100 / total.max(1))
                    );
                    if visible && key != last_key {
                        last_key = key;
                        publish_updater_view(&inner, view);
                    }
                    let settled = inner.updater.progress().is_none()
                        && matches!(
                            state,
                            UpdateState::NotAvailable
                                | UpdateState::Downloaded
                                | UpdateState::Error
                        )
                        || (saw_progress && state == UpdateState::Idle);
                    if settled {
                        break;
                    }
                    if started.elapsed() >= timeout {
                        update_check_timed_out(&inner, generation);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            });
        let weak = Arc::downgrade(&self.inner);
        let _ = std::thread::Builder::new().name("ytm-update-check".to_string()).spawn(move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| fetch_update(&inner)));
            let current_generation = inner.update_check_generation.load(Ordering::SeqCst);
            if current_generation != generation {
                // Timed out or superseded: never install from a stale worker. If no newer
                // check is running, restore the timeout error in case the stale client
                // call changed the state after the watchdog fired.
                if !inner.update_check_in_flight.load(Ordering::SeqCst) {
                    if outcome.as_ref().is_ok_and(|staged| *staged) {
                        inner.updater.discard_pending_update();
                    }
                    inner.updater.record_error(&UpdateError::Timeout);
                    let _ = publish_current_updater_view(&inner);
                }
                return;
            }
            match outcome {
                Ok(staged) => {
                    if let Some(error) = inner.updater.last_error() {
                        ytm_log::warn!(
                            "update check/download failed; keeping the app running: {error}"
                        );
                    }
                    if staged && let Some(found) = inner.updater.staged_version() {
                        ytm_log::info!("update: {found} is ready and installs when the app closes");
                        inner.channel.push(UiEvent::UpdateReady(found));
                        inner.channel.wake();
                    }
                }
                Err(_) => {
                    ytm_log::warn!("update check stopped unexpectedly; keeping the app running");
                    inner.updater.record_error(&UpdateError::Io(
                        "the update check stopped unexpectedly".to_owned(),
                    ));
                }
            }
            if inner.update_check_generation.load(Ordering::SeqCst) == generation {
                inner.update_check_in_flight.store(false, Ordering::SeqCst);
                let _ = publish_current_updater_view(&inner);
            }
        });
        false
    }

    /// Dismisses a failed-integration notice in the view model.
    pub fn dismiss_integration_error(&self, name: &str) {
        self.inner.channel.push(UiEvent::IntegrationErrorDismissed { name: name.to_string() });
    }

    /// Retries enabling the companion server after a failure (off the UI thread;
    /// stopping a running server joins its runtime thread).
    pub fn retry_companion(&self) {
        let inner = Arc::clone(&self.inner);
        let runner = Arc::clone(&self.inner.runner);
        runner.spawn(
            "ytm-companion-retry",
            Box::new(move || {
                if inner.companion.is_enabled() {
                    let _ = inner.companion.disable();
                }
                inner
                    .integration_states
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove("companion-server");
                let companion = Arc::clone(&inner.companion) as Arc<dyn Integration>;
                inner.enable_one(&companion);
                inner.watch_companion_status();
            }),
        );
    }

    /// Retries enabling Discord presence after a failed connection (off the UI thread).
    pub fn retry_discord(&self) {
        let _ = self
            .inner
            .store
            .set("integrations.discordPresenceEnabled", serde_json::Value::Bool(true));
        let inner = Arc::clone(&self.inner);
        let runner = Arc::clone(&self.inner.runner);
        runner.spawn(
            "ytm-discord-retry",
            Box::new(move || {
                if inner.discord.is_enabled() {
                    let _ = inner.discord.disable();
                }
                inner
                    .integration_states
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove("discord-presence");
                let discord = Arc::clone(&inner.discord) as Arc<dyn Integration>;
                inner.enable_one(&discord);
            }),
        );
    }

    /// Revokes one stored companion token by application id off the UI thread.
    pub fn revoke_companion(self: &Arc<Self>, app_id: &str) {
        let inner = Arc::clone(&self.inner);
        let app_id = app_id.to_string();
        let runner = Arc::clone(&self.inner.runner);
        runner.spawn(
            "ytm-companion-revoke",
            Box::new(move || {
                let result = (|| -> Result<(), String> {
                    let mut tokens = ytm_companion::load_tokens(inner.store.secrets());
                    tokens.retain(|token| token.app_id != app_id);
                    let encoded = if tokens.is_empty() {
                        None
                    } else {
                        Some(serde_json::to_string(&tokens).map_err(|error| error.to_string())?)
                    };
                    inner
                        .store
                        .secrets()
                        .set(ytm_companion::AUTH_TOKENS_SECRET_KEY, encoded.as_deref())
                        .map_err(|error| error.to_string())?;
                    inner.companion.tokens_changed();
                    Ok(())
                })();
                if let Err(error) = result {
                    ytm_log::warn!("could not revoke companion app: {error}");
                    inner.channel.push(UiEvent::Notice(Notice::Failed(
                        "Couldn't remove that app's access. Try again.".into(),
                    )));
                }
                inner.secret_status.refresh();
            }),
        );
    }

    /// Applies the OS layer config built from current settings.
    pub fn apply_os_config(&self) {
        let config = os_config_from_store(
            &self.inner.store,
            self.inner.os_icons_dir.clone(),
            self.inner.os_executable.clone(),
            self.inner.native_window(),
        );
        if let Err(error) = self.inner.os.apply_config(config) {
            ytm_log::warn!("could not apply OS configuration: {error}");
        }
    }

    /// Supplies the main window's native handle (D-026) and re-applies the OS
    /// configuration so SMTC/taskbar receive it on Windows.
    pub fn set_native_window(&self, window: Option<ytm_os::NativeWindow>) {
        let changed = {
            let mut guard = self.inner.native_window.lock().unwrap_or_else(PoisonError::into_inner);
            let changed = *guard != window;
            *guard = window;
            changed
        };
        if let Some(window) = window {
            // Only the thread owning the window can subclass it.
            self.inner.os.attach_window(window);
        }
        if changed && window.is_some() {
            // Hidden startup may enable the OS layer before the first UI frame
            // provides the window handle, which makes the Windows media/taskbar
            // install fail. Retry the OS layer once now that the handle exists.
            self.inner.os_window_changed.store(true, Ordering::Release);
        }
        let has_worker = self.inner.worker.lock().unwrap_or_else(PoisonError::into_inner).is_some();
        if has_worker {
            // The worker applies the configuration: media controls and shortcuts
            // must not hold up the window thread.
            self.inner.request_reconcile();
        } else {
            self.apply_os_config();
        }
    }

    /// Reports a player-state snapshot to the OS layer directly (used by tests).
    pub fn update_os_player_state(&self, state: &PlayerState) {
        let _ = self.inner.os.update_player_state(state);
    }
}

impl ServicesInner {
    fn native_window(&self) -> Option<ytm_os::NativeWindow> {
        *self.native_window.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn mark_applied(&self) {
        let mut applied = self.applied.lock().unwrap_or_else(PoisonError::into_inner);
        *applied = applied.saturating_add(1);
        self.applied_cv.notify_all();
    }

    fn settings_changed(&self, changes: Vec<KeyChange>) {
        for change in changes {
            let event = Event::SettingChanged { key: change.key, old: change.old, new: change.new };
            self.backend.state_events().publish(&event);
        }
        self.companion.tokens_changed();
        self.send_reconcile();
    }

    fn request_reconcile(&self) {
        self.requested.fetch_add(1, Ordering::SeqCst);
        self.send_reconcile();
    }

    /// Hands a counted reconcile to its worker.
    fn send_reconcile(&self) {
        let (send_failed, has_worker) = {
            let worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
            match worker.as_ref() {
                Some(worker) => (worker.tx.send(WorkerMessage::Reconcile).is_err(), true),
                None => (false, false),
            }
        };
        if send_failed {
            self.reconcile_inner();
            self.mark_applied();
        } else if !has_worker {
            // Not started yet; `start_async` reads the current settings anyway. Keep
            // the counters balanced so `wait_idle` does not hang.
            self.mark_applied();
        }
    }

    fn reconcile_inner(&self) {
        let _serial = self.reconcile_serial.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.setup_done.swap(true, Ordering::AcqRel) {
            for integration in &self.integrations {
                let outcome = catch_unwind(AssertUnwindSafe(|| integration.setup()));
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        ytm_log::warn!("{} setup failed: {error}", integration.name());
                    }
                    Err(_) => ytm_log::warn!("{} panicked during setup", integration.name()),
                }
            }
        }
        let config = os_config_from_store(
            &self.store,
            self.os_icons_dir.clone(),
            self.os_executable.clone(),
            self.native_window(),
        );
        if let Err(error) = self.os.apply_config(config) {
            ytm_log::debug!("os apply_config: {error}");
        }
        let companion_desired =
            self.store.get_bool("integrations.companionServerEnabled").unwrap_or(false);
        let discord_desired =
            self.store.get_bool("integrations.discordPresenceEnabled").unwrap_or(false);
        let companion_was_enabled = self.companion.is_enabled();
        for integration in &self.integrations {
            let desired = match integration.name() {
                "companion-server" => companion_desired,
                "discord-presence" => discord_desired,
                "os-layer" => self.enable_os,
                _ => true,
            };
            let enabled = integration.is_enabled();
            if desired && !enabled {
                // Do not retry an OS layer that already failed on every unrelated
                // settings change: each retry would steal the single-instance socket
                // from the app's fallback listener. A newly available window handle is
                // the one exception: it may be what the failed install was missing.
                let window_retry = integration.name() == "os-layer"
                    && self.os_window_changed.swap(false, Ordering::AcqRel);
                let already_failed = integration.name() == "os-layer"
                    && !window_retry
                    && matches!(
                        self.integration_states
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .get("os-layer"),
                        Some(IntegrationState::Failed(_))
                    );
                if !already_failed {
                    self.enable_one(integration);
                }
            } else if !desired && enabled {
                self.disable_one(integration);
            }
        }
        if companion_desired && !companion_was_enabled && self.companion.is_enabled() {
            self.watch_companion_status();
        }
    }

    fn enable_one(&self, integration: &Arc<dyn Integration>) {
        let result = catch_unwind(AssertUnwindSafe(|| integration.enable()));
        match result {
            Ok(Ok(())) => {
                ytm_log::info!("integration {} enabled", integration.name());
                self.record_integration_state(integration, IntegrationState::Enabled);
            }
            Ok(Err(error)) => {
                self.record_integration_failure(
                    integration.name(),
                    integration.display_name(),
                    error.to_string(),
                );
            }
            Err(_) => {
                self.record_integration_failure(
                    integration.name(),
                    integration.display_name(),
                    "the integration panicked while enabling".to_string(),
                );
            }
        }
    }

    fn disable_one(&self, integration: &Arc<dyn Integration>) {
        let result = catch_unwind(AssertUnwindSafe(|| integration.disable()));
        match result {
            Ok(Ok(())) => {
                self.record_integration_state(integration, IntegrationState::Disabled);
            }
            Ok(Err(error)) => {
                ytm_log::warn!("{} failed to disable: {error}", integration.name());
                self.record_integration_state(integration, IntegrationState::Disabled);
            }
            Err(_) => {
                ytm_log::warn!("{} panicked while disabling", integration.name());
                self.record_integration_state(integration, IntegrationState::Disabled);
            }
        }
    }

    fn record_integration_state(
        &self,
        integration: &Arc<dyn Integration>,
        state: IntegrationState,
    ) {
        let name = integration.name().to_string();
        let changed = {
            let mut states = self.integration_states.lock().unwrap_or_else(PoisonError::into_inner);
            let changed = states.get(&name) != Some(&state);
            states.insert(name.clone(), state.clone());
            changed
        };
        if changed {
            self.backend.state_events().publish(&Event::IntegrationState { name, state });
        }
    }

    fn record_integration_failure(&self, name: &str, display_name: &str, detail: String) {
        let state = IntegrationState::Failed(detail.clone());
        let changed = {
            let mut states = self.integration_states.lock().unwrap_or_else(PoisonError::into_inner);
            let changed = states.get(name) != Some(&state);
            states.insert(name.to_string(), state.clone());
            changed
        };
        if changed {
            self.backend
                .state_events()
                .publish(&Event::IntegrationState { name: name.to_string(), state });
            ytm_log::error!("Integration '{name}' could not be enabled: {detail}");
            self.channel.push(UiEvent::IntegrationError(IntegrationErrorView {
                name: name.to_string(),
                display_name: display_name.to_string(),
                detail: detail.clone(),
            }));
            self.channel.push(UiEvent::Notice(Notice::Failed(format!(
                "Couldn't turn on {display_name}. Check Settings for details."
            ))));
        }
    }

    fn watch_companion_status(&self) {
        let runner = Arc::clone(&self.runner);
        let companion = Arc::clone(&self.companion);
        let weak = self.self_weak.get().cloned().unwrap_or_else(Weak::new);
        runner.spawn(
            "ytm-companion-status",
            Box::new(move || {
                let deadline = Instant::now() + COMPANION_STATUS_WAIT;
                loop {
                    match companion.status() {
                        CompanionStatus::Running { mdns: MdnsStatus::Failed { error }, .. } => {
                            ytm_log::warn!("companion network discovery failed to start: {error}");
                            break;
                        }
                        CompanionStatus::Running { .. } => break,
                        CompanionStatus::Failed { error } => {
                            if let Some(inner) = weak.upgrade() {
                                inner.record_integration_failure(
                                    "companion-server",
                                    "Companion Server",
                                    error,
                                );
                            }
                            break;
                        }
                        CompanionStatus::Disabled => break,
                        CompanionStatus::Starting => {
                            if Instant::now() >= deadline {
                                ytm_log::warn!(
                                    "companion server did not finish starting within {}s",
                                    COMPANION_STATUS_WAIT.as_secs()
                                );
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            }),
        );
    }
}

/// Builds an [`OsLayerConfig`] from the current settings store.
pub fn os_config_from_store(
    store: &SettingsStore,
    icons_dir: Option<PathBuf>,
    executable: PathBuf,
    window: Option<ytm_os::NativeWindow>,
) -> OsLayerConfig {
    let string = |key: &str| store.get_string(key).unwrap_or_default();
    let shortcuts = ShortcutTable {
        play_pause: string("shortcuts.playPause"),
        next: string("shortcuts.next"),
        previous: string("shortcuts.previous"),
        thumbs_up: string("shortcuts.thumbsUp"),
        thumbs_down: string("shortcuts.thumbsDown"),
        volume_up: string("shortcuts.volumeUp"),
        volume_down: string("shortcuts.volumeDown"),
        volume_mute: string("shortcuts.volumeMute"),
        toggle_shuffle: string("shortcuts.toggleShuffle"),
        toggle_repeat: string("shortcuts.toggleRepeat"),
    };
    OsLayerConfig {
        tray_icon_style: store.get_number("appearance.trayIconStyle").unwrap_or(0).clamp(0, 2)
            as u8,
        dark_theme: false,
        start_on_boot: store.get_bool("general.startOnBoot").unwrap_or(false),
        enhanced_media: store.get_bool("integrations.enhancedMediaServiceEnabled").unwrap_or(true),
        progress_in_taskbar: store.get_bool("playback.progressInTaskbar").unwrap_or(false),
        shortcuts,
        icons_dir,
        executable,
        window,
    }
}

/// A helper for tests and the shell: whether an integration's setting is enabled.
pub fn integration_desired(store: &SettingsStore, name: &str) -> bool {
    match name {
        "companion-server" => {
            store.get_bool("integrations.companionServerEnabled").unwrap_or(false)
        }
        "discord-presence" => {
            store.get_bool("integrations.discordPresenceEnabled").unwrap_or(false)
        }
        "os-layer" => true,
        _ => true,
    }
}

#[cfg(test)]
mod os_state_tests {
    use super::*;

    #[test]
    fn a_stuck_os_layer_delays_no_publisher_and_gets_the_latest_state() {
        let (seen_tx, seen_rx) = mpsc::channel();
        let states = os_state_thread(move |state| {
            let _ = seen_tx.send(state.volume);
            std::thread::sleep(Duration::from_secs(5));
        })
        .expect("thread");
        let started = Instant::now();
        for volume in 1..=50 {
            states.send(Box::new(PlayerState { volume, ..PlayerState::default() })).unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(1), "the publisher waited");
        let first = seen_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let next =
            if first == 50 { first } else { seen_rx.recv_timeout(Duration::from_secs(7)).unwrap() };
        assert_eq!(next, 50);
    }
}
