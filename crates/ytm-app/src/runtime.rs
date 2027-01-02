//! Runtime assembly: lifecycle + controller + services + deferred startup + bounded
//! shutdown.
//!
//! Startup is split into two phases so the window can paint its first frame before
//! anything else happens:
//!
//! 1. `Runtime::new` only constructs state and subscribes to buses (no network,
//!    integration enable, tray or updater work).
//! 2. `Runtime::start_deferred` runs after the first frame: it asks the controller for
//!    fresh home/account data, resumes playback when configured, enables integrations
//!    on the service worker and checks the updater. OS events wake the UI through the
//!    shared request sink's wake hook (no polling thread).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ytm_api::MusicApi;
use ytm_core::testing::block_on;
use ytm_core::{Command, Event, PlayerBackend, Subscription, ViewStatus};
use ytm_os::tray::TrayAction;
use ytm_os::{MediaOutcome, OsRequest, RequestSink, SingleInstance};
use ytm_state::{FlushOutcome, StateStore};
use ytm_store::SettingsStore;
use ytm_ui::notice::Level;
use ytm_ui::{Notice, PlayerAvailability, UiAction, UiEvent, ViewModel};

use crate::cache::HomeCache;
use crate::channel::UiChannel;
use crate::controller::{Controller, ControllerConfig, HostControl, RestartPolicy};
use crate::engine::Player;
use crate::history::HistoryReporter;
use crate::lifecycle::{Lifecycle, LifecycleConfig, WindowBackend};
use crate::quit_backstop::{QuitBackstop, SIGN_IN_WRITE_LIMIT};
use crate::runner::TaskRunner;
use crate::services::{ServiceOptions, Services, ServicesConfig};
use crate::session::SessionSink;
use crate::session_lifecycle::{SessionEvent, SessionLifecycle, SessionPlan};
use crate::startup::{LegacyImportOffer, apply_legacy_import};
use crate::watcher::ConfigWatcher;

/// Result of the bounded shutdown path.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShutdownReport {
    /// Whether the teardown deadline passed with work still running.
    pub timed_out: bool,
    /// Whether the persisted runtime state was flushed.
    pub state_written: bool,
    /// Whether pending settings writes were flushed.
    pub settings_written: bool,
    /// Whether the logger file was flushed.
    pub logger_flushed: bool,
    /// Number of teardown tasks that finished in time.
    pub completed: usize,
    /// Number of teardown tasks still running at the deadline.
    pub pending: usize,
}

/// Constructor inputs for [`Runtime`].
pub struct RuntimeConfig {
    /// Browsing API.
    pub api: Arc<dyn MusicApi>,
    /// Playback backend.
    pub backend: Arc<dyn PlayerBackend>,
    /// The playback engine handle (absent in the demo and in most tests).
    pub engine: Option<Arc<Player>>,
    /// Settings store.
    pub store: SettingsStore,
    /// Runtime state store.
    pub state: StateStore,
    /// Session sink for the real API client.
    pub session_sink: Arc<dyn SessionSink>,
    /// Player-host seam.
    pub host: Arc<dyn HostControl>,
    /// Window backend seam.
    pub window: Arc<dyn WindowBackend>,
    /// UI channel.
    pub channel: UiChannel,
    /// Task runner.
    pub runner: Arc<dyn TaskRunner>,
    /// Optional home snapshot cache.
    pub home_cache: Option<HomeCache>,
    /// Tray-only start (window initially hidden).
    pub start_hidden: bool,
    /// Product version for the changelog acknowledgement.
    pub app_version: String,
    /// Service/integration options.
    pub service_options: ServiceOptions,
    /// Player restart budget.
    pub restart_policy: RestartPolicy,
    /// Early single-instance lock claimed before the window.
    pub early_instance: Option<Arc<SingleInstance>>,
    /// Shared OS request sink (also handed to the OS layer).
    pub request_sink: Option<RequestSink>,
    /// Requests parsed from the initial command line (deep links, rejections).
    pub initial_requests: Vec<OsRequest>,
    /// A one-time old-app settings import waiting for the user's answer.
    pub legacy_offer: Option<LegacyImportOffer>,
    /// Emergency hook called if teardown exceeds its deadline (for example to kill
    /// a hung player-host child process).
    pub force_terminate: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Panic hook installed during startup; kept alive and used to run crash callbacks
    /// when the shell catches a panic.
    pub panic_hook: Option<ytm_log::PanicHook>,
}

/// How long log-off may wait, in all, for the stored sign-in. With the 500 ms or less
/// for the files and the 200 ms teardown this stays well inside Windows' 5 s.
const LOG_OFF_VAULT_LIMIT: Duration = Duration::from_secs(2);

fn log_off_wait(deadline: &OnceLock<Instant>) -> Duration {
    deadline
        .get_or_init(|| Instant::now() + LOG_OFF_VAULT_LIMIT)
        .saturating_duration_since(Instant::now())
}

/// The assembled application runtime.
pub struct Runtime {
    controller: Controller,
    services: Arc<Services>,
    lifecycle: Arc<Lifecycle>,
    channel: UiChannel,
    store: SettingsStore,
    state: StateStore,
    backend: Arc<dyn PlayerBackend>,
    engine: Option<Arc<Player>>,
    /// The Premium shortfalls already passed to the controller.
    premium_missing: std::sync::atomic::AtomicU64,
    history: Arc<HistoryReporter>,
    early_instance: Option<Arc<SingleInstance>>,
    request_sink: RequestSink,
    initial_requests: Mutex<Vec<OsRequest>>,
    legacy_offer: Mutex<Option<LegacyImportOffer>>,
    force_terminate: Option<Arc<dyn Fn() + Send + Sync>>,
    panic_hook: Option<ytm_log::PanicHook>,
    deferred_started: AtomicBool,
    shutting_down: AtomicBool,
    restart_requested: Arc<AtomicBool>,
    quit_requested: Arc<AtomicBool>,
    session_lifecycle: Mutex<SessionLifecycle>,
    miniplayer_open: AtomicBool,
    miniplayer_focus_requested: AtomicBool,
    view_status: Arc<Mutex<Option<ViewStatus>>>,
    view_load_error: Arc<Mutex<Option<String>>>,
    view_unresponsive: Arc<AtomicBool>,
    /// Last seek asked for, while the player has not reported it yet.
    pending_seek: Mutex<Option<(String, f64)>>,
    _bus_subscriptions: Mutex<Vec<Subscription<Event>>>,
    deferred_handle: Mutex<Option<JoinHandle<()>>>,
    /// `Some` once the sign-in check was started; holds the thread until the
    /// deferred start has waited for it.
    sign_in_start: Mutex<Option<Option<JoinHandle<()>>>>,
    config_watcher: Mutex<Option<Arc<ConfigWatcher>>>,
    /// Set when log-off first waits for the sign-in; every later wait shares it.
    log_off_vault_deadline: Arc<OnceLock<Instant>>,
    quit_backstop: Arc<QuitBackstop>,
    shutdown_report: Mutex<Option<ShutdownReport>>,
    /// When a quit was first asked for, for the exit timing line.
    quit_asked: Arc<OnceLock<Instant>>,
    /// Milestones on the way out of the window loop, in ms since the quit.
    exit_notes: Mutex<Vec<(&'static str, u128)>>,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("controller", &self.controller)
            .field("services", &self.services)
            .field("lifecycle", &self.lifecycle.snapshot())
            .finish()
    }
}

impl Runtime {
    /// Assembles the runtime without starting integrations, network or the updater.
    pub fn new(config: RuntimeConfig) -> Result<Self, ytm_core::CoreError> {
        let startup_corrupt_notice = config.store.corrupt_file().cloned().map(|corrupt| {
            ytm_log::warn!(
                "settings file was unreadable ({}); defaults are in use and the original is kept at {}",
                corrupt.reason,
                corrupt.backup.display()
            );
            UiEvent::Notice(Notice::SettingsUnreadable)
        });
        let startup_channel = config.channel.clone();
        let lifecycle = Arc::new(Lifecycle::new(LifecycleConfig {
            store: config.store.clone(),
            state: config.state.clone(),
            backend: config.window,
            channel: config.channel.clone(),
            start_hidden: config.start_hidden,
            app_version: config.app_version.clone(),
        }));
        let controller = Controller::new(ControllerConfig {
            api: Arc::clone(&config.api),
            backend: Arc::clone(&config.backend),
            store: config.store.clone(),
            state: config.state.clone(),
            session_sink: config.session_sink,
            host: config.host,
            lifecycle: Arc::clone(&lifecycle),
            channel: config.channel.clone(),
            runner: Arc::clone(&config.runner),
            home_cache: config.home_cache,
            restart_policy: config.restart_policy,
        });
        let shown = Arc::clone(&lifecycle);
        config.channel.set_visible_source(Arc::new(move || shown.is_visible()));
        let said = config.store.clone();
        config.channel.set_once(Arc::new(move |notice| first_time(&said, notice)));
        let settings = config.store.clone();
        config.channel.set_alert(Arc::new(move |notice| {
            let level = settings.get_string("general.notifications");
            if Level::from_setting(level.as_deref()) != Level::Off {
                ytm_os::show_notification("Vyro", &notice.text(1));
            }
        }));
        let request_sink = config.request_sink.unwrap_or_default();
        let wake_channel = config.channel.clone();
        request_sink.set_wake_hook(Arc::new(move || wake_channel.wake()));
        let mut options = config.service_options;
        if options.request_sink.is_none() {
            options.request_sink = Some(Arc::clone(&request_sink));
        }
        if options.single_instance.is_none() {
            options.single_instance = config.early_instance.clone();
        }
        let restart_requested = Arc::new(AtomicBool::new(false));
        let quit_requested = Arc::new(AtomicBool::new(false));
        let mut services_config = ServicesConfig::from_options(
            Arc::clone(&config.backend),
            config.store.clone(),
            config.api,
            config.channel.clone(),
            config.runner,
            Arc::clone(&lifecycle),
            options,
        );
        services_config.account_commands = Some(controller.clone());
        services_config = services_config
            .with_shutdown_flags(Arc::clone(&restart_requested), Arc::clone(&quit_requested));
        let services = Arc::new(Services::new(services_config)?);
        let history = Arc::new(
            HistoryReporter::start(
                controller.clone(),
                config.store.clone(),
                config.engine.clone(),
                controller.bus(),
            )
            .map_err(|error| ytm_core::CoreError::Backend(format!("history reporter: {error}")))?,
        );
        let view_status = Arc::new(Mutex::new(None));
        let view_load_error = Arc::new(Mutex::new(None));
        let view_unresponsive = Arc::new(AtomicBool::new(false));
        let bus_status = Arc::clone(&view_status);
        let bus_error = Arc::clone(&view_load_error);
        let bus_unresponsive = Arc::clone(&view_unresponsive);
        let bus_channel = config.channel.clone();
        let subscription = controller.bus().subscribe(move |event| match event {
            Event::ViewStatus(status) => {
                *bus_status.lock().unwrap_or_else(PoisonError::into_inner) = Some(*status);
                bus_channel.wake();
            }
            Event::ViewLoadFailed { code, description } => {
                *bus_error.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(format!("{description} ({code})"));
                bus_channel.wake();
            }
            Event::ViewUnresponsive(value) => {
                bus_unresponsive.store(*value, Ordering::SeqCst);
                bus_channel.wake();
            }
            _ => {}
        });
        if let Some(event) = startup_corrupt_notice {
            startup_channel.push(event);
        }
        let runtime = Self {
            controller,
            services,
            lifecycle,
            channel: config.channel,
            store: config.store,
            state: config.state,
            backend: config.backend,
            engine: config.engine,
            premium_missing: std::sync::atomic::AtomicU64::new(0),
            history,
            early_instance: config.early_instance,
            request_sink,
            initial_requests: Mutex::new(config.initial_requests),
            legacy_offer: Mutex::new(config.legacy_offer),
            force_terminate: config.force_terminate,
            panic_hook: config.panic_hook,
            deferred_started: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            restart_requested,
            quit_requested,
            session_lifecycle: Mutex::new(SessionLifecycle::new()),
            miniplayer_open: AtomicBool::new(false),
            miniplayer_focus_requested: AtomicBool::new(false),
            view_status,
            view_load_error,
            view_unresponsive,
            pending_seek: Mutex::new(None),
            _bus_subscriptions: Mutex::new(vec![subscription]),
            deferred_handle: Mutex::new(None),
            sign_in_start: Mutex::new(None),
            config_watcher: Mutex::new(None),
            shutdown_report: Mutex::new(None),
            quit_asked: Arc::default(),
            exit_notes: Mutex::default(),
            log_off_vault_deadline: Arc::default(),
            quit_backstop: Arc::default(),
        };
        let backstop = Arc::clone(&runtime.quit_backstop);
        let asked = Arc::clone(&runtime.quit_asked);
        let os = Arc::downgrade(runtime.services.os());
        // The first thing any quit does: start the clock that ends the process.
        let started: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if asked.set(Instant::now()).is_ok() {
                backstop.arm();
                // The icon goes at once; the rest of the OS layer with the teardown.
                if let Some(os) = os.upgrade() {
                    let _ = std::thread::Builder::new()
                        .name("ytm-quit-tray".into())
                        .spawn(move || os.remove_tray());
                }
            }
        });
        let hook = Arc::clone(&started);
        runtime.lifecycle.set_quit_hook(move || hook());
        // A tray or installer Quit starts it from the thread it arrives on,
        // before the window loop takes the request.
        let wake_channel = runtime.channel.clone();
        let queue = Arc::downgrade(&runtime.request_sink);
        runtime.request_sink.set_wake_hook(Arc::new(move || {
            if queue.upgrade().is_some_and(|queue| queue.quit_queued()) {
                started();
            }
            wake_channel.wake();
        }));
        // Windows shutdown/logoff: save synchronously inside WM_ENDSESSION (bounded by
        // ytm-os) instead of depending on the queued request. Windows may end the
        // process as soon as it returns, so the sign-in is written there too.
        let save_state = runtime.state.clone();
        let save_store = runtime.store.clone();
        let save_controller = runtime.controller.clone();
        let vault_deadline = Arc::clone(&runtime.log_off_vault_deadline);
        runtime.services.os().set_session_save_hook(move || {
            let _ = save_state.flush();
            let _ = save_store.flush();
            save_controller.flush_resume();
            if let Some(logger) = ytm_log::global() {
                let _ = logger.flush();
            }
            save_controller.flush_session_vault_within(log_off_wait(&vault_deadline));
        });
        Ok(runtime)
    }

    /// Calls `end` if an explicit quit is still not over `after` it was asked for,
    /// once the files are saved and the single-instance lock is released. `end`
    /// is told what was stuck and should end the process.
    pub fn install_quit_backstop(
        &self,
        after: Duration,
        end: impl Fn(&'static str) + Send + Sync + 'static,
    ) {
        let state = self.state.clone();
        let store = self.store.clone();
        let controller = self.controller.clone();
        let instance = self.early_instance.clone();
        let writer = self.controller.clone();
        self.quit_backstop.install(
            after,
            Arc::new(move || {
                controller.flush_resume();
                let _ = state.flush();
                let _ = store.flush();
                controller.shutdown_discovery(Duration::from_millis(100));
            }),
            Arc::new(move || {
                if let Some(instance) = &instance {
                    instance.release();
                }
            }),
            Box::new(move || writer.session_write_pending()),
            Box::new(end),
        );
    }

    /// The controller.
    pub fn controller(&self) -> &Controller {
        &self.controller
    }

    /// The services hub.
    pub fn services(&self) -> &Arc<Services> {
        &self.services
    }

    /// The lifecycle.
    pub fn lifecycle(&self) -> &Arc<Lifecycle> {
        &self.lifecycle
    }

    /// The UI channel.
    pub fn channel(&self) -> &UiChannel {
        &self.channel
    }

    /// The shared OS request sink.
    pub fn request_sink(&self) -> &RequestSink {
        &self.request_sink
    }

    /// Installs the UI wake callback.
    pub fn set_wake(&self, wake: Arc<dyn Fn() + Send + Sync + 'static>) {
        self.channel.set_wake(wake);
    }

    /// Applies a UI action locally to `vm` and dispatches it.
    pub fn perform(&self, vm: &mut ViewModel, action: UiAction) {
        let _watch = crate::watchdog::ui(action_name(&action));
        match action {
            UiAction::RespondAuthorization { request_id, allow } => {
                self.services.authorizer().resolve(&request_id, allow);
            }
            UiAction::DismissIntegrationError { name } => {
                self.services.dismiss_integration_error(&name);
            }
            UiAction::ResolveLegacyImport { accept } => self.resolve_legacy_import(accept),
            UiAction::SetPlaybackSpeed(speed) => {
                self.controller.perform(vm, UiAction::SetPlaybackSpeed(speed));
                vm.player.speed = crate::engine::AudioSettings::from_store(&self.store).speed;
                self.follow_setting("playback.speed");
            }
            action => self.controller.perform(vm, action),
        }
    }

    /// Old keys of the pending old-app import question, if one is waiting.
    pub fn legacy_offer_prompt(&self) -> Option<Vec<String>> {
        self.legacy_offer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|offer| offer.keys.clone())
    }

    /// Applies or declines the pending old-app import choice.
    pub fn resolve_legacy_import_choice(
        &self,
        accept: bool,
    ) -> Option<Result<ytm_store::ImportSummary, String>> {
        let offer = self.legacy_offer.lock().unwrap_or_else(PoisonError::into_inner).take()?;
        if !accept {
            ytm_log::info!("settings import from the old app was declined");
            return Some(Ok(ytm_store::ImportSummary::default()));
        }
        let result = apply_legacy_import(&self.store, &offer);
        match &result {
            Ok(summary) => {
                ytm_log::info!(
                    "settings import from the old app finished: {} copied, {} skipped",
                    summary.applied.len(),
                    summary.skipped.len()
                );
                self.channel.push(UiEvent::Notice(Notice::SettingsImported));
            }
            Err(error) => {
                ytm_log::warn!("settings import from the old app failed: {error}");
                self.channel.push(UiEvent::Notice(Notice::Failed(
                    "Couldn't copy the old app's settings".into(),
                )));
            }
        }
        Some(result)
    }

    fn resolve_legacy_import(&self, accept: bool) {
        let _ = self.resolve_legacy_import_choice(accept);
    }

    /// Drains pending UI events.
    pub fn drain_events(&self) -> Vec<UiEvent> {
        self.channel.drain()
    }

    /// Starts everything that must wait until after the first frame.
    ///
    /// Idempotent; returns immediately. The actual work runs on a background thread.
    pub fn start_deferred(self: &Arc<Self>) {
        if self.quit_requested.load(Ordering::SeqCst)
            || self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_report.lock().unwrap_or_else(PoisonError::into_inner).is_some()
        {
            return;
        }
        if self.deferred_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let handle = std::thread::Builder::new()
            .name("ytm-deferred-startup".to_string())
            .stack_size(512 * 1024)
            .spawn(move || {
                let Some(runtime) = weak.upgrade() else {
                    return;
                };
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    runtime.run_deferred_startup();
                }));
                if let Err(payload) = outcome {
                    let message = if let Some(message) = payload.downcast_ref::<&str>() {
                        (*message).to_string()
                    } else if let Some(message) = payload.downcast_ref::<String>() {
                        message.clone()
                    } else {
                        "unknown startup panic".to_string()
                    };
                    runtime.handle_panic(message);
                }
            })
            .ok();
        *self.deferred_handle.lock().unwrap_or_else(PoisonError::into_inner) = handle;
    }

    /// Starts reading the stored sign-in and checking it, off the caller's
    /// thread, so that it runs while the window is made. Once only.
    pub fn begin_sign_in(self: &Arc<Self>) {
        let mut slot = self.sign_in_start.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let controller = self.controller.clone();
        *slot = Some(
            std::thread::Builder::new()
                .name("ytm-sign-in-start".to_owned())
                .spawn(move || {
                    controller.begin_startup(crate::controller::STARTUP_LIMIT);
                    controller.expect_warm_up();
                    controller.restore_player_view();
                    if controller.has_session_vault() {
                        // Saved pages show at once; the sign-in is checked in
                        // the background.
                        controller.restore_stored_session_async();
                    }
                })
                .ok(),
        );
    }

    fn run_deferred_startup(self: &Arc<Self>) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        // 1. Look for settings of the old Electron app once the first frame is up,
        //    and ask before copying anything.
        {
            let mut offer = self.legacy_offer.lock().unwrap_or_else(PoisonError::into_inner);
            if offer.is_none()
                && let Ok(paths) = ytm_store::StorePaths::discover(None)
            {
                match crate::startup::detect_legacy_import(&self.store, &paths) {
                    Ok(found) => *offer = found,
                    Err(error) => {
                        ytm_log::warn!("could not look for settings from the old app: {error}");
                    }
                }
            }
            let legacy_keys = offer.as_ref().map(|offer| offer.keys.clone());
            drop(offer);
            if let Some(keys) = legacy_keys {
                self.channel.push(UiEvent::LegacyImportAvailable { keys });
            }
        }
        // 2. Initial command-line deep links, then any early OS requests.
        let initial: Vec<OsRequest> = {
            let mut guard = self.initial_requests.lock().unwrap_or_else(PoisonError::into_inner);
            guard.drain(..).collect()
        };
        for request in initial {
            self.handle_os_request(request);
        }
        let early = self.pump_os_requests();
        if early > 0 {
            self.channel.wake();
        }
        // 3. Import an existing webview profile session, then
        //    refresh home/account and resume playback if configured.
        self.begin_sign_in();
        let started = self
            .sign_in_start
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(Option::take);
        // Only its local part: what follows must know a check is on.
        if let Some(started) = started {
            let _ = started.join();
        }
        if !self.controller.has_session_vault() {
            self.controller.no_stored_session();
            self.controller.import_webview_session();
        }
        self.controller.refresh_background();
        self.controller.start_warm_up(crate::controller::WARM_GAP);
        self.controller.resume_playback_if_configured();
        self.controller.start_discovery();
        self.controller.start_focus_if_needed();
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        // 4. Resolve secret storage off the UI thread (also deleting retired secrets
        //    once), then enable integrations/tray on the service worker.
        let _ = self.store.secrets().is_available();
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        self.services.start_async();
        // 5. External config.json edits hot-reload through the store.
        let watcher = ConfigWatcher::start(
            self.store.clone(),
            self.channel.clone(),
            crate::watcher::DEFAULT_INTERVAL,
        );
        *self.config_watcher.lock().unwrap_or_else(PoisonError::into_inner) = Some(watcher);
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        // 6. Updater, and the version this start ran.
        self.services.check_updates_after_first_frame();
        self.lifecycle.record_version();
    }

    /// Drains OS requests and applies them. Returns how many were handled.
    pub fn pump_os_requests(&self) -> usize {
        let _watch = crate::watchdog::ui("os request");
        let requests = self.request_sink.drain();
        let count = requests.len();
        for request in requests {
            self.handle_os_request(request);
        }
        count
    }

    /// Requests an application restart (settings restart banner / update install).
    pub fn request_restart(&self) {
        self.restart_requested.store(true, Ordering::SeqCst);
        self.lifecycle.request_quit();
    }

    /// Restarts into a staged update. On Windows the running executable cannot replace
    /// itself, so a helper process is started first and relaunches the new build after
    /// this process exits; elsewhere the staged files are applied and the normal restart
    /// path relaunches the new build. A failed install reports an error and keeps the
    /// app running. With nothing staged this keeps the old restart-application action.
    pub fn restart_to_update(&self) {
        if self.services().staged_update().is_some() {
            if self.services().install_staged_update_and_restart() {
                self.request_quit();
            }
            return;
        }
        self.request_restart();
    }

    /// Whether a restart was requested; main relaunches after shutdown.
    pub fn restart_requested(&self) -> bool {
        self.restart_requested.load(Ordering::SeqCst)
    }

    /// Asks the app to quit cleanly through the normal shutdown path (signals, OS
    /// shutdown, tray Quit).
    pub fn request_quit(&self) {
        // Starts the quit timer before anything else.
        self.lifecycle.request_quit();
        self.quit_requested.store(true, Ordering::SeqCst);
        self.channel.wake();
    }

    /// Whether a clean quit has been requested from outside the UI loop.
    pub fn quit_requested(&self) -> bool {
        self.quit_requested.load(Ordering::SeqCst)
    }

    /// Whether the OS session asked to end or confirmed it is ending.
    ///
    /// The shell uses this to suppress dialogs and overlays while Windows is shutting
    /// down; it is cleared only by a new process.
    pub fn session_terminating(&self) -> bool {
        self.session_lifecycle.lock().unwrap_or_else(PoisonError::into_inner).session_terminating()
    }

    /// Whether the OS confirmed the session is ending (use the immediate shutdown path).
    pub fn session_end_requested(&self) -> bool {
        self.session_lifecycle.lock().unwrap_or_else(PoisonError::into_inner).is_end_requested()
    }

    /// The last player-view status reported by the host, when known.
    pub fn view_status(&self) -> Option<ViewStatus> {
        *self.view_status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last load error reported by the player host, when any.
    pub fn view_load_error(&self) -> Option<String> {
        self.view_load_error.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Whether the player host currently reports unresponsive.
    pub fn view_unresponsive(&self) -> bool {
        self.view_unresponsive.load(Ordering::SeqCst)
    }

    /// Clears a splash load error and tries to reload the view (F138/F353).
    pub fn refresh_view(&self) {
        *self.view_load_error.lock().unwrap_or_else(PoisonError::into_inner) = None;
        *self.view_status.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(ViewStatus::Loading);
        let _ = block_on(self.backend.start());
        self.controller.dispatch(UiAction::Refresh);
        self.channel.wake();
    }

    /// Opens the miniplayer window, or focuses the existing one (F047–F053).
    pub fn open_miniplayer(&self) {
        self.channel.set_miniplayer_open(true);
        if self.miniplayer_open.swap(true, Ordering::SeqCst) {
            self.miniplayer_focus_requested.store(true, Ordering::SeqCst);
            self.channel.wake();
            return;
        }
        self.miniplayer_focus_requested.store(true, Ordering::SeqCst);
        self.lifecycle.hide_window();
        self.channel.wake();
    }

    /// Closes the miniplayer and shows/focuses the main window.
    pub fn close_miniplayer(&self) {
        self.channel.set_miniplayer_open(false);
        if !self.miniplayer_open.swap(false, Ordering::SeqCst) {
            return;
        }
        self.miniplayer_focus_requested.store(false, Ordering::SeqCst);
        let _ = self.lifecycle.show_window();
        self.channel.wake();
    }

    /// Whether the miniplayer is open.
    pub fn is_miniplayer_open(&self) -> bool {
        self.miniplayer_open.load(Ordering::SeqCst)
    }

    /// Takes a pending request to focus the miniplayer window.
    pub fn take_miniplayer_focus_request(&self) -> bool {
        self.miniplayer_focus_requested.swap(false, Ordering::SeqCst)
    }

    /// Keeps a seek target until the player reports it, so fast relative seeks add up.
    fn remember_media_seek(&self, command: &Command, track_id: Option<&str>) {
        let mut pending = self.pending_seek.lock().unwrap_or_else(PoisonError::into_inner);
        match command {
            Command::SeekTo(target) => {
                *pending = track_id.map(|id| (id.to_owned(), *target));
            }
            Command::Next | Command::Previous | Command::Navigate(_) => *pending = None,
            _ => {}
        }
    }

    /// Applies one OS request (tray, media key, shortcut, deep link, second launch,
    /// theme change).
    pub fn handle_os_request(&self, request: OsRequest) {
        match request {
            OsRequest::TrayIconClicked => self.lifecycle.on_tray_click(),
            OsRequest::TrayAction(action) => match action {
                TrayAction::ShowHideWindow => {
                    if self.is_miniplayer_open() {
                        self.close_miniplayer();
                    } else if self.lifecycle.is_visible() {
                        self.lifecycle.hide_window();
                        self.controller.on_hidden_to_tray();
                    } else {
                        let _ = self.lifecycle.show_window();
                    }
                }
                TrayAction::Quit => self.request_quit(),
                TrayAction::PlayPause | TrayAction::Previous | TrayAction::Next => {
                    if let Some(command) = action.command() {
                        self.controller.execute_command(command);
                    }
                }
            },
            OsRequest::Media(control) => {
                let mut state = self.backend.state();
                let track_id = state.track.as_ref().map(|track| track.id.clone());
                {
                    let mut pending =
                        self.pending_seek.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some((id, target)) = pending.clone() {
                        if track_id.as_deref() != Some(id.as_str())
                            || (state.video_progress - target).abs() <= 0.75
                        {
                            *pending = None;
                        } else {
                            // The player has not reported the previous seek yet:
                            // a second relative seek builds on the asked target.
                            state.video_progress = target;
                        }
                    }
                }
                match control.to_commands(&state) {
                    MediaOutcome::Command(command) => {
                        self.remember_media_seek(&command, track_id.as_deref());
                        self.controller.execute_command(command);
                    }
                    MediaOutcome::Commands(commands) => {
                        for command in commands {
                            self.remember_media_seek(&command, track_id.as_deref());
                            self.controller.execute_command(command);
                        }
                    }
                    MediaOutcome::Ignored(reason) => {
                        ytm_log::debug!("ignored OS media control {control:?}: {reason}");
                    }
                }
            }
            OsRequest::Shortcut(action) => {
                self.controller.execute_command(action.command());
            }
            OsRequest::DeepLink(link) => {
                ytm_log::info!("received deep link: {link}");
                let mut commands = vec![link.to_command()];
                if matches!(commands.first(), Some(Command::Navigate(_))) {
                    commands.push(Command::Play);
                }
                self.controller.execute_commands(commands);
            }
            OsRequest::DeepLinkRejected(error) => {
                ytm_log::warn!("rejected deep link: {error}");
                self.channel.push(UiEvent::Notice(Notice::Failed("That link isn't valid".into())));
            }
            OsRequest::SecondInstance(_launch) => {
                ytm_log::info!("second instance forwarded its arguments");
                if self.is_miniplayer_open() {
                    self.close_miniplayer();
                } else {
                    self.lifecycle.on_second_instance();
                }
            }
            // Only the tray icon follows the system; the app has one theme.
            OsRequest::ThemeChanged { dark } => {
                let _ = self.services.os().set_dark_theme(dark);
            }
            OsRequest::SessionEnding => self.handle_session_event(SessionEvent::Ending),
            OsRequest::SessionEndingCancelled => {
                self.handle_session_event(SessionEvent::EndingCancelled);
                self.channel.wake();
            }
            OsRequest::SessionEnd => self.handle_session_event(SessionEvent::End),
            OsRequest::SystemSuspend => self.handle_session_event(SessionEvent::Suspend),
            OsRequest::SystemResume => self.handle_session_event(SessionEvent::Resume),
            OsRequest::InstallerQuit => {
                ytm_log::info!("installer helper requested a clean quit");
                self.request_quit();
            }
        }
    }

    fn handle_session_event(&self, event: SessionEvent) {
        if let Some(engine) = &self.engine {
            match event {
                SessionEvent::Suspend => engine.suspend(),
                SessionEvent::Resume => engine.resume_after_suspend(),
                _ => {}
            }
        }
        let plan = {
            let mut lifecycle =
                self.session_lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
            lifecycle.plan(event)
        };
        self.apply_session_plan(plan);
    }

    /// Executes a pure session plan. Every step is best-effort and non-blocking; the
    /// plan's ordering puts flushes before force-termination/quit and never waits for the
    /// normal graceful backend shutdown.
    fn apply_session_plan(&self, plan: SessionPlan) {
        if plan == SessionPlan::none() {
            return;
        }
        if plan.flush_state {
            let _ = self.state.flush();
        }
        if plan.flush_settings {
            let _ = self.store.flush();
        }
        if plan.flush_logger
            && let Some(logger) = ytm_log::global()
        {
            let _ = logger.flush();
        }
        if plan.force_terminate_player
            && let Some(force) = &self.force_terminate
        {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| force()));
        }
        if plan.reset_player_connection {
            self.backend.on_system_resume();
        }
        if plan.request_quit {
            self.request_quit();
        }
        if plan.suppress_dialogs {
            self.channel.wake();
        }
    }

    /// The current player availability.
    pub fn player_availability(&self) -> PlayerAvailability {
        self.controller.player_availability()
    }

    /// Current player state.
    pub fn player_state(&self) -> ytm_core::PlayerState {
        self.controller.player_state()
    }

    /// The playback engine, when this runtime owns one.
    pub fn playback_engine(&self) -> Option<Arc<Player>> {
        self.engine.clone()
    }

    /// Why playback is stopped after a YouTube block or warning, if it is.
    pub fn engine_stop_reason(&self) -> Option<String> {
        self.engine.as_ref().and_then(|engine| engine.stop_reason())
    }

    /// The background history reporter.
    pub fn history(&self) -> &HistoryReporter {
        self.history.as_ref()
    }

    /// Deliberate reset of the STOP marker by the user.
    pub fn reset_native_stop(&self) -> Result<(), String> {
        let Some(engine) = &self.engine else {
            self.history.reset_stopped();
            return Err("This build has no playback engine.".to_owned());
        };
        engine.reset_stop().map_err(|error| error.to_string())?;
        self.history.reset_stopped();
        Ok(())
    }

    /// [`Self::reset_native_stop`] on the settings thread: it deletes the stop
    /// marker. `done` hears the result once the marker is gone.
    pub fn reset_native_stop_then(&self, done: impl FnOnce(Result<(), String>) + Send + 'static) {
        let engine = self.engine.clone();
        let history = Arc::clone(&self.history);
        self.services.after_settings(move || {
            let result = match engine {
                Some(engine) => engine.reset_stop().map_err(|error| error.to_string()),
                None => {
                    history.reset_stopped();
                    Err("This build has no playback engine.".to_owned())
                }
            };
            if result.is_ok() {
                history.reset_stopped();
            }
            done(result);
        });
    }

    /// Passes the stored audio quality settings to the engine.
    pub fn apply_audio_settings(&self) {
        if let Some(engine) = &self.engine {
            engine.set_audio_settings(crate::engine::AudioSettings::from_store(&self.store));
        }
    }

    /// Restarts the current song under the current audio settings.
    pub fn apply_audio_quality_now(&self) {
        if let Some(engine) = &self.engine {
            engine.apply_audio_quality_now();
        }
    }

    /// The format the native engine is really playing.
    pub fn now_playing_audio(&self) -> Option<crate::engine::NowPlaying> {
        self.engine.as_ref().and_then(|engine| engine.now_playing())
    }

    /// The Premium status line and whether an account is signed in.
    pub fn premium_view(&self) -> Option<(String, bool)> {
        let engine = self.engine.as_ref()?;
        let premium = engine.premium()?;
        let playing = engine.current_video_id();
        Some((premium.status_for(playing.as_deref()).line(), premium.signed_in()))
    }

    /// Tells the controller when a Premium format went missing.
    pub fn follow_premium_shortfalls(&self) {
        let Some(premium) = self.engine.as_ref().and_then(|engine| engine.premium()) else {
            return;
        };
        let missing = premium.formats_missing();
        if self.premium_missing.swap(missing, std::sync::atomic::Ordering::AcqRel) < missing {
            self.controller.account_may_be_downgraded("no Premium format in a reply");
        }
    }

    /// Changes when the Premium status does.
    pub fn premium_revision(&self) -> u64 {
        self.engine.as_ref().and_then(|engine| engine.premium()).map_or(0, |p| p.revision())
    }

    /// The owner changed a Premium setting.
    pub fn prepare_premium(&self) {
        if let Some(engine) = &self.engine {
            engine.prepare_premium();
        }
    }

    /// What a saved setting changes right away. The engine's locks are shared
    /// with its workers, so this is queued, in order with the change itself.
    pub fn follow_setting(&self, key: &str) {
        let audio = matches!(
            key,
            "playback.audioQuality"
                | "playback.audioFormat"
                | "playback.premiumQuality"
                | "playback.preferAlbumVersions"
                | "playback.transition"
                | "playback.crossfadeSeconds"
        );
        let premium = matches!(key, "playback.premiumQuality" | "playback.audioQuality");
        if matches!(key, "playback.autoplayRecommendations" | "recommendations.enabled") {
            self.controller.refresh_discovery();
        }
        if key == "playback.speed"
            && let Some(engine) = &self.engine
        {
            // Live speed changes apply at once to the playing track.
            let speed = crate::engine::AudioSettings::from_store(&self.store).speed;
            engine.set_playback_speed(speed);
        }
        let Some(engine) = self.engine.clone() else { return };
        if !audio && !premium {
            return;
        }
        let store = self.store.clone();
        self.services.after_settings(move || {
            if audio {
                engine.set_audio_settings(crate::engine::AudioSettings::from_store(&store));
            }
            if premium {
                engine.prepare_premium();
            }
        });
    }

    /// The settings store shared with the rest of the app.
    pub fn store(&self) -> &SettingsStore {
        &self.store
    }

    /// Current state store.
    pub fn state(&self) -> &StateStore {
        &self.state
    }

    /// Records, once, when a milestone of a quit was passed, for the exit line.
    pub fn note_exit(&self, step: &'static str) {
        let Some(asked) = self.quit_asked.get() else { return };
        let mut notes = self.exit_notes.lock().unwrap_or_else(PoisonError::into_inner);
        if notes.iter().all(|(seen, _)| *seen != step) {
            notes.push((step, asked.elapsed().as_millis()));
        }
    }

    /// Flushes state, settings and logger, then tears everything down within `timeout`.
    ///
    /// State/settings/logger are flushed first so a hung integration, player backend or
    /// secret store cannot lose the user's window bounds. Teardown runs in parallel tasks; if the
    /// deadline passes the optional `force_terminate` hook kills any child process and
    /// the report says `timed_out`.
    pub fn shutdown(&self, timeout: Duration) -> ShutdownReport {
        // At log-off the teardown budget is tiny, but a lost sign-out or renewed
        // session costs more than waiting: the files are already saved by then.
        let vault_wait = || {
            if self.session_end_requested() {
                log_off_wait(&self.log_off_vault_deadline)
            } else if self.controller.session_write_pending() {
                let asked = self.quit_asked.get().copied().unwrap_or_else(Instant::now);
                (asked + SIGN_IN_WRITE_LIMIT - Duration::from_millis(100))
                    .saturating_duration_since(Instant::now())
            } else {
                timeout
            }
        };
        if let Some(report) =
            self.shutdown_report.lock().unwrap_or_else(PoisonError::into_inner).clone()
        {
            self.controller.flush_session_vault_within(vault_wait());
            return report;
        }
        let started = Instant::now();
        let mut times = ExitTimes::new(started);
        self.shutting_down.store(true, Ordering::SeqCst);
        self.quit_backstop.enter("saving files");
        // Shutdown has its own bounded work (files, teardown, vault); give the
        // quit timer at least that much from here, so a slow closing frame
        // cannot leave the backstop firing during legitimate teardown. A
        // log-off keeps its separate vault allowance.
        if self.session_end_requested() {
            self.quit_backstop.allow(vault_wait() + timeout);
        } else {
            self.quit_backstop.allow(timeout + Duration::from_millis(250));
        }
        self.services.authorizer().close_all();
        if let Some(watcher) =
            self.config_watcher.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            watcher.stop();
        }
        self.controller.flush_resume();
        times.mark("resume");
        let state_outcome = self.state.flush();
        let state_written = matches!(state_outcome, FlushOutcome::Clean | FlushOutcome::Written);
        let settings_written = self.store.flush().is_ok();
        let logger_flushed = ytm_log::global().map(|logger| logger.flush().is_ok()).unwrap_or(true);
        times.mark("files");
        self.quit_backstop.enter("teardown");

        let (tx, rx) = mpsc::channel::<(&'static str, Duration)>();
        let mut total = 0usize;

        // What only waits for the network is told to stop and not waited for:
        // ending the process is what cancels it. `shutting_down` is set, so none
        // of it starts anything new.
        let services = Arc::clone(&self.services);
        let history = Arc::clone(&self.history);
        let _ = std::thread::Builder::new().name("ytm-shutdown-network".into()).spawn(move || {
            // Cancels an in-flight report.
            history.shutdown();
            services.stop_worker();
        });
        self.deferred_handle.lock().unwrap_or_else(PoisonError::into_inner).take();
        // Discovery: what it has learned is saved before the process ends.
        {
            let controller = self.controller.clone();
            let tx = tx.clone();
            total += 1;
            let _ = std::thread::Builder::new().name("ytm-shutdown-discovery".into()).spawn(
                move || {
                    controller.shutdown_discovery(timeout);
                    let _ = tx.send(("discovery", started.elapsed()));
                },
            );
        }

        // Disable every integration (isolated; one hung integration cannot stop the rest).
        for integration in self.services.integrations() {
            let tx = tx.clone();
            total += 1;
            let name = integration.name();
            let _ = std::thread::Builder::new().name("ytm-shutdown-integration".into()).spawn(
                move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = integration.disable();
                    }));
                    let _ = tx.send((name, started.elapsed()));
                },
            );
        }
        // Backend shutdown (stops the player-host child gracefully).
        {
            let backend = Arc::clone(&self.backend);
            let tx = tx.clone();
            total += 1;
            let _ =
                std::thread::Builder::new().name("ytm-shutdown-backend".into()).spawn(move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = block_on(backend.shutdown());
                    }));
                    let _ = tx.send(("engine", started.elapsed()));
                });
        }
        // Single-instance listener release.
        if let Some(instance) = self.early_instance.clone() {
            let tx = tx.clone();
            total += 1;
            let _ = std::thread::Builder::new().name("ytm-shutdown-lock".into()).spawn(move || {
                instance.release();
                let _ = tx.send(("lock", started.elapsed()));
            });
        }
        drop(tx);

        let deadline = Instant::now() + timeout;
        let mut completed = 0usize;
        while completed < total {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match rx.recv_timeout(remaining) {
                Ok((name, took)) => {
                    times.task(name, took);
                    completed += 1;
                }
                Err(_) => break,
            }
        }
        let teardown_end = Instant::now();
        // After the files and the teardown: the secret store may stall. A write
        // still on its way (a sign-out, a renewed session) is stayed for.
        self.quit_backstop.enter("stored sign-in");
        let writing = self.controller.session_write_pending();
        if writing {
            self.quit_backstop.allow(vault_wait());
        }
        self.controller.flush_session_vault_within(vault_wait());
        times.mark_from("vault", teardown_end);
        let pending = total.saturating_sub(completed);
        let timed_out = pending > 0;
        if timed_out && let Some(force) = &self.force_terminate {
            force();
        }
        // Teardown tasks can still touch state/settings late; flush once more before
        // reporting, even when one task timed out.
        let state_written = state_written
            || matches!(self.state.flush(), FlushOutcome::Clean | FlushOutcome::Written);
        let settings_written = settings_written || self.store.flush().is_ok();
        let logger_flushed = logger_flushed
            || ytm_log::global().map(|logger| logger.flush().is_ok()).unwrap_or(true);
        let report = ShutdownReport {
            timed_out,
            state_written,
            settings_written,
            logger_flushed,
            completed,
            pending,
        };
        *self.shutdown_report.lock().unwrap_or_else(PoisonError::into_inner) = Some(report.clone());
        self.quit_backstop.enter("process exit");
        for (step, at) in self.exit_notes.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            times.note(step, *at);
        }
        times.log(self.quit_asked.get().copied(), pending);
        self.quit_backstop.disarm();
        report
    }

    /// Enters the crash screen and runs crash callbacks (blocking state writes).
    pub fn handle_panic(&self, message: impl Into<String>) {
        let stack = std::backtrace::Backtrace::force_capture().to_string();
        self.lifecycle.enter_crash_screen_with_stack(message, Some(stack));
        match &self.panic_hook {
            Some(hook) => hook.run_callbacks(),
            None => self.state.block_writes(),
        }
        self.channel.wake();
    }

    /// Reports a player host crash to the controller (for adapters that cannot publish
    /// a bus event directly). This is a playback-host failure, not an app crash.
    pub fn report_player_crash(&self, reason: impl Into<String>) {
        self.controller.report_host_failure(reason.into());
    }

    /// The shared player event bus.
    pub fn bus(&self) -> &ytm_core::EventBus<Event> {
        self.controller.bus()
    }
}

/// The one line of timings written at exit: step names and milliseconds only.
struct ExitTimes {
    started: Instant,
    last: Instant,
    line: String,
}

impl ExitTimes {
    fn new(started: Instant) -> Self {
        Self { started, last: started, line: String::new() }
    }

    /// A step that ran on this thread since the previous one.
    fn mark(&mut self, step: &str) {
        let now = Instant::now();
        self.task(step, now - self.last);
        self.last = now;
    }

    /// The step that ran since `from`.
    fn mark_from(&mut self, step: &str, from: Instant) {
        self.last = from;
        self.mark(step);
    }

    /// A task and how long it took.
    fn task(&mut self, step: &str, took: Duration) {
        use std::fmt::Write as _;
        let _ = write!(self.line, " {step}={}", took.as_millis());
    }

    fn note(&mut self, step: &str, at: u128) {
        use std::fmt::Write as _;
        let _ = write!(self.line, " at_{step}={at}");
    }

    fn log(&self, asked: Option<Instant>, pending: usize) {
        let asked = asked.unwrap_or(self.started);
        let asked_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|now| now.saturating_sub(asked.elapsed()).as_millis())
            .unwrap_or(0);
        ytm_log::info!(
            "exit total_ms={} window_ms={} abandoned={pending} asked_unix_ms={asked_unix_ms}{}",
            asked.elapsed().as_millis(),
            self.started.saturating_duration_since(asked).as_millis(),
            self.line
        );
        if let Some(logger) = ytm_log::global() {
            let _ = logger.flush();
        }
    }
}

/// The watchdog's name for an action.
fn action_name(action: &UiAction) -> &'static str {
    match action {
        UiAction::PlayPause => "play or pause",
        UiAction::Next => "next song",
        UiAction::Previous => "previous song",
        UiAction::SeekTo(_) => "seek",
        UiAction::SetVolume(_) | UiAction::ToggleMute => "volume",
        UiAction::SetPlaybackSpeed(_) => "playback speed",
        UiAction::Navigate(_) => "open page",
        UiAction::SetMood(_) => "library mood",
        UiAction::RefreshFocus => "focus playlists",
        _ => "ui action",
    }
}

/// Each update is told once per version, across starts.
fn first_time(store: &SettingsStore, notice: &Notice) -> bool {
    let Notice::UpdateReady(version) = notice else {
        return true;
    };
    if store.get_string("metadata.notifiedUpdate").as_deref() == Some(version.as_str()) {
        return false;
    }
    if let Err(error) = store.set("metadata.notifiedUpdate", version.as_str().into()) {
        ytm_log::warn!("could not record the update message: {error}");
    }
    true
}
