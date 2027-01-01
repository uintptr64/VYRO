mod common;

use std::process::Child;
#[cfg(unix)]
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use common::{
    FakeHost, RecordingSink, RecordingWindowBackend, TempDir, TestApi, TestPlayer, wait_until,
};
use ytm_app::controller::HostControl;
use ytm_app::lifecycle::{CloseDecision, Lifecycle, LifecycleConfig, WindowCommand};
use ytm_app::runtime::{Runtime, RuntimeConfig};
use ytm_app::services::ServiceOptions;
use ytm_app::{NullSessionSink, ThreadTaskRunner, UiChannel};
use ytm_core::{CoreError, Integration, NavigateTarget, PlayerBackend};
use ytm_os::Launch;
use ytm_os::deeplink::DeepLink;
use ytm_state::StateStore;
use ytm_store::{SettingsStore, StorePaths};
use ytm_ui::{PlayerAvailability, Route, UiEvent, WindowState};

const WAIT: Duration = Duration::from_secs(4);

fn lifecycle_fixture(
    start_hidden: bool,
) -> (TempDir, SettingsStore, StateStore, Arc<RecordingWindowBackend>, UiChannel, Lifecycle) {
    let dir = TempDir::new("lifecycle");
    let store = SettingsStore::load(StorePaths::from_user_data(dir.path())).expect("store");
    let state = StateStore::load(store.clone());
    let window = Arc::new(RecordingWindowBackend::new());
    let channel = UiChannel::new();
    let lifecycle = Lifecycle::new(LifecycleConfig {
        store: store.clone(),
        state: state.clone(),
        backend: window.clone(),
        channel: channel.clone(),
        start_hidden,
        app_version: ytm_store::DEFAULT_APP_VERSION.to_string(),
    });
    (dir, store, state, window, channel, lifecycle)
}

#[test]
fn tray_only_start_close_to_tray_and_window_recreation() {
    let (_dir, store, state, window, channel, lifecycle) = lifecycle_fixture(true);
    let snapshot = lifecycle.snapshot();
    assert!(!snapshot.visible, "tray-only start must begin hidden");
    assert!(snapshot.window_alive);

    lifecycle.on_tray_click();
    assert!(lifecycle.is_visible());
    assert!(window.commands().contains(&WindowCommand::Show));

    store
        .set("general.hideToTrayOnClose", serde_json::Value::Bool(true))
        .expect("set hide-to-tray");
    let bounds = ytm_core::Rect { x: 10, y: 20, width: 800, height: 600 };
    assert_eq!(lifecycle.request_close(Some(bounds), Some(true)), CloseDecision::HideToTray);
    assert!(!lifecycle.is_visible());
    assert!(lifecycle.snapshot().hidden_to_tray);
    assert_eq!(state.read().window_bounds, Some(bounds));
    assert!(state.read().window_maximized);
    assert!(window.commands().contains(&WindowCommand::Hide));

    lifecycle.on_tray_click();
    assert!(lifecycle.is_visible());
    assert!(!lifecycle.snapshot().hidden_to_tray);

    // A destroyed window is recreated from the tray.
    lifecycle.window_destroyed();
    assert!(!lifecycle.window_alive());
    let recreated = lifecycle.show_window();
    assert!(recreated);
    assert_eq!(lifecycle.recreations(), 1);
    assert!(window.commands().contains(&WindowCommand::Recreate));

    // With hide-to-tray off, close quits.
    store
        .set("general.hideToTrayOnClose", serde_json::Value::Bool(false))
        .expect("clear hide-to-tray");
    assert_eq!(lifecycle.request_close(None, None), CloseDecision::Close);
    assert!(!lifecycle.window_alive());
    assert!(window.commands().contains(&WindowCommand::Close));

    // Window state events are emitted on changes.
    let events = channel.drain();
    assert!(events.iter().any(|event| matches!(event, UiEvent::WindowState(_))));
}

#[test]
fn always_on_top_and_window_flags_update_the_view_model_events() {
    let (_dir, _store, state, window, channel, lifecycle) = lifecycle_fixture(false);
    lifecycle.set_always_on_top(true);
    assert!(lifecycle.window_state().always_on_top);
    assert!(window.commands().contains(&WindowCommand::SetAlwaysOnTop(true)));
    lifecycle.toggle_maximize();
    assert!(lifecycle.window_state().maximized);
    assert!(state.read().window_maximized);
    assert!(window.commands().contains(&WindowCommand::ToggleMaximize));
    lifecycle.minimize();
    assert!(window.commands().contains(&WindowCommand::Minimize));
    lifecycle.set_fullscreen(true);
    lifecycle.set_focused(false);
    let events = channel.drain();
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::WindowState(WindowState { always_on_top: true, .. })
    )));
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::WindowState(WindowState { fullscreen: true, .. })
        ))
    );

    lifecycle.request_quit();
    assert!(window.commands().contains(&WindowCommand::Close));
}

#[test]
fn data_from_a_higher_old_number_is_taken_over_without_a_changelog() {
    let (_dir, store, _state, _window, _channel, lifecycle) = lifecycle_fixture(false);
    let version = |text: &str| serde_json::Value::String(text.into());
    store.set("metadata.appVersion", version("99.1.0")).expect("set higher version");
    assert!(!lifecycle.maybe_open_changelog());
    assert!(!lifecycle.changelog_visible());
    assert_ne!(store.get_string("metadata.appVersion").as_deref(), Some("99.1.0"));
}

#[test]
fn changelog_opens_only_when_the_stored_version_differs() {
    let (_dir, store, _state, _window, _channel, lifecycle) = lifecycle_fixture(false);
    assert!(!lifecycle.maybe_open_changelog());
    store
        .set("metadata.appVersion", serde_json::Value::String("0.0.1".into()))
        .expect("set old app version");
    assert!(lifecycle.maybe_open_changelog());
    assert!(lifecycle.changelog_visible());
    lifecycle.close_changelog();
    assert!(!lifecycle.changelog_visible());
    assert_eq!(
        store.get_string("metadata.appVersion").as_deref(),
        Some(ytm_store::DEFAULT_APP_VERSION)
    );
}

struct RuntimeFixture {
    _dir: TempDir,
    runtime: Arc<Runtime>,
    player: Arc<TestPlayer>,
    api: Arc<TestApi>,
    window: Arc<RecordingWindowBackend>,
    store: SettingsStore,
    state: StateStore,
}

fn runtime_fixture(
    name: &'static str,
    start_hidden: bool,
    initial_requests: Vec<ytm_os::OsRequest>,
    extra: Vec<Arc<dyn Integration>>,
    force_terminate: Option<Arc<dyn Fn() + Send + Sync>>,
) -> RuntimeFixture {
    let fixture = (name, start_hidden, initial_requests, extra, force_terminate);
    runtime_fixture_owning(fixture, None)
}

type FixtureParts = (
    &'static str,
    bool,
    Vec<ytm_os::OsRequest>,
    Vec<Arc<dyn Integration>>,
    Option<Arc<dyn Fn() + Send + Sync>>,
);

fn runtime_fixture_owning(
    (name, start_hidden, initial_requests, extra, force_terminate): FixtureParts,
    early_instance: Option<Arc<ytm_os::SingleInstance>>,
) -> RuntimeFixture {
    let dir = TempDir::new(name);
    let store = SettingsStore::load(StorePaths::from_user_data(dir.path())).expect("store");
    let state = StateStore::load(store.clone());
    let api = TestApi::new();
    let player = TestPlayer::new();
    let window = Arc::new(RecordingWindowBackend::new());
    let channel = UiChannel::new();
    let service_options =
        ServiceOptions { enable_os: false, extra_integrations: extra, ..ServiceOptions::default() };
    let runtime = Runtime::new(RuntimeConfig {
        api: api.clone() as Arc<dyn ytm_api::MusicApi>,
        backend: player.clone() as Arc<dyn PlayerBackend>,
        engine: None,
        store: store.clone(),
        state: state.clone(),
        session_sink: Arc::new(NullSessionSink),
        host: FakeHost::new() as Arc<dyn HostControl>,
        window: window.clone(),
        channel,
        runner: Arc::new(ThreadTaskRunner),
        home_cache: None,
        start_hidden,
        app_version: ytm_store::DEFAULT_APP_VERSION.to_string(),
        service_options,
        restart_policy: Default::default(),
        early_instance,
        initial_requests,
        request_sink: None,
        legacy_offer: None,
        force_terminate,
        panic_hook: None,
    })
    .expect("runtime");
    RuntimeFixture { _dir: dir, runtime: Arc::new(runtime), player, api, window, store, state }
}

#[test]
fn deep_links_work_on_start_and_while_running() {
    let launch = Launch::from_args(["vyro", "ytmd://play/startVid/PLstart"]);
    let fixture = runtime_fixture("deeplink", true, launch.requests(), Vec::new(), None);
    fixture.runtime.start_deferred();
    assert!(wait_until(WAIT, || fixture.player.executed().iter().any(|command| matches!(
        command,
        ytm_core::Command::Navigate(NavigateTarget { video_id, playlist_id, as_video: false })
            if video_id == "startVid" && playlist_id.as_deref() == Some("PLstart")
    ))));
    // A second launch shows the tray-only window.
    assert!(!fixture.runtime.lifecycle().is_visible());
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SecondInstance(Launch::default()));
    assert!(fixture.runtime.lifecycle().is_visible());

    // A deep link arriving while running navigates immediately.
    let link = DeepLink::parse("ytmd://play/runVid/PLrun").expect("link");
    fixture.runtime.handle_os_request(ytm_os::OsRequest::DeepLink(link));
    assert!(wait_until(WAIT, || fixture.player.executed().iter().any(|command| matches!(
        command,
        ytm_core::Command::Navigate(NavigateTarget { video_id, playlist_id, as_video: false })
            if video_id == "runVid" && playlist_id.as_deref() == Some("PLrun")
    ))));
    let report = fixture.runtime.shutdown(Duration::from_secs(3));
    assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
}

#[test]
fn installer_quit_requests_normal_quit_and_shutdown_saves_state_and_stops_player() {
    let fixture = runtime_fixture("installer-quit", false, Vec::new(), Vec::new(), None);
    fixture.state.update(ytm_state::StateUpdate::new().window_bounds(ytm_core::Rect {
        x: 7,
        y: 8,
        width: 900,
        height: 620,
    }));
    fixture.store.set("appearance.themeMode", serde_json::Value::String("light".into())).unwrap();
    ytm_core::testing::block_on(fixture.player.start()).expect("start test player");
    assert!(fixture.player.is_started());

    fixture.runtime.handle_os_request(ytm_os::OsRequest::InstallerQuit);
    assert!(fixture.runtime.quit_requested(), "installer quit must request a clean quit");
    assert!(fixture.window.commands().contains(&WindowCommand::Close));
    assert!(!fixture.runtime.lifecycle().window_alive());

    let report = fixture.runtime.shutdown(Duration::from_secs(2));
    assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
    assert!(report.state_written, "state must be saved: {report:?}");
    assert!(report.settings_written, "settings must be saved: {report:?}");
    assert!(!fixture.state.is_stale());
    assert!(fixture.store.get("state.windowBounds").is_some());
    assert!(!fixture.player.is_started(), "shutdown must stop the player host");
}

struct HungIntegration {
    name: &'static str,
    enabled: AtomicBool,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl HungIntegration {
    fn new(release: Arc<(Mutex<bool>, Condvar)>) -> Arc<Self> {
        Arc::new(Self { name: "hung-integration", enabled: AtomicBool::new(false), release })
    }
}

impl Integration for HungIntegration {
    fn name(&self) -> &'static str {
        self.name
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    fn enable(&self) -> Result<(), CoreError> {
        self.enabled.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn disable(&self) -> Result<(), CoreError> {
        let (lock, cv) = &*self.release;
        let mut released = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*released {
            released = cv.wait(released).unwrap_or_else(PoisonError::into_inner);
        }
        self.enabled.store(false, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn shutdown_times_out_on_a_hung_integration_but_flushes_state_and_kills_children() {
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let hung = HungIntegration::new(Arc::clone(&release));
    let killed = Arc::new(AtomicBool::new(false));
    let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    #[cfg(unix)]
    {
        let spawned = ProcessCommand::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep child");
        *child.lock().unwrap() = Some(spawned);
    }
    let child_for_hook = Arc::clone(&child);
    let killed_for_hook = Arc::clone(&killed);
    let force: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Some(mut process) =
            child_for_hook.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            let _ = process.kill();
            let _ = process.wait();
            killed_for_hook.store(true, Ordering::SeqCst);
        }
    });
    let fixture = runtime_fixture(
        "shutdown-hung",
        false,
        Vec::new(),
        vec![hung as Arc<dyn Integration>],
        Some(force),
    );
    fixture.state.update(ytm_state::StateUpdate::new().window_bounds(ytm_core::Rect {
        x: 12,
        y: 34,
        width: 900,
        height: 700,
    }));
    let asked = std::time::Instant::now();
    let report = fixture.runtime.shutdown(Duration::from_millis(200));
    assert!(asked.elapsed() < Duration::from_secs(1), "a hung part held up the quit");
    assert!(report.timed_out, "hung integration should time out: {report:?}");
    assert!(report.state_written, "state must be flushed before teardown: {report:?}");
    assert!(report.pending >= 1);
    assert!(!fixture.state.is_stale());
    assert!(fixture.store.get("state.windowBounds").is_some());
    #[cfg(unix)]
    {
        assert!(killed.load(Ordering::SeqCst), "force_terminate must kill the child process");
        assert!(child.lock().unwrap().is_none());
    }
    // Let the hung disable thread finish so the test process stays clean.
    {
        let (lock, cv) = &*release;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cv.notify_all();
    }
    std::thread::sleep(Duration::from_millis(30));
}

#[test]
fn clean_shutdown_reports_no_timeout_and_flushes_state() {
    let fixture = runtime_fixture("shutdown-clean", false, Vec::new(), Vec::new(), None);
    fixture.state.update(ytm_state::StateUpdate::new().window_bounds(ytm_core::Rect {
        x: 1,
        y: 2,
        width: 640,
        height: 480,
    }));
    let report = fixture.runtime.shutdown(Duration::from_secs(3));
    assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
    assert!(report.state_written);
    assert_eq!(report.pending, 0);
    assert!(fixture.store.get("state.windowBounds").is_some());
    let _ = fixture.api;
    let _ = fixture.window;
}

#[test]
fn session_ending_flushes_without_killing_the_player_or_quitting() {
    use std::sync::atomic::AtomicUsize;
    let kills = Arc::new(AtomicUsize::new(0));
    let kills_hook = Arc::clone(&kills);
    let force: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        kills_hook.fetch_add(1, Ordering::SeqCst);
    });
    let fixture = runtime_fixture("session-ending", false, Vec::new(), Vec::new(), Some(force));
    fixture.state.update(ytm_state::StateUpdate::new().window_bounds(ytm_core::Rect {
        x: 1,
        y: 2,
        width: 640,
        height: 480,
    }));
    fixture.store.set("appearance.themeMode", serde_json::Value::String("light".into())).unwrap();
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SessionEnding);
    assert!(!fixture.state.is_stale(), "session ending must flush state");
    assert!(fixture.store.get("state.windowBounds").is_some());
    assert_eq!(kills.load(Ordering::SeqCst), 0, "ending must not stop the player yet");
    assert!(!fixture.runtime.quit_requested(), "ending must not quit yet");
    assert!(fixture.runtime.session_terminating());
    assert!(!fixture.runtime.session_end_requested());
    assert!(!fixture.player.executed().contains(&ytm_core::Command::Play));
    // Repeating the request is idempotent and still does not kill or quit.
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SessionEnding);
    assert_eq!(kills.load(Ordering::SeqCst), 0);
    assert!(!fixture.runtime.quit_requested());
    let report = fixture.runtime.shutdown(Duration::from_secs(2));
    assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
}

#[test]
fn session_end_flushes_kills_immediately_quits_and_is_idempotent() {
    use std::sync::atomic::AtomicUsize;
    let kills = Arc::new(AtomicUsize::new(0));
    let kills_hook = Arc::clone(&kills);
    let force: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        kills_hook.fetch_add(1, Ordering::SeqCst);
    });
    let fixture = runtime_fixture("session-end", false, Vec::new(), Vec::new(), Some(force));
    fixture.state.update(ytm_state::StateUpdate::new().window_bounds(ytm_core::Rect {
        x: 3,
        y: 4,
        width: 800,
        height: 600,
    }));
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SessionEnd);
    assert!(!fixture.state.is_stale(), "session end must flush state before exiting");
    assert!(fixture.store.get("state.windowBounds").is_some());
    assert_eq!(kills.load(Ordering::SeqCst), 1, "session end must force-terminate the host");
    assert!(fixture.runtime.quit_requested(), "session end must request an immediate quit");
    assert!(fixture.runtime.session_end_requested());
    assert!(fixture.runtime.session_terminating());
    // Repeated end requests must not kill repeatedly or block.
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SessionEnd);
    assert_eq!(kills.load(Ordering::SeqCst), 1);
    assert!(fixture.runtime.quit_requested());
    let report = fixture.runtime.shutdown(Duration::from_millis(250));
    assert!(report.state_written, "state must remain flushed: {report:?}");
}

#[test]
fn session_end_still_terminates_and_quits_when_state_flush_is_blocked() {
    use std::sync::atomic::AtomicUsize;
    let kills = Arc::new(AtomicUsize::new(0));
    let kills_hook = Arc::clone(&kills);
    let force: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        kills_hook.fetch_add(1, Ordering::SeqCst);
    });
    let fixture =
        runtime_fixture("session-end-blocked", false, Vec::new(), Vec::new(), Some(force));
    fixture.state.block_writes();
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SessionEnd);
    assert_eq!(kills.load(Ordering::SeqCst), 1);
    assert!(fixture.runtime.quit_requested());
    assert!(fixture.runtime.session_end_requested());
    let _ = fixture.runtime.shutdown(Duration::from_millis(200));
}

#[test]
fn system_suspend_flushes_without_quitting_and_resume_resets_the_player_connection() {
    use std::sync::atomic::AtomicUsize;
    let kills = Arc::new(AtomicUsize::new(0));
    let kills_hook = Arc::clone(&kills);
    let force: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        kills_hook.fetch_add(1, Ordering::SeqCst);
    });
    let fixture = runtime_fixture("system-suspend", false, Vec::new(), Vec::new(), Some(force));
    fixture.state.update(ytm_state::StateUpdate::new().window_bounds(ytm_core::Rect {
        x: 5,
        y: 6,
        width: 700,
        height: 500,
    }));
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SystemSuspend);
    assert!(!fixture.state.is_stale(), "suspend must flush state quickly");
    assert!(fixture.store.get("state.windowBounds").is_some());
    assert_eq!(kills.load(Ordering::SeqCst), 0, "suspend must not stop the player");
    assert!(!fixture.runtime.quit_requested(), "suspend must not quit");
    assert!(!fixture.runtime.lifecycle().is_crashed(), "suspend is not a crash");
    // Duplicate suspend is idempotent while already suspended.
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SystemSuspend);
    assert!(!fixture.runtime.quit_requested());
    assert_eq!(fixture.player.resume_calls(), 0);

    fixture.runtime.handle_os_request(ytm_os::OsRequest::SystemResume);
    assert_eq!(fixture.player.resume_calls(), 1, "resume must notify the player backend");
    assert!(!fixture.runtime.quit_requested(), "resume must not quit");
    assert!(!fixture.runtime.lifecycle().is_crashed(), "resume is not a crash");
    assert_eq!(kills.load(Ordering::SeqCst), 0);
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SystemResume);
    assert_eq!(fixture.player.resume_calls(), 2, "a repeated resume resets safely");
    assert!(!fixture.runtime.lifecycle().is_crashed());
    let report = fixture.runtime.shutdown(Duration::from_secs(2));
    assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
}

#[test]
fn runtime_start_hidden_is_reflected_in_lifecycle_and_second_launch_shows_it() {
    let fixture = runtime_fixture("tray-runtime", true, Vec::new(), Vec::new(), None);
    assert!(!fixture.runtime.lifecycle().is_visible());
    fixture.runtime.handle_os_request(ytm_os::OsRequest::TrayIconClicked);
    assert!(fixture.runtime.lifecycle().is_visible());
    let _ = fixture.runtime.shutdown(Duration::from_secs(2));
    let _ = fixture.player;
    let _ = fixture.api;
    let _ = fixture.window;
    let _ = fixture.store;
    let _ = fixture.state;
    let _ = (
        Route::Home,
        PlayerAvailability::Idle,
        RecordingSink::new(),
        ytm_app::DemoHostControl,
        ytm_app::UiChannel::new(),
    );
}

#[test]
fn resume_restores_last_track_after_first_frame_and_honours_paused_setting() {
    let fixture = runtime_fixture("resume-paused", false, Vec::new(), Vec::new(), None);
    fixture.state.set_last_track("resumeVid", "PLresume");
    fixture.runtime.start_deferred();
    assert!(wait_until(WAIT, || fixture.player.executed().iter().any(|command| matches!(
        command,
        ytm_core::Command::Navigate(NavigateTarget { video_id, playlist_id, as_video: false })
            if video_id == "resumeVid" && playlist_id.as_deref() == Some("PLresume")
    ))));
    std::thread::sleep(Duration::from_millis(50));
    assert!(!fixture.player.executed().contains(&ytm_core::Command::Play));
    let _ = fixture.runtime.shutdown(Duration::from_secs(2));

    let fixture = runtime_fixture("resume-playing", false, Vec::new(), Vec::new(), None);
    fixture
        .store
        .set("playback.continueWhereYouLeftOffPaused", serde_json::Value::Bool(false))
        .expect("set paused false");
    fixture.state.set_last_track("resumeVid2", "");
    fixture.runtime.start_deferred();
    assert!(wait_until(WAIT, || {
        let executed = fixture.player.executed();
        executed.iter().any(|command| matches!(
            command,
            ytm_core::Command::Navigate(NavigateTarget { video_id, .. }) if video_id == "resumeVid2"
        )) && executed.contains(&ytm_core::Command::Play)
    }));
    let _ = fixture.runtime.shutdown(Duration::from_secs(2));
}

#[test]
fn crash_screen_state_can_be_entered_and_cleared() {
    let (_dir, store, state, _window, _channel, lifecycle) = lifecycle_fixture(false);
    let runtime_fixture = runtime_fixture("crash-screen", false, Vec::new(), Vec::new(), None);
    runtime_fixture.runtime.handle_panic("boom");
    assert!(runtime_fixture.runtime.lifecycle().is_crashed());
    assert_eq!(runtime_fixture.runtime.lifecycle().crash_message().as_deref(), Some("boom"));
    assert!(runtime_fixture.state.is_blocked(), "crash must block state writes");
    let report = runtime_fixture.runtime.shutdown(Duration::from_secs(2));
    assert!(!report.state_written, "blocked state writes must not be reported written");
    runtime_fixture.runtime.lifecycle().clear_crash_screen();
    assert!(!runtime_fixture.runtime.lifecycle().is_crashed());
    let _ = (store, state, lifecycle);
}

/// A secret store that is slow to write and notes what was on disk by then.
struct SlowKeyring {
    dir: std::path::PathBuf,
    writing: Arc<AtomicBool>,
    files_were_saved: Arc<AtomicBool>,
    written: Arc<AtomicBool>,
}

impl ytm_store::KeyringBackend for SlowKeyring {
    fn probe(&self) -> bool {
        true
    }

    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        if !self.writing.swap(true, Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1500));
            let saved = std::fs::read_dir(&self.dir).into_iter().flatten().flatten().any(|file| {
                std::fs::read_to_string(file.path())
                    .is_ok_and(|text| text.contains("demo_last_track"))
            });
            self.files_were_saved.store(saved, Ordering::SeqCst);
            self.written.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// A signed-in runtime whose first write to the secret store is still under way.
fn storing_a_sign_in(name: &'static str) -> (RuntimeFixture, Arc<AtomicBool>, Arc<AtomicBool>) {
    let fixture = runtime_fixture(name, false, Vec::new(), Vec::new(), None);
    let (writing, saved) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let written = Arc::new(AtomicBool::new(false));
    let keyring = SlowKeyring {
        dir: fixture._dir.path().to_path_buf(),
        writing: Arc::clone(&writing),
        files_were_saved: Arc::clone(&saved),
        written: Arc::clone(&written),
    };
    let secrets = ytm_store::Secrets::discover_with(Default::default(), Box::new(keyring), false);
    let controller = fixture.runtime.controller();
    controller
        .set_session_vault(Arc::new(ytm_app::vault::SessionVault::with_secrets(Arc::new(secrets))));
    let session = ytm_api::Session::from_cookie_header("SAPISID=synthetic");
    fixture.api.set_session_verification(
        &session,
        Ok(ytm_api::AccountState::SignedIn(ytm_api::AccountProfile {
            name: "Listener".into(),
            handle: Some("@listener".into()),
            channel_id: None,
            avatar: None,
            is_premium: false,
            membership_unknown: false,
            datasync_id: None,
        })),
    );
    controller.set_session(session);
    assert!(wait_until(Duration::from_secs(5), || writing.load(Ordering::SeqCst)));
    (fixture, saved, written)
}

#[test]
fn shutdown_saves_the_files_before_waiting_for_the_secret_store() {
    let (fixture, saved, _) = storing_a_sign_in("vault-order");
    fixture.state.update(ytm_state::StateUpdate::new().last_track("demo_last_track", ""));
    fixture.runtime.shutdown(Duration::from_secs(5));
    assert!(saved.load(Ordering::SeqCst), "the files waited for the secret store");
}

/// Log-off leaves 200 ms for the teardown; the sign-in write gets longer.
#[test]
fn log_off_waits_for_the_secret_store() {
    let (fixture, _, written) = storing_a_sign_in("vault-log-off");
    fixture.runtime.handle_os_request(ytm_os::OsRequest::SessionEnd);
    fixture.runtime.shutdown(Duration::from_millis(200));
    assert!(written.load(Ordering::SeqCst), "log-off cut the sign-in write short");
}

#[test]
fn a_quit_stuck_in_the_window_loop_saves_and_ends_the_process() {
    let instance = Arc::new(ytm_os::SingleInstance::new());
    instance.claim(&Arc::default()).expect("single-instance lock");
    let parts = ("quit-stalled", false, Vec::new(), Vec::new(), None);
    let fixture = runtime_fixture_owning(parts, Some(Arc::clone(&instance)));
    let (ended, stuck) = std::sync::mpsc::channel();
    let dir = fixture._dir.path().to_path_buf();
    let held = Arc::clone(&instance);
    fixture.runtime.install_quit_backstop(Duration::from_millis(200), move |stage| {
        let saved = std::fs::read_dir(&dir).into_iter().flatten().flatten().any(|file| {
            std::fs::read_to_string(file.path()).is_ok_and(|text| text.contains("demo_stalled"))
        });
        let _ = ended.send((stage, saved, held.is_held()));
    });
    fixture.state.update(ytm_state::StateUpdate::new().last_track("demo_stalled", ""));
    // Nothing runs the window loop, so shutdown is never reached.
    fixture.runtime.request_quit();
    let (stage, saved, held) = stuck.recv_timeout(Duration::from_secs(5)).expect("never ended");
    assert_eq!(stage, "window loop");
    assert!(saved, "the files were not saved");
    assert!(!held, "the lock was kept");
}

#[test]
fn a_quit_that_reaches_shutdown_is_left_to_finish() {
    let fixture = runtime_fixture("quit-normal", false, Vec::new(), Vec::new(), None);
    let fired = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&fired);
    fixture.runtime.install_quit_backstop(Duration::from_millis(500), move |_| {
        seen.store(true, Ordering::SeqCst);
    });
    fixture.runtime.request_quit();
    assert!(!fixture.runtime.shutdown(Duration::from_secs(5)).timed_out);
    std::thread::sleep(Duration::from_millis(900));
    assert!(!fired.load(Ordering::SeqCst), "the timer fired on a normal quit");
}

/// A credential store that keeps what it is given and can be made slow.
#[derive(Clone, Default)]
struct SlowStore {
    values: Arc<Mutex<std::collections::HashMap<String, String>>>,
    delay: Arc<Mutex<Duration>>,
}

impl ytm_store::KeyringBackend for SlowStore {
    fn probe(&self) -> bool {
        true
    }

    fn get(&self, _: &str, key: &str) -> Result<Option<String>, String> {
        Ok(self.values.lock().unwrap().get(key).cloned())
    }

    fn set(&self, _: &str, key: &str, value: &str) -> Result<(), String> {
        std::thread::sleep(*self.delay.lock().unwrap());
        self.values.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }

    fn delete(&self, _: &str, key: &str) -> Result<(), String> {
        std::thread::sleep(*self.delay.lock().unwrap());
        self.values.lock().unwrap().remove(key);
        Ok(())
    }
}

/// A signed-in runtime whose sign-in is stored; the store then turns slow.
fn signed_in_with_slow_store(
    name: &'static str,
    delay: Duration,
) -> (RuntimeFixture, impl Fn() -> ytm_app::vault::Stored) {
    use ytm_app::vault::{SessionVault, Stored};
    let fixture = runtime_fixture(name, false, Vec::new(), Vec::new(), None);
    let store = SlowStore::default();
    let dir = fixture._dir.path().to_path_buf();
    // What a newly started app would find.
    let backing = store.clone();
    let relaunched = move || {
        let secrets =
            ytm_store::Secrets::discover_with(Default::default(), Box::new(backing.clone()), false);
        SessionVault::with_secrets(Arc::new(secrets)).marked_in(&dir)
    };
    let controller = fixture.runtime.controller();
    controller.set_session_vault(Arc::new(relaunched()));
    let session = ytm_api::Session::from_cookie_header("SAPISID=synthetic");
    fixture.api.set_session_verification(
        &session,
        Ok(ytm_api::AccountState::SignedIn(ytm_api::AccountProfile {
            name: "Listener".into(),
            handle: Some("@listener".into()),
            channel_id: None,
            avatar: None,
            is_premium: false,
            membership_unknown: false,
            datasync_id: None,
        })),
    );
    controller.set_session(session);
    assert!(wait_until(Duration::from_secs(5), || {
        matches!(relaunched().load(), Stored::Session(_)) && !controller.session_write_pending()
    }));
    *store.delay.lock().unwrap() = delay;
    (fixture, move || relaunched().load())
}

#[test]
fn a_sign_out_is_kept_from_the_click_and_the_quit_stays_for_its_write() {
    let (fixture, relaunched) =
        signed_in_with_slow_store("sign-out-quit", Duration::from_millis(600));
    fixture.runtime.controller().sign_out();
    assert!(matches!(relaunched(), ytm_app::vault::Stored::SignedOut), "not kept at once");
    fixture.runtime.request_quit();
    let asked = std::time::Instant::now();
    fixture.runtime.shutdown(Duration::from_millis(500));
    assert!(asked.elapsed() < Duration::from_secs(3));
    assert!(!fixture.runtime.controller().session_write_pending(), "left the write behind");
    assert!(matches!(relaunched(), ytm_app::vault::Stored::SignedOut));
}

#[test]
fn a_store_that_never_finishes_holds_the_quit_three_seconds_and_keeps_the_sign_out() {
    let (fixture, relaunched) = signed_in_with_slow_store("sign-out-hung", Duration::from_secs(60));
    fixture.runtime.controller().sign_out();
    fixture.runtime.request_quit();
    let asked = std::time::Instant::now();
    fixture.runtime.shutdown(Duration::from_millis(500));
    assert!(asked.elapsed() < Duration::from_millis(3300), "{:?}", asked.elapsed());
    assert!(matches!(relaunched(), ytm_app::vault::Stored::SignedOut));
}

#[test]
fn the_quit_timer_waits_for_a_sign_in_write_in_a_stalled_window_loop() {
    let (fixture, relaunched) =
        signed_in_with_slow_store("sign-out-stalled", Duration::from_millis(500));
    let (ended, stuck) = std::sync::mpsc::channel();
    let controller = fixture.runtime.controller().clone();
    fixture.runtime.install_quit_backstop(Duration::from_millis(200), move |_| {
        let _ = ended.send(controller.session_write_pending());
    });
    fixture.runtime.controller().sign_out();
    fixture.runtime.request_quit();
    let pending = stuck.recv_timeout(Duration::from_secs(5)).expect("never ended");
    assert!(!pending, "ended in the middle of the write");
    assert!(matches!(relaunched(), ytm_app::vault::Stored::SignedOut));
}
