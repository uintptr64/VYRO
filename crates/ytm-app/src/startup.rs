//! Startup order and phase tracing.
//!
//! The order follows the spec/architecture budget:
//! arguments → single instance/forwarding → settings → logging/panic hook →
//! state → cached home → window. Network, integrations, tray and
//! updater start only after the first frame (see [`crate::runtime`]).
//!
//! Set `YTMD_TRACE_STARTUP=1` to log each phase's wall-clock time.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use ytm_api::HomePage;
use ytm_api::Session;
use ytm_log::{Logger, PanicHook};
use ytm_os::{Launch, OsRequest, RequestSink, SingleInstance};
use ytm_state::StateStore;
use ytm_store::{ImportSummary, SettingsStore, StorePaths, V1Config, V1Import};

use crate::cache::{CACHE_FILE, HomeCache};

/// Environment variable enabling startup phase tracing.
pub const TRACE_ENV: &str = "YTMD_TRACE_STARTUP";

/// Product version used for `metadata.appVersion` and the changelog trigger.
pub const PRODUCT_VERSION: &str = ytm_store::DEFAULT_APP_VERSION;

/// One traced startup phase.
#[derive(Debug, Clone, PartialEq)]
pub struct StartupPhase {
    /// Phase name.
    pub name: &'static str,
    /// Milliseconds since process start when the phase completed.
    pub at_ms: f64,
    /// Milliseconds since the previous phase.
    pub delta_ms: f64,
}

struct TraceInner {
    enabled: bool,
    start: Instant,
    last: Instant,
    phases: Vec<StartupPhase>,
}

/// Cloneable startup phase recorder.
#[derive(Clone)]
pub struct StartupTrace {
    inner: Arc<Mutex<TraceInner>>,
}

impl std::fmt::Debug for StartupTrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartupTrace").field("phases", &self.timings()).finish()
    }
}

impl StartupTrace {
    /// Creates a trace; enabled when `TRACE_ENV` is `1`/`true`/`yes`.
    pub fn from_env() -> Self {
        let enabled = [TRACE_ENV, "YTMD_STARTUP_TRACE", "YTMD_LOG_STARTUP"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok())
            .any(|value| {
                matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
        Self::with_enabled(enabled)
    }

    /// Creates a trace with an explicit enabled flag.
    pub fn with_enabled(enabled: bool) -> Self {
        let now = Instant::now();
        Self {
            inner: Arc::new(Mutex::new(TraceInner {
                enabled,
                start: now,
                last: now,
                phases: Vec::new(),
            })),
        }
    }

    /// Marks the end of a startup phase.
    pub fn mark(&self, name: &'static str) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let at_ms = now.duration_since(inner.start).as_secs_f64() * 1000.0;
        let delta_ms = now.duration_since(inner.last).as_secs_f64() * 1000.0;
        inner.last = now;
        inner.phases.push(StartupPhase { name, at_ms, delta_ms });
        if inner.enabled {
            let line = format!("[startup] {name}: {at_ms:.1}ms (+{delta_ms:.1}ms)");
            eprintln!("{line}");
            ytm_log::info!("{line}");
        }
    }

    /// All recorded phases.
    pub fn timings(&self) -> Vec<StartupPhase> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner).phases.clone()
    }

    /// Re-emits phases recorded before the logger was available.
    pub fn replay_to_log(&self) {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if !inner.enabled {
            return;
        }
        for phase in &inner.phases {
            ytm_log::info!(
                "[startup] {}: {:.1}ms (+{:.1}ms)",
                phase.name,
                phase.at_ms,
                phase.delta_ms
            );
        }
    }
}

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// Print the version and exit.
    Version,
    /// Print help and exit.
    Help,
    /// Print the config path and exit.
    PrintConfigPath,
    /// Run the self-check and exit.
    Check,
    /// Run the native engine diagnostic for one track and exit.
    NativeCheck(Option<String>),
    /// Register this executable as the `ytmd://` handler.
    RegisterProtocol {
        /// Replace a handler owned by another app (explicit user consent).
        force: bool,
    },
    /// Remove our `ytmd://` registration (never removes a foreign handler).
    UnregisterProtocol,
    /// Run the application.
    Run(RunOptions),
}

/// Options for a normal run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    /// Full argv (including argv[0]).
    pub raw_args: Vec<String>,
    /// Tray-only start: window is created hidden.
    pub start_hidden: bool,
    /// Use the offline DemoApi/DemoPlayerBackend instead of the real parts.
    pub demo: bool,
}

/// Parses the full argv (including argv[0]).
///
/// `--version`, `--help`, `--print-config-path` and `--check` are handled before
/// single-instance so diagnostics work even while another copy runs. `--hidden` (or
/// `--start-hidden` / `--minimized`) starts tray-only; the persisted
/// `general.startMinimized` setting remains inert (D-007).
pub fn parse_cli(raw_args: &[String]) -> CliCommand {
    let args: Vec<&str> = raw_args.iter().skip(1).map(String::as_str).collect();
    let start_hidden =
        args.iter().any(|arg| matches!(*arg, "--hidden" | "--start-hidden" | "--minimized"));
    let demo = args.iter().any(|arg| matches!(*arg, "--demo" | "--offline"));
    if let Some(at) = args.iter().position(|arg| *arg == "--native-check") {
        let video = args.get(at + 1).filter(|arg| !arg.starts_with("--"));
        return CliCommand::NativeCheck(video.map(|video| (*video).to_owned()));
    }
    for arg in &args {
        match *arg {
            "--version" | "-V" => return CliCommand::Version,
            "--help" | "-h" => return CliCommand::Help,
            "--print-config-path" => return CliCommand::PrintConfigPath,
            "--check" => return CliCommand::Check,
            "--register-protocol" => {
                return CliCommand::RegisterProtocol { force: args.contains(&"--force-protocol") };
            }
            "--unregister-protocol" => return CliCommand::UnregisterProtocol,
            _ => {}
        }
    }
    CliCommand::Run(RunOptions { raw_args: raw_args.to_vec(), start_hidden, demo })
}

/// Result of the pre-window startup phase.
pub enum PrepareOutcome {
    /// This process was a second instance; arguments were forwarded and it should exit 0.
    Forwarded,
    /// Startup failed with a human-readable message.
    Failed(String),
    /// Ready to create the window.
    Ready(Box<PreparedStartup>),
}

/// Everything prepared before the first window is created.
pub struct PreparedStartup {
    /// Resolved user-data paths.
    pub paths: StorePaths,
    /// Settings store.
    pub store: SettingsStore,
    /// Runtime state store.
    pub state: StateStore,
    /// A one-time old-app settings import waiting for the user's answer.
    pub legacy_offer: Option<LegacyImportOffer>,
    /// Cached home page for the first frame.
    pub cached_home: Option<HomePage>,
    /// Tray-only start flag.
    pub start_hidden: bool,
    /// Full argv.
    pub raw_args: Vec<String>,
    /// Deep-link requests parsed from the initial command line.
    pub initial_requests: Vec<OsRequest>,
    /// Early single-instance lock.
    pub early_instance: Arc<SingleInstance>,
    /// Sink receiving early second-instance hand-offs.
    pub early_sink: RequestSink,
    /// Startup phase trace.
    pub trace: StartupTrace,
    /// Panic hook kept alive for the process lifetime.
    pub panic_hook: PanicHook,
}

/// Runs the pre-window startup sequence.
///
/// Forwarding is attempted before claiming the lock because `ytm-os`'s Unix claim
/// unlinks the socket path; probing first prevents a second process from stealing a
/// running instance's socket.
pub fn prepare_run(
    raw_args: Vec<String>,
    start_hidden: bool,
    trace: StartupTrace,
) -> PrepareOutcome {
    trace.mark("args");
    // 1. Single instance: forward first, then claim.
    let probe = SingleInstance::new();
    if probe.forward(&raw_args).is_ok() {
        trace.mark("single-instance-forward");
        return PrepareOutcome::Forwarded;
    }
    let early_sink = RequestSink::default();
    let instance = SingleInstance::new();
    if let Err(error) = instance.claim(&early_sink) {
        if probe.forward(&raw_args).is_ok() {
            trace.mark("single-instance-forward");
            return PrepareOutcome::Forwarded;
        }
        return PrepareOutcome::Failed(format!(
            "could not claim the single-instance lock: {error}"
        ));
    }
    let early_instance = Arc::new(instance);
    trace.mark("single-instance");

    // The build before the rename: hold its lock, then copy its data once.
    if !ytm_os::legacy_instance::hold_legacy_instance() {
        let message = "The earlier version of this app is still running. \
                       Quit it from its tray icon, then start Vyro again.";
        ytm_os::message_box::show_error("Vyro", message);
        return PrepareOutcome::Failed(message.into());
    }
    let migration = crate::migrate::first_start();
    if matches!(migration, crate::migrate::Outcome::Failed(_)) {
        ytm_os::message_box::show_error(
            "Vyro",
            "Your earlier settings could not be copied. Vyro starts with new settings \
             and tries again next time. Nothing was removed.",
        );
    }

    // 2. Settings.
    let paths = match StorePaths::discover(None) {
        Ok(paths) => paths,
        Err(error) => {
            return PrepareOutcome::Failed(format!("cannot resolve settings path: {error}"));
        }
    };
    trace.mark("paths");
    let store = match SettingsStore::load_with_version_lazy_secrets(paths.clone(), PRODUCT_VERSION)
    {
        Ok(store) => store,
        Err(error) => return PrepareOutcome::Failed(format!("cannot load settings: {error}")),
    };
    trace.mark("settings");

    // 3. Logging and panic hook (never before single-instance/settings).
    let logger = Logger::from_environment();
    let _ = ytm_log::set_global(logger.clone());
    let panic_hook = ytm_log::install_panic_hook(logger.clone());
    // Set before anything of the OS layer exists, and said first.
    let switches = ytm_os::switches::Switches::parse(&raw_args);
    ytm_os::switches::set(switches);
    ytm_log::info!("{}", switches.describe());
    ytm_log::info!("earlier data: {migration:?}");
    // Without a tray a hidden window could not be brought back.
    let start_hidden = start_hidden && !switches.no_tray;
    trace.replay_to_log();
    trace.mark("logging");

    // 5. State.
    let state = StateStore::load(store.clone());
    {
        let state_for_crash = state.clone();
        panic_hook.add_crash_callback(move || {
            state_for_crash.block_writes();
        });
    }
    trace.mark("state");

    // 6. Cached home snapshot (bounded, fail-open).
    let cached_home = HomeCache::new(paths.user_data().join(CACHE_FILE))
        .load_for_session(&Session::from_cookie_header(""));
    trace.mark("home-cache");

    // 7. Deep link(s) from this launch's argv.
    let launch = Launch::from_args(&raw_args);
    let initial_requests = launch.requests();

    PrepareOutcome::Ready(Box::new(PreparedStartup {
        paths,
        store,
        state,
        legacy_offer: None,
        cached_home,
        start_hidden,
        raw_args,
        initial_requests,
        early_instance,
        early_sink,
        trace,
        panic_hook,
    }))
}

/// Old-app settings found on first start, waiting for the user's answer.
#[derive(Debug, Clone)]
pub struct LegacyImportOffer {
    /// Old keys that would be copied, for the question dialog.
    pub keys: Vec<String>,
    /// The read-only parsed old settings file.
    pub legacy: V1Config,
}

/// Looks for a one-time old-app settings import offer.
///
/// Creates the `.first-run` marker on the first call (so the question is never asked
/// twice) and never writes to the old app's file. Returns `None` when no question is
/// needed.
pub fn detect_legacy_import(
    store: &SettingsStore,
    paths: &StorePaths,
) -> Result<Option<LegacyImportOffer>, String> {
    let _ = store;
    let import = V1Import::new(paths.clone());
    let first_run = import.claim_first_run().map_err(|error| error.to_string())?;
    if !first_run || !import.available() {
        return Ok(None);
    }
    let Some(legacy) = import.load().map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    let keys = import.preview().map_err(|error| error.to_string())?;
    if keys.is_empty() {
        return Ok(None);
    }
    Ok(Some(LegacyImportOffer { keys, legacy }))
}

/// Copies accepted old-app settings into the store; the old file is never written.
pub fn apply_legacy_import(
    store: &SettingsStore,
    offer: &LegacyImportOffer,
) -> Result<ImportSummary, String> {
    store.apply_v1_import(&offer.legacy).map_err(|error| error.to_string())
}

/// Resolves the config path for `--print-config-path`.
pub fn config_path() -> Result<PathBuf, String> {
    StorePaths::discover(None).map(|paths| paths.config_file()).map_err(|error| error.to_string())
}
