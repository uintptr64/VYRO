mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{
    Harness, RecordingWindowBackend, TempDir, TestApi, TestPlayer, block_on_api, wait_until,
};
use ytm_app::lifecycle::{Lifecycle, LifecycleConfig};
use ytm_app::services::{AuthorizeBroker, ServiceOptions, Services, ServicesConfig};
use ytm_app::{ThreadTaskRunner, UiChannel};
use ytm_companion::{
    AuthorizationRequest, Authorizer, CompanionConfig, CompanionServer, CompanionStatus,
};
use ytm_core::event::IntegrationState;
use ytm_core::{CoreError, Event, Integration, PlayerBackend, PlayerState, Track, VideoState};
use ytm_state::StateStore;
use ytm_store::SettingsStore;
use ytm_ui::UiEvent;
use ytm_ui::view_model::LyricsLoadView;

const WAIT: Duration = Duration::from_secs(5);

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct WorkingIntegration {
    name: &'static str,
    enabled: AtomicBool,
    setup_called: AtomicBool,
}

impl WorkingIntegration {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            enabled: AtomicBool::new(false),
            setup_called: AtomicBool::new(false),
        })
    }
}

impl Integration for WorkingIntegration {
    fn name(&self) -> &'static str {
        self.name
    }
    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
    fn setup(&self) -> Result<(), CoreError> {
        self.setup_called.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn enable(&self) -> Result<(), CoreError> {
        self.enabled.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn disable(&self) -> Result<(), CoreError> {
        self.enabled.store(false, Ordering::SeqCst);
        Ok(())
    }
}

struct FailingIntegration;

impl Integration for FailingIntegration {
    fn name(&self) -> &'static str {
        "failing"
    }
    fn display_name(&self) -> &'static str {
        "Failing Integration"
    }
    fn is_enabled(&self) -> bool {
        false
    }
    fn enable(&self) -> Result<(), CoreError> {
        Err(CoreError::Integration("deliberate failure".into()))
    }
    fn disable(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

struct PanickingIntegration;

impl Integration for PanickingIntegration {
    fn name(&self) -> &'static str {
        "panicking"
    }
    fn is_enabled(&self) -> bool {
        false
    }
    fn enable(&self) -> Result<(), CoreError> {
        panic!("deliberate panic while enabling");
    }
    fn disable(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

struct SlowIntegration {
    enabled: AtomicBool,
    delay: Duration,
}

impl Integration for SlowIntegration {
    fn name(&self) -> &'static str {
        "slow"
    }
    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
    fn enable(&self) -> Result<(), CoreError> {
        std::thread::sleep(self.delay);
        self.enabled.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn disable(&self) -> Result<(), CoreError> {
        self.enabled.store(false, Ordering::SeqCst);
        Ok(())
    }
}

fn build_services_with(h: &Harness, options: ServiceOptions) -> Arc<Services> {
    let config = ServicesConfig::from_options(
        h.player.clone() as Arc<dyn PlayerBackend>,
        h.store.clone(),
        h.api.clone() as Arc<dyn ytm_api::MusicApi>,
        h.channel.clone(),
        Arc::new(ThreadTaskRunner),
        h.lifecycle.clone(),
        options,
    );
    Arc::new(Services::new(config).expect("services"))
}

#[test]
fn failing_panicking_and_slow_integrations_do_not_block_others_or_the_ui() {
    let h = Harness::new("integrations");
    let working = WorkingIntegration::new("working");
    let slow = Arc::new(SlowIntegration {
        enabled: AtomicBool::new(false),
        delay: Duration::from_millis(180),
    });
    let options = ServiceOptions {
        enable_os: false,
        extra_integrations: vec![
            Arc::new(FailingIntegration) as Arc<dyn Integration>,
            Arc::new(PanickingIntegration) as Arc<dyn Integration>,
            slow.clone() as Arc<dyn Integration>,
            working.clone() as Arc<dyn Integration>,
        ],
        ..ServiceOptions::default()
    };
    let services = build_services_with(&h, options);
    let started = Instant::now();
    services.start_async();
    assert!(started.elapsed() < Duration::from_millis(100), "start_async blocked the caller");
    assert!(services.wait_idle(WAIT), "reconcile worker did not finish");
    assert!(working.setup_called.load(Ordering::SeqCst), "Integration::setup was not called");
    assert!(working.is_enabled(), "working integration was not enabled");
    assert!(slow.is_enabled(), "slow integration was not enabled");
    assert!(matches!(services.integration_state("failing"), Some(IntegrationState::Failed(_))));
    assert!(matches!(services.integration_state("panicking"), Some(IntegrationState::Failed(_))));
    let events = h.channel.drain();
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::IntegrationError(error) if error.name == "failing"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Notice(toast) if toast.text(1).contains("Failing Integration")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Notice(toast) if toast.text(1).contains("panicking")
    )));
    services.stop_worker();
}

#[test]
fn player_state_fans_out_to_os_and_lyrics() {
    let h = Harness::new("fanout");
    let services =
        build_services_with(&h, ServiceOptions { enable_os: false, ..ServiceOptions::default() });
    let mut track = Track::placeholder("demo_track_01");
    track.title = "Fanout Track".into();
    let state = PlayerState {
        track_state: VideoState::Playing,
        track: Some(track),
        ..PlayerState::default()
    };
    h.player.set_state(state.clone());
    assert!(wait_until(WAIT, || services
        .os()
        .player_state()
        .track
        .as_ref()
        .map(|t| t.id.as_str())
        == Some("demo_track_01")));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::LyricsLoaded { .. }))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::LyricsLoading { .. })));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::LyricsLoaded { video_id, lyrics: None } if video_id == "demo_track_01"
    )));
    let mut vm = ytm_ui::ViewModel::default();
    for event in events {
        vm.apply_event(event);
    }
    assert!(matches!(vm.lyrics.load, LyricsLoadView::Loaded(None)));
    assert!(services.updater_view().disabled);
    // Discord subscribes itself on enable (disabled by default here);
    // controller, OS fanout and lyrics binding are always subscribed.
    let subscribers = h.controller.bus().subscriber_count();
    assert!(subscribers >= 3, "expected controller, os and lyrics subscribers, got {subscribers}");
}

/// A free port below the range the system hands out for port 0 and outgoing
/// connections, so nothing else on a busy machine takes it while the server is off.
fn port_nobody_else_is_given() -> u16 {
    let start = 20_000 + u16::try_from(std::process::id() % 8_000).expect("small");
    (start..start + 1_000)
        .find(|&port| TcpListener::bind(("127.0.0.1", port)).is_ok())
        .expect("a free port")
}

#[test]
fn repeated_companion_setting_toggles_settle_and_release_resources() {
    let _serial = serial();
    let store = SettingsStore::in_memory("2.1.0");
    let dir = TempDir::new("companion-toggle");
    let state = StateStore::load(store.clone());
    let window = Arc::new(RecordingWindowBackend::new());
    let channel = UiChannel::new();
    let lifecycle = Arc::new(Lifecycle::new(LifecycleConfig {
        store: store.clone(),
        state,
        backend: window,
        channel: channel.clone(),
        start_hidden: false,
        app_version: ytm_store::DEFAULT_APP_VERSION.to_string(),
    }));
    let api = TestApi::new();
    let player = TestPlayer::new();
    let port = port_nobody_else_is_given();
    let mut companion_config = CompanionConfig::for_tests(dir.path().join("companion-ipc"));
    companion_config.port = port;
    let options =
        ServiceOptions { companion_config, enable_os: false, ..ServiceOptions::default() };
    let config = ServicesConfig::from_options(
        player as Arc<dyn PlayerBackend>,
        store.clone(),
        api as Arc<dyn ytm_api::MusicApi>,
        channel,
        Arc::new(ThreadTaskRunner),
        lifecycle,
        options,
    );
    let services = Arc::new(Services::new(config).expect("services"));
    services.start_async();
    assert!(services.wait_idle(WAIT));
    for index in 0..12 {
        let enabled = index % 2 == 0;
        store
            .set("integrations.companionServerEnabled", serde_json::Value::Bool(enabled))
            .expect("toggle companion");
    }
    store
        .set("integrations.companionServerEnabled", serde_json::Value::Bool(true))
        .expect("enable companion");
    let started = std::time::Instant::now();
    assert!(
        wait_until(WAIT, || services.wait_idle(Duration::from_millis(100))
            && services.companion().status().http_addr().is_some()),
        "companion not up after {:?}: idle={} status={:?}",
        started.elapsed(),
        services.wait_idle(Duration::ZERO),
        services.companion().status()
    );
    assert_eq!(services.companion().status().http_addr().map(|addr| addr.port()), Some(port));
    assert!(matches!(services.companion().status(), CompanionStatus::Running { .. }));

    store
        .set("integrations.companionServerEnabled", serde_json::Value::Bool(false))
        .expect("disable companion");
    assert!(wait_until(WAIT, || {
        services.wait_idle(Duration::from_millis(100)) && !services.companion().is_enabled()
    }));
    assert!(TcpListener::bind(("127.0.0.1", port)).is_ok(), "companion port was not released");
    assert!(!services.companion().ipc_path().exists(), "companion IPC socket was left behind");

    // Re-enable once more, then shut the worker down cleanly.
    store
        .set("integrations.companionServerEnabled", serde_json::Value::Bool(true))
        .expect("enable companion again");
    assert!(wait_until(WAIT, || {
        services.wait_idle(Duration::from_millis(100))
            && matches!(services.companion().status(), CompanionStatus::Running { .. })
    }));
    services.stop_worker();
    services.disable_all();
}

fn request(app_id: &str, request_id: &str) -> AuthorizationRequest {
    AuthorizationRequest {
        request_id: request_id.into(),
        app_id: app_id.into(),
        app_name: "Test Companion".into(),
        app_version: "1.0.0".into(),
        code: "1234".into(),
    }
}

#[test]
fn authorizer_asks_the_ui_and_denies_on_timeout_close_and_drop() {
    let channel = UiChannel::new();
    let broker = AuthorizeBroker::new(Duration::from_secs(5), channel.clone());
    let allow_broker = broker.clone();
    let allow_thread = std::thread::spawn(move || {
        assert!(wait_until(WAIT, || !allow_broker.pending().is_empty()));
        let id = allow_broker.pending()[0].request_id.clone();
        assert!(allow_broker.resolve(&id, true));
    });
    assert!(block_on_api(broker.authorize(request("allow", "allow-1"))));
    allow_thread.join().unwrap();
    assert!(broker.pending().is_empty());
    let events = channel.drain();
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::AuthorizationRequest(request) if request.request_id == "allow-1"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::AuthorizationResolved { request_id, allowed: true } if request_id == "allow-1"
    )));

    let close_broker = broker.clone();
    let close_thread = std::thread::spawn(move || {
        assert!(wait_until(WAIT, || !close_broker.pending().is_empty()));
        let id = close_broker.pending()[0].request_id.clone();
        assert!(close_broker.close(&id));
    });
    assert!(!block_on_api(broker.authorize(request("close", "close-1"))));
    close_thread.join().unwrap();
    assert!(broker.pending().is_empty());

    let short = AuthorizeBroker::new(Duration::from_millis(60), channel.clone());
    let started = Instant::now();
    assert!(!block_on_api(short.authorize(request("timeout", "timeout-1"))));
    assert!(started.elapsed() >= Duration::from_millis(40));
    assert!(short.pending().is_empty());

    let future = broker.authorize(request("drop", "drop-1"));
    assert_eq!(broker.pending().len(), 1);
    drop(future);
    assert!(broker.pending().is_empty(), "dropping the authorize future must deny and close");
}

fn http_post(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect companion");
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("send request");
    stream.flush().ok();
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

#[test]
fn companion_authorization_uses_the_broker_and_denies_on_timeout() {
    let _serial = serial();
    let dir = TempDir::new("companion-auth");
    let store = SettingsStore::in_memory("2.1.0");
    let backend: Arc<dyn PlayerBackend> = TestPlayer::new();
    let channel = UiChannel::new();
    let broker = AuthorizeBroker::new(Duration::from_millis(120), channel);
    let config = CompanionConfig::for_tests(dir.path().join("ipc"));
    let server = CompanionServer::builder(backend, store)
        .config(config)
        .authorizer(Arc::new(broker.clone()) as Arc<dyn Authorizer>)
        .build();
    server.enable().expect("enable companion");
    assert!(wait_until(WAIT, || matches!(server.status(), CompanionStatus::Running { .. })));
    let addr = server.http_addr().expect("companion address");
    server.set_auth_window_enabled(true);
    let (status, body) = http_post(
        addr,
        "/api/v1/auth/requestcode",
        r#"{"appId":"app","appName":"Test App","appVersion":"1.0.0"}"#,
    );
    assert_eq!(status, 200, "{body}");
    let code: serde_json::Value = serde_json::from_str(&body).expect("code json");
    let code = code["code"].as_str().expect("code").to_string();
    let resolve_broker = broker.clone();
    let resolver = std::thread::spawn(move || {
        assert!(wait_until(WAIT, || !resolve_broker.pending().is_empty()));
        let id = resolve_broker.pending()[0].request_id.clone();
        assert!(resolve_broker.resolve(&id, true));
    });
    let (status, body) =
        http_post(addr, "/api/v1/auth/request", &format!(r#"{{"appId":"app","code":"{code}"}}"#));
    resolver.join().unwrap();
    assert_eq!(status, 200, "{body}");
    let token: serde_json::Value = serde_json::from_str(&body).expect("token json");
    assert_eq!(token["token"].as_str().map(str::len), Some(512));

    // Timeout path: the broker denies after its own timeout.
    server.set_auth_window_enabled(true);
    let (status, body) = http_post(
        addr,
        "/api/v1/auth/requestcode",
        r#"{"appId":"app2","appName":"Test App 2","appVersion":"1.0.0"}"#,
    );
    assert_eq!(status, 200, "{body}");
    let code: serde_json::Value = serde_json::from_str(&body).expect("code json");
    let code = code["code"].as_str().expect("code").to_string();
    let (status, body) =
        http_post(addr, "/api/v1/auth/request", &format!(r#"{{"appId":"app2","code":"{code}"}}"#));
    assert_ne!(status, 200, "timeout must deny the authorization: {body}");
    assert!(broker.pending().is_empty());
    let _ = server.disable();
}

#[test]
fn a_slow_settings_subscriber_does_not_hold_up_the_caller_and_order_is_kept() {
    let h = Harness::new("slow-subscriber");
    let _services =
        build_services_with(&h, ServiceOptions { enable_os: false, ..ServiceOptions::default() });
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let _subscription = h.player.state_events().subscribe(move |event: &Event| {
        if let Event::SettingChanged { key, new, .. } = event
            && key == "appearance.zoom"
        {
            let first = record.lock().unwrap().is_empty();
            record.lock().unwrap().push(new.clone());
            if first {
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    });
    let started = Instant::now();
    for zoom in [110, 120, 130] {
        h.store.set("appearance.zoom", serde_json::json!(zoom)).unwrap();
    }
    assert!(started.elapsed() < Duration::from_secs(1), "the caller waited for a subscriber");
    assert!(wait_until(Duration::from_secs(10), || seen.lock().unwrap().len() == 3));
    let values: Vec<_> = seen.lock().unwrap().iter().flatten().cloned().collect();
    assert_eq!(values, [110, 120, 130].map(serde_json::Value::from));
}
