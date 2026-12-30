//! History reporting logs never carry the tracking URL, video id or session secrets.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    FakeEngine, FakeHost, RecordingSink, RecordingWindowBackend, TempDir, TestApi, wait_until,
};
use ytm_api::{AccountProfile, AccountState, MusicApi, PlayReport, PlayStop, Session};
use ytm_app::controller::HostControl;
use ytm_app::runtime::{Runtime, RuntimeConfig};
use ytm_app::services::ServiceOptions;
use ytm_app::session::SessionSink;
use ytm_app::{ThreadTaskRunner, UiChannel};
use ytm_companion::CompanionConfig;
use ytm_core::{PlayerBackend, PlayerState, Track, VideoState};
use ytm_log::{Logger, LoggerConfig};
use ytm_state::StateStore;
use ytm_store::SettingsStore;

const WAIT: Duration = Duration::from_secs(6);

fn profile() -> AccountProfile {
    AccountProfile {
        name: "Listener".into(),
        handle: None,
        channel_id: Some("UC_A".into()),
        datasync_id: None,
        avatar: None,
        is_premium: false,
        membership_unknown: false,
    }
}

fn ticks(engine: &FakeEngine, video_id: &str, from: u32, to: u32) {
    for second in from..=to {
        let mut track = Track::placeholder(video_id);
        track.duration_seconds = 200;
        engine.backend.set_state(PlayerState {
            track_state: VideoState::Playing,
            video_progress: f64::from(second),
            track: Some(track),
            ..PlayerState::default()
        });
    }
}

#[test]
fn history_report_logs_have_no_url_video_id_or_cookie() {
    let dir = TempDir::new("history-logs");
    let logger = Logger::new(LoggerConfig::new(dir.path().join("logs"))).expect("logger");
    ytm_log::set_global(logger.clone()).expect("test global logger");

    let store = SettingsStore::in_memory("2.1.0");
    let state = StateStore::load(store.clone());
    let channel = UiChannel::new();
    let window = Arc::new(RecordingWindowBackend::new());
    let api = TestApi::new();
    let sink = RecordingSink::with_api(&api);
    let host = FakeHost::new();
    let (engine, player) = FakeEngine::player(Some(channel.clone()));
    let options = ServiceOptions {
        enable_os: false,
        companion_config: CompanionConfig::for_tests(dir.path().join("ipc")),
        ..ServiceOptions::default()
    };
    let runtime = Arc::new(
        Runtime::new(RuntimeConfig {
            api: api.clone() as Arc<dyn MusicApi>,
            backend: player.clone() as Arc<dyn PlayerBackend>,
            engine: Some(player.clone()),
            store: store.clone(),
            state,
            session_sink: sink as Arc<dyn SessionSink>,
            host: host as Arc<dyn HostControl>,
            window,
            channel,
            runner: Arc::new(ThreadTaskRunner),
            home_cache: None,
            start_hidden: false,
            app_version: "2.1.0".into(),
            service_options: options,
            restart_policy: Default::default(),
            early_instance: None,
            request_sink: None,
            initial_requests: Vec::new(),
            legacy_offer: None,
            force_terminate: None,
            panic_hook: None,
        })
        .expect("runtime"),
    );
    runtime.services().start_async();
    assert!(wait_until(WAIT, || runtime.services().wait_idle(Duration::from_millis(20))));

    let session = Session::from_cookie_header("SAPISID=secret-cookie-value");
    api.set_session_verification(&session, Ok(AccountState::SignedIn(profile())));
    runtime.controller().set_session(session);
    assert!(wait_until(WAIT, || { runtime.controller().active_session_generation().is_some() }));

    api.set_report_result(PlayReport::Failed);
    ticks(&engine, "secret-video-id", 0, 30);
    assert!(wait_until(WAIT, || {
        let _ = logger.flush();
        std::fs::read_to_string(logger.log_file().unwrap_or_default())
            .unwrap_or_default()
            .contains("history report failed")
    }));

    api.set_report_result(PlayReport::Stopped(PlayStop::Block));
    ticks(&engine, "secret-video-id-2", 0, 30);
    assert!(wait_until(WAIT, || {
        let _ = logger.flush();
        std::fs::read_to_string(logger.log_file().unwrap_or_default())
            .unwrap_or_default()
            .contains("history report stopped: blocked")
    }));
    let _ = logger.flush();
    let text =
        logger.log_file().and_then(|path| std::fs::read_to_string(path).ok()).unwrap_or_default();
    assert!(text.contains("history report failed"), "{text:?}");
    assert!(text.contains("history report stopped: blocked"), "{text:?}");
    assert!(text.contains("vyro-player: bot-check-or-sign-in-required"), "{text:?}");
    for forbidden in [
        "secret-video-id",
        "secret-cookie-value",
        "SAPISID",
        "http://",
        "https://",
        "videostatsPlaybackUrl",
        "cpn=",
    ] {
        assert!(!text.contains(forbidden), "{forbidden} leaked into logs: {text:?}");
    }

    let report = runtime.shutdown(Duration::from_secs(3));
    assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
}
