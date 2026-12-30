//! `ytm-app` — the `vyro` binary.
//!
//! Normal startup follows docs/ARCHITECTURE.md:
//! arguments, single instance/forwarding, settings, logging/panic hook, state and
//! the cached home snapshot, then the window. Network, integrations, tray and
//! updater start only after the first frame.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use ytm_ui::widgets::fonts::{TextMode, describe_text_mode, set_text_mode};

#[cfg(debug_assertions)]
use ytm_api::DemoApi;
use ytm_api::MusicApi;
use ytm_api::cache::HomeCache;
use ytm_api::client::{ClientConfig, InnerTubeClient};
use ytm_app::cache::CACHE_FILE;
#[cfg(debug_assertions)]
use ytm_app::controller::DemoHostControl;
use ytm_app::controller::{HostControl, NoSignInHost};
use ytm_app::engine::Player;
#[cfg(debug_assertions)]
use ytm_app::player::DemoPlayerBackend;
use ytm_app::runtime::{Runtime, RuntimeConfig};
use ytm_app::services::ServiceOptions;
#[cfg(debug_assertions)]
use ytm_app::session::NullSessionSink;
use ytm_app::session::{ClientSessionHook, ClientSink, PlayerSessionSink, SessionSink};
use ytm_app::shell::{EframeWindowBackend, mark_process_start, run_shell, run_shell_host};
use ytm_app::startup::{
    CliCommand, PRODUCT_VERSION, PrepareOutcome, PreparedStartup, StartupTrace, config_path,
    parse_cli, prepare_run,
};
use ytm_app::{ThreadTaskRunner, UiChannel};
use ytm_core::PlayerBackend;
use ytm_ui::{LoadedPage, Route, ThemeTokens, UiAction, UiEvent, ViewModel};

/// The executable name, as shipped by every installer (spec §1).
pub const EXECUTABLE_NAME: &str = "vyro";

/// The window/tray title string (spec §1).
pub const APP_TITLE: &str = "VYRO";

/// The `ytmd://` URL scheme registered with the OS.
pub const URL_SCHEME: &str = "ytmd";

/// Default teardown deadline.
/// A slow software-rendered frame (about 1 s on a loaded 2-core test host) must
/// be allowed to finish and reach the clean quit path; a truly stuck window
/// loop is still force-ended after 2 s.
const QUIT_BACKSTOP: Duration = Duration::from_millis(2000);
const QUIT_STALLED_EXIT: i32 = 70;
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

fn installer_target(
    arg: Option<std::ffi::OsString>,
) -> Result<std::path::PathBuf, ytm_core::CoreError> {
    match arg.filter(|value| !value.is_empty()) {
        Some(path) => Ok(std::path::PathBuf::from(path)),
        None => std::env::current_exe()
            .map_err(|error| ytm_core::CoreError::Backend(format!("current exe: {error}"))),
    }
}

fn run_installer_helper() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    let command = args.next()?.to_string_lossy().into_owned();
    let target_arg = args.next();
    match command.as_str() {
        "--ytm-installer-check-running" => Some(
            match installer_target(target_arg)
                .and_then(|target| ytm_os::running_instances_at(&target))
            {
                Ok(true) => ExitCode::from(2),
                Ok(false) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("{EXECUTABLE_NAME}: check running failed: {error}");
                    ExitCode::from(1)
                }
            },
        ),
        "--ytm-installer-close-running" => Some(
            match installer_target(target_arg).and_then(|target| {
                ytm_os::close_running_instances_at(&target, Duration::from_secs(10))
            }) {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => {
                    eprintln!("{EXECUTABLE_NAME}: VYRO did not close in time");
                    ExitCode::from(1)
                }
                Err(error) => {
                    eprintln!("{EXECUTABLE_NAME}: close running failed: {error}");
                    ExitCode::from(1)
                }
            },
        ),
        "--ytm-apply-update" => Some(apply_update_helper(target_arg, args.next())),
        "--ytm-installer-install-shortcut" => Some(install_shortcut_helper()),
        "--ytm-installer-remove-shortcut" => Some(match ytm_os::remove_start_menu_shortcut() {
            Ok(_) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{EXECUTABLE_NAME}: shortcut removal failed: {error}");
                ExitCode::from(1)
            }
        }),
        _ => None,
    }
}

/// Applies the staged update after the app process has exited, then starts the new build.
/// Used on Windows, where the running executable cannot be replaced in place.
fn apply_update_helper(
    staging_arg: Option<std::ffi::OsString>,
    install_arg: Option<std::ffi::OsString>,
) -> ExitCode {
    let Some(staging) = staging_arg.filter(|value| !value.is_empty()) else {
        return ExitCode::from(2);
    };
    let Some(install) = install_arg.filter(|value| !value.is_empty()) else {
        return ExitCode::from(2);
    };
    let staging_root = std::path::PathBuf::from(staging);
    let install_root = std::path::PathBuf::from(install);
    let mut config = ytm_update::UpdateConfig::from_environment();
    config.staging_root = staging_root;
    if let Ok(paths) = ytm_store::StorePaths::discover(None)
        && let Ok(store) =
            ytm_store::SettingsStore::load_with_version_lazy_secrets(paths, PRODUCT_VERSION)
    {
        config = ytm_app::services::resolve_update_config(config, &store);
    }
    config.install_root = Some(install_root.clone());
    // Give the parent time to finish its clean shutdown before trying to replace files.
    std::thread::sleep(Duration::from_millis(1200));
    let client = ytm_update::UpdateClient::new(config);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match client.install_pending_update() {
            Ok(installed) => {
                ytm_log::info!("installed staged update {} from helper", installed.version);
                let exe_name = std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.file_name().map(|name| name.to_owned()))
                    .unwrap_or_else(|| std::ffi::OsString::from(EXECUTABLE_NAME));
                let target = install_root.join(exe_name);
                let _ = std::process::Command::new(target)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                return ExitCode::SUCCESS;
            }
            Err(ytm_update::UpdateError::NoStagedUpdate) => return ExitCode::SUCCESS,
            Err(error) if std::time::Instant::now() < deadline => {
                let _ = error;
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(error) => {
                eprintln!("{EXECUTABLE_NAME}: update helper failed: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
}

/// The installer shows this helper's output, and the log keeps the reason afterwards.
fn install_shortcut_helper() -> ExitCode {
    let _ = ytm_log::set_global(ytm_log::Logger::from_environment());
    match ytm_os::install_start_menu_shortcut() {
        Ok(path) => {
            ytm_log::info!("Start menu shortcut created: {}", path.display());
            println!("Start menu shortcut: {}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            ytm_log::error!("Start menu shortcut failed: {error}");
            eprintln!("{EXECUTABLE_NAME}: shortcut install failed: {error}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    mark_process_start();
    // GUI-subsystem builds launched from Explorer have no valid stdio handles;
    // make them discard handles before any logging/panic path writes to them.
    // The player-script solver runs as a short-lived copy of this program; that
    // copy reads one job and exits before anything else starts.
    if let Some(code) = ytm_native_audio::run_solver_helper_if_asked() {
        return ExitCode::from(code);
    }
    ytm_os::stdio::ensure_stdio_handles();
    // Give taskbar grouping, toasts and media controls one application identity.
    let _ = ytm_os::set_app_user_model_id();
    // Installer/portable helper commands run before single-instance/UI setup.
    if let Some(code) = run_installer_helper() {
        return code;
    }
    ytm_app::crash::run_guarded(real_main)
}

fn real_main() -> ExitCode {
    // Deterministic hook for the pre-ready crash path (F343) in live tests.
    #[cfg(debug_assertions)]
    if env_flag("YTMD_TEST_PRE_READY_PANIC") {
        panic!("simulated pre-ready crash");
    }
    let raw_args: Vec<String> = std::env::args().collect();
    match parse_cli(&raw_args) {
        CliCommand::Version => {
            println!("{EXECUTABLE_NAME} {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        CliCommand::Help => {
            print_help();
            ExitCode::SUCCESS
        }
        CliCommand::PrintConfigPath => match config_path() {
            Ok(path) => {
                println!("{}", path.display());
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("cannot determine the settings path: {error}");
                ExitCode::FAILURE
            }
        },
        CliCommand::Check => match run_self_check() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("self check failed: {error}");
                ExitCode::FAILURE
            }
        },
        CliCommand::NativeCheck(video) => run_native_check_cli(video.as_deref()),
        CliCommand::RegisterProtocol { force } => {
            let executable = match std::env::current_exe() {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("cannot determine this executable: {error}");
                    return ExitCode::FAILURE;
                }
            };
            match ytm_os::ProtocolHandler::new().register_checked(&executable, force) {
                Ok(state) => {
                    if let Some(location) = state.location {
                        println!("ytmd:// registered: {}", location.display());
                    } else {
                        println!("ytmd:// registered");
                    }
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("could not register ytmd://: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        CliCommand::UnregisterProtocol => match ytm_os::ProtocolHandler::new().unregister() {
            Ok(_) => {
                println!("ytmd:// unregistered");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("could not unregister ytmd://: {error}");
                ExitCode::FAILURE
            }
        },
        CliCommand::Run(options) => {
            run_app(options.raw_args, options.start_hidden, options.demo || env_flag("YTMD_DEMO"))
        }
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}
/// Direct3D 11 is the default on Windows; see `ytm_app::graphics`.
const D3D11_BY_DEFAULT: bool = cfg!(windows);

/// Test-build-only loopback API override (never compiled into release builds).
fn api_client_config() -> ClientConfig {
    #[cfg(debug_assertions)]
    if let Some(url) =
        std::env::var("YTMD_API_BASE_URL").ok().filter(|value| !value.trim().is_empty())
    {
        return ClientConfig::default().with_loopback_test_base_url(url.trim());
    }
    ClientConfig::default()
}

/// Test-build-only switch to arm the companion authorization window at launch.
fn companion_auth_window_for_run() -> bool {
    #[cfg(debug_assertions)]
    {
        env_flag("YTMD_COMPANION_AUTH_WINDOW")
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

struct RuntimeParts {
    api: Arc<dyn MusicApi>,
    backend: Arc<dyn PlayerBackend>,
    session_sink: Arc<dyn SessionSink>,
    host: Arc<dyn HostControl>,
    client_hook: Option<Arc<ClientSessionHook>>,
    engine: Option<Arc<Player>>,
}

fn run_app(raw_args: Vec<String>, start_hidden: bool, demo: bool) -> ExitCode {
    if demo && !cfg!(debug_assertions) {
        eprintln!(
            "{EXECUTABLE_NAME}: --demo/--offline (and YTMD_DEMO) are disabled in release builds"
        );
        return ExitCode::from(2);
    }
    let trace = StartupTrace::from_env();
    let prepared = match prepare_run(raw_args, start_hidden, trace.clone()) {
        PrepareOutcome::Forwarded => return ExitCode::SUCCESS,
        PrepareOutcome::Failed(error) => {
            eprintln!("{EXECUTABLE_NAME}: {error}");
            return ExitCode::FAILURE;
        }
        PrepareOutcome::Ready(prepared) => *prepared,
    };
    let PreparedStartup {
        paths,
        store,
        state,
        legacy_offer,
        cached_home,
        start_hidden,
        raw_args: _raw_args,
        initial_requests,
        early_instance,
        early_sink,
        trace,
        panic_hook,
    } = prepared;

    // Pre-window startup install: only an already-staged, verified update is applied
    // here (no network). On Windows the post-exit helper applies the files and relaunches
    // the new build. Elsewhere the files are applied in place and the new build is started
    // directly. A failed install discards the marker and continues normal startup so a
    // stale marker can never cause an update loop.
    #[allow(unused_mut)]
    let mut startup_config = ytm_update::UpdateConfig::from_environment();
    #[cfg(target_os = "windows")]
    if startup_config.install_root.is_none()
        && let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        startup_config.install_root = Some(dir.to_path_buf());
    }
    let startup_updater = ytm_update::UpdateClient::new(startup_config);
    if startup_updater.disabled_reason().is_none()
        && startup_updater.pending_staged_update().is_some()
    {
        #[cfg(target_os = "windows")]
        {
            let config = startup_updater.config();
            let install_root = config.install_root.clone().or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
            });
            if let Some(install_root) = install_root {
                if ytm_app::services::spawn_update_helper(&config.staging_root, &install_root) {
                    return ExitCode::SUCCESS;
                }
                ytm_log::warn!("staged update helper could not be started; discarding it");
                startup_updater.discard_pending_update();
            } else {
                ytm_log::warn!("staged update has no install directory; discarding it");
                startup_updater.discard_pending_update();
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            match startup_updater.install_pending_update() {
                Ok(installed) => {
                    ytm_log::info!(
                        "installed staged update {} before window creation",
                        installed.version
                    );
                    let target = installed.install_dir.join(
                        std::env::current_exe()
                            .ok()
                            .and_then(|exe| exe.file_name().map(|name| name.to_owned()))
                            .unwrap_or_else(|| std::ffi::OsString::from(EXECUTABLE_NAME)),
                    );
                    let spawned = std::process::Command::new(target)
                        .args(std::env::args().skip(1))
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .is_ok();
                    if spawned {
                        return ExitCode::SUCCESS;
                    }
                    ytm_log::warn!(
                        "installed staged update but could not start the new build; continuing startup"
                    );
                }
                Err(error) => {
                    ytm_log::warn!(
                        "staged update could not be installed at startup: {error}; continuing"
                    );
                    startup_updater.discard_pending_update();
                }
            }
        }
    }

    let channel = UiChannel::new();
    let make_real_parts = || {
        let hook = ClientSessionHook::new();
        let client = Arc::new(InnerTubeClient::with_config(
            api_client_config(),
            None,
            Some(hook.callback()),
        ));
        hook.attach_client(&client);
        let api: Arc<dyn MusicApi> = client.clone();
        let client_hook = Some(hook);
        let engine = Player::native(api.clone(), Some(channel.clone()));
        engine.set_audio_settings(ytm_app::engine::AudioSettings::from_store(&store));
        // Until start-up has read the stored sign-in.
        engine.hold_play();
        engine
            .set_stop_marker_path(Some(paths.user_data().join(ytm_app::engine::NATIVE_STOP_FILE)));
        // Any request answered with a stop stops everything, and any stop
        // (a stored one included) holds every request.
        ytm_app::engine::link_client(&engine, &client);
        let client_sink = Arc::new(ClientSink::new(Arc::clone(&client)));
        let session_sink: Arc<dyn SessionSink> = Arc::new(PlayerSessionSink::new(
            client_sink as Arc<dyn SessionSink>,
            Arc::clone(&engine),
        ));
        let backend: Arc<dyn PlayerBackend> = engine.clone();
        let host: Arc<dyn HostControl> = Arc::new(NoSignInHost);
        RuntimeParts { api, backend, session_sink, host, client_hook, engine: Some(engine) }
    };
    #[cfg(debug_assertions)]
    let parts = if demo {
        RuntimeParts {
            api: Arc::new(DemoApi::new()),
            backend: Arc::new(DemoPlayerBackend::new()),
            session_sink: Arc::new(NullSessionSink),
            host: Arc::new(DemoHostControl),
            client_hook: None,
            engine: None,
        }
    } else {
        make_real_parts()
    };
    #[cfg(not(debug_assertions))]
    let parts = {
        let _ = demo;
        make_real_parts()
    };
    let RuntimeParts { api, backend, session_sink, host, client_hook, engine } = parts;
    let window_backend = Arc::new(EframeWindowBackend::new());
    let runner = Arc::new(ThreadTaskRunner);
    let home_cache = Some(HomeCache::new(paths.user_data().join(CACHE_FILE)));
    let service_options = ServiceOptions {
        os_executable: Some(std::env::current_exe().unwrap_or_default()),
        os_icons_dir: resolve_icons_dir(),
        request_sink: Some(early_sink.clone()),
        single_instance: Some(Arc::clone(&early_instance)),
        ..ServiceOptions::default()
    };
    // The demo player keeps its own made-up queue: no discovery there.
    let discovery = engine.clone().map(|engine| {
        let candidates = Arc::new(ytm_app::discover::fetch::ApiCandidates(Arc::clone(&api)));
        let mut options = ytm_app::discover::Options::new(
            paths.user_data().join(ytm_app::discover::DIR),
            candidates,
        );
        let book = engine.book();
        options.failures = Some(engine.failures());
        let stopping = Arc::clone(&engine);
        options.stop = Arc::new(move |kind| stopping.stop(kind));
        options.blocked = Arc::new(move || engine.stop_reason().is_some());
        (options, book)
    });
    let runtime_config = RuntimeConfig {
        api,
        backend,
        engine,
        store: store.clone(),
        state: state.clone(),
        session_sink,
        host,
        window: window_backend.clone(),
        channel,
        runner,
        home_cache,
        start_hidden,
        app_version: PRODUCT_VERSION.to_string(),
        service_options,
        restart_policy: Default::default(),
        early_instance: Some(Arc::clone(&early_instance)),
        request_sink: Some(early_sink),
        initial_requests,
        legacy_offer,
        force_terminate: None,
        panic_hook: Some(panic_hook),
    };
    // A scanner can hold a write for long: no caller waits for the disk.
    store.write_in_background(|error| ytm_log::warn!("could not save the settings: {error}"));
    let runtime = match Runtime::new(runtime_config) {
        Ok(runtime) => Arc::new(runtime),
        Err(error) => {
            eprintln!("{EXECUTABLE_NAME}: could not start: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.controller().attach_sidebar_cache(runtime.store().paths().user_data().join("sidebar"));
    if let Some((options, book)) = discovery {
        runtime.controller().attach_discovery(options, book);
    }
    if companion_auth_window_for_run() {
        runtime.services().set_companion_auth_window(true);
    }
    if let Some(hook) = &client_hook {
        hook.attach(runtime.controller().clone());
        // A sign-out that could not delete the browser profile finishes first.
        let _ = ytm_signin::profile::finish_removal(runtime.store().paths().user_data());
        #[cfg(target_os = "windows")]
        runtime.controller().expect_hidden_renewal();
        // Real client only: keep the verified sign-in across restarts.
        let vault = ytm_app::vault::SessionVault::new(runtime.store().clone());
        runtime.controller().set_session_vault(Arc::new(vault));
    }
    // The process ends here only when a quit has stalled.
    runtime.install_quit_backstop(QUIT_BACKSTOP, |_| ytm_os::end_process(QUIT_STALLED_EXIT));
    ytm_app::signals::install(Arc::clone(&runtime));

    let mut vm = ViewModel::new(ThemeTokens::dark());
    vm.set_high_contrast(ytm_os::prefers_high_contrast());
    if let Some(home) = cached_home {
        vm.apply_event(UiEvent::PageLoaded { route: Route::Home, page: LoadedPage::Home(home) });
    }
    let bounds = state.main_window_bounds(&[]);
    let maximized = state.read().window_maximized;
    let mut viewport = egui::ViewportBuilder::default()
        .with_min_inner_size([156.0, 180.0])
        .with_decorations(false)
        .with_visible(!start_hidden)
        .with_title(APP_TITLE);
    #[cfg(not(target_os = "windows"))]
    {
        viewport = viewport
            .with_inner_size([bounds.width as f32, bounds.height as f32])
            .with_position([bounds.x as f32, bounds.y as f32]);
        if maximized {
            viewport = viewport.with_maximized(true);
        }
    }
    #[cfg(target_os = "windows")]
    {
        // Windows stores window bounds as physical pixels; the shell applies them
        // on the first frame once the monitor scale factor is known.
        let _ = (bounds, maximized);
        viewport = viewport.with_inner_size([1280.0, 720.0]);
    }
    let graphics = ytm_app::graphics::plan(
        paths.user_data(),
        &std::env::args().collect::<Vec<_>>(),
        store.get_string(ytm_app::graphics::SETTING).as_deref(),
        D3D11_BY_DEFAULT,
        ytm_host::available,
    );
    if graphics.notice {
        vm.apply_event(UiEvent::Toast(ytm_ui::Toast::info(ytm_app::graphics::NOTICE)));
    }
    // Before any font is installed: the atlas depends on it.
    let text_mode = if std::env::args().any(|arg| arg == "--text-mode=legacy")
        || std::env::var("YTM_TEXT_MODE").is_ok_and(|mode| mode == "legacy")
    {
        TextMode::Legacy
    } else {
        TextMode::Sharp
    };
    let corrects = text_mode == TextMode::Sharp
        && ytm_app::graphics::painter_corrects_text(
            graphics.d3d11,
            ytm_host::text_shader_available,
        );
    set_text_mode(text_mode, corrects);
    ytm_host::set_text_correction(corrects);
    ytm_log::info!("{}", describe_text_mode());
    trace.mark("window-config");
    let result = if graphics.d3d11 {
        run_shell_host(runtime.clone(), vm, Arc::clone(&window_backend), viewport, trace.clone())
    } else {
        let options = eframe::NativeOptions {
            viewport,
            renderer: eframe::Renderer::Glow,
            persist_window: false,
            ..Default::default()
        };
        run_shell(runtime.clone(), vm, Arc::clone(&window_backend), options, trace.clone())
            .map_err(|error| error.to_string())
    };
    // The window never came up: start again, on OpenGL because of the marker.
    if graphics.d3d11 && result.is_err() {
        runtime.request_restart();
    }
    runtime.note_exit("loop_returned");
    let session_end = runtime.session_end_requested();
    let timeout = if session_end {
        // Windows shutdown/logoff must never be held up by the normal teardown budget;
        // state/settings/logger are already flushed, and the stored sign-in has its
        // own limit inside `shutdown`.
        Duration::from_millis(200)
    } else {
        std::env::var("YTMD_SHUTDOWN_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_SHUTDOWN_TIMEOUT)
    };
    let restart = runtime.restart_requested();
    let watch = ytm_app::watchdog::ui("quit");
    let report = runtime.shutdown(timeout);
    drop(watch);
    trace.mark("shutdown");
    if report.timed_out {
        eprintln!("shutdown timed out after {timeout:?}: {} task(s) still running", report.pending);
    }
    if restart
        && !session_end
        && let Ok(exe) = std::env::current_exe()
    {
        let _ = std::process::Command::new(exe)
            .args(std::env::args().skip(1))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    let code = match result {
        Ok(()) => i32::from(runtime.lifecycle().is_crashed()),
        Err(error) => {
            eprintln!("{EXECUTABLE_NAME}: window loop failed: {error}");
            1
        }
    };
    if let Some(logger) = ytm_log::global() {
        let _ = logger.flush();
    }
    // Everything that must survive is on disk. Dropping the runtime would join
    // threads that may be waiting on the network or a device.
    ytm_os::end_process(code)
}

/// `--native-check [video id]`: one signed-out pass through the native engine.
fn run_native_check_cli(video: Option<&str>) -> ExitCode {
    let Some(logs) = ytm_log::paths::LogPaths::discover() else {
        eprintln!("{EXECUTABLE_NAME}: no log folder");
        return ExitCode::FAILURE;
    };
    let mut options = ytm_native_audio::check::CheckOptions::new(video, logs.directory());
    options.stop_file = ytm_store::StorePaths::discover(None)
        .ok()
        .map(|paths| paths.user_data().join(ytm_app::engine::NATIVE_STOP_FILE));
    match ytm_native_audio::check::run_native_check(options) {
        Ok(report) => {
            println!("{}\n{}\nReport: {}", report.text, report.verdict, report.path.display());
            if report.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Err(error) => {
            eprintln!("{EXECUTABLE_NAME}: couldn't write the report: {error}");
            ExitCode::FAILURE
        }
    }
}

fn resolve_icons_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("YTMD_ICONS_DIR").filter(|value| !value.is_empty()) {
        let path = std::path::PathBuf::from(dir);
        if path.is_dir() {
            return Some(path);
        }
    }
    let exe_dir =
        std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()));
    let mut candidates = Vec::new();
    #[cfg(debug_assertions)]
    candidates
        .push(std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/icons")));
    if let Some(dir) = exe_dir {
        candidates.extend([dir.join("assets/icons"), dir.join("icons"), dir.join("assets")]);
    }
    candidates.push(std::path::PathBuf::from("assets/icons"));
    candidates.into_iter().find(|path| path.is_dir())
}

fn print_help() {
    println!(
        "{APP_TITLE} {version}\n\
         \n\
         USAGE:\n  \
         {EXECUTABLE_NAME} [--hidden] [--demo] [--help|--version|--check|--print-config-path]\n\
         {EXECUTABLE_NAME} --native-check [video id]\n\
         \n\
         OPTIONS:\n  \
         -h, --help              print this help\n  \
         -V, --version           print the version\n  \
         --print-config-path     print the settings file that will be used\n  \
         --check                 load settings and report what would start\n  \
         --register-protocol     register this executable for ytmd:// (opt-in)\n  \
         --force-protocol        with --register-protocol, replace another app's handler\n  \
         --unregister-protocol   remove our ytmd:// handler (never a foreign one)\n  \
         --hidden                start tray-only (window hidden)\n  \
         --native-check [id]     play one track signed out and write a report\n  \
         --no-taskbar            leave out the taskbar buttons and progress\n  \
         --no-media-controls     leave out the system media controls\n  \
         --no-tray               leave out the tray icon; closing quits\n  \
         --no-notifications      leave out song notifications\n  \
         --demo                  use sample data and a demo player without connecting to YouTube\n  \
         \n\
         SCHEMES:\n  \
         {URL_SCHEME}://              external deep links (ytmd://play/<videoId>[/<playlistId>])\n",
        version = env!("CARGO_PKG_VERSION")
    );
}

/// Loads the settings the way the app would, without opening a window.
fn run_self_check() -> Result<(), Box<dyn std::error::Error>> {
    let paths = ytm_store::StorePaths::discover(None)?;
    println!("settings: {}", paths.config_file().display());

    let store = ytm_store::SettingsStore::load_with_version(paths, PRODUCT_VERSION)?;
    println!("schema version: {}", store.get_number("metadata.version").unwrap_or(1));
    println!("zoom: {}%", store.get_number("appearance.zoom").unwrap_or(100));
    println!("secrets: {}", store.secrets().describe());

    let platform = ytm_os::Platform::current();
    println!("platform: {platform:?}");
    println!("auto update: {}", platform.supports_auto_update());
    println!("enhanced media: {}", platform.supports_enhanced_media());
    Ok(())
}

#[allow(dead_code)]
fn _action_used(_: UiAction) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_strings_are_pinned() {
        assert_eq!(EXECUTABLE_NAME, "vyro");
        assert_eq!(APP_TITLE, "VYRO");
        assert_eq!(URL_SCHEME, "ytmd");
    }
}
