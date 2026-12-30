//! App wiring for play history: signed-in only, setting on, background worker,
//! account switch/sign-out drops, stop notice and Reset, no retry loop.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    FakeEngine, FakeHost, RecordingSink, RecordingWindowBackend, TempDir, TestApi, wait_until,
};
use ytm_api::{
    AccountProfile, AccountState, Cancellation, MusicApi, PlayReport, PlayStop, Session,
};
use ytm_app::Player;
use ytm_app::controller::HostControl;
use ytm_app::engine::NATIVE_STOP_FILE;
use ytm_app::runtime::{Runtime, RuntimeConfig};
use ytm_app::services::ServiceOptions;
use ytm_app::session::SessionSink;
use ytm_app::{ThreadTaskRunner, UiChannel};
use ytm_companion::CompanionConfig;
use ytm_core::{PlayerBackend, PlayerState, Track, VideoState};
use ytm_state::StateStore;
use ytm_store::SettingsStore;

const WAIT: Duration = Duration::from_secs(6);
/// For a machine busy with the rest of the suite; only a failure takes this long.
const LOADED_WAIT: Duration = Duration::from_secs(60);

fn profile(channel_id: &str) -> AccountProfile {
    AccountProfile {
        name: "Listener".into(),
        handle: None,
        channel_id: Some(channel_id.into()),
        datasync_id: None,
        avatar: None,
        is_premium: false,
        membership_unknown: false,
    }
}

struct Fixture {
    _dir: TempDir,
    runtime: Arc<Runtime>,
    api: Arc<TestApi>,
    engine: Arc<FakeEngine>,
    _player: Arc<Player>,
    store: SettingsStore,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = TempDir::new(name);
        let store = SettingsStore::in_memory("2.1.0");
        let state = StateStore::load(store.clone());
        let channel = UiChannel::new();
        let window = Arc::new(RecordingWindowBackend::new());
        let api = TestApi::new();
        let sink = RecordingSink::with_api(&api);
        let host = FakeHost::new();
        let (engine, player) = FakeEngine::player(Some(channel.clone()));
        player.set_stop_marker_path(Some(dir.path().join(NATIVE_STOP_FILE)));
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
        Self { _dir: dir, runtime, api, engine, _player: player, store }
    }

    fn sign_in(&self, cookie: &str, channel_id: &str) -> u64 {
        let session = Session::from_cookie_header(cookie);
        self.api
            .set_session_verification(&session, Ok(AccountState::SignedIn(profile(channel_id))));
        self.runtime.controller().set_session(session);
        assert!(wait_until(WAIT, || {
            self.runtime.controller().active_session_generation().is_some()
        }));
        self.runtime.controller().active_session_generation().expect("generation")
    }

    fn switch_account(&self, cookie: &str, channel_id: &str, old_generation: u64) -> u64 {
        let session = Session::from_cookie_header(cookie);
        self.api
            .set_session_verification(&session, Ok(AccountState::SignedIn(profile(channel_id))));
        self.runtime.controller().set_session(session);
        assert!(wait_until(WAIT, || {
            self.runtime.controller().active_session_generation() != Some(old_generation)
                && self.runtime.controller().active_session_generation().is_some()
        }));
        self.runtime.controller().active_session_generation().expect("generation")
    }

    fn ticks(&self, video_id: &str, duration: u32, from: u32, to: u32) {
        for second in from..=to {
            let mut track = Track::placeholder(video_id);
            track.duration_seconds = duration;
            self.engine.backend.set_state(PlayerState {
                track_state: VideoState::Playing,
                video_progress: f64::from(second),
                track: Some(track),
                ..PlayerState::default()
            });
        }
    }

    fn report_count(&self) -> usize {
        self.api.write_calls().into_iter().filter(|(method, _)| method == "report_play").count()
    }

    fn report_accounts(&self) -> Vec<String> {
        self.api
            .write_calls()
            .into_iter()
            .filter(|(method, _)| method == "report_play")
            .map(|(_, account)| account)
            .collect()
    }

    fn shutdown(&self) {
        let report = self.runtime.shutdown(Duration::from_secs(3));
        assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
    }
}

#[test]
fn a_real_play_is_reported_once_and_a_repeat_is_a_new_play() {
    let f = Fixture::new("history-report");
    f.sign_in("SAPISID=account-a", "UC_A");
    f.ticks("v1", 200, 0, 29);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.report_count(), 0, "must not report before 30 s of listening");
    f.ticks("v1", 200, 30, 60);
    assert!(wait_until(WAIT, || f.report_count() == 1));
    assert_eq!(f.api.report_videos(), vec!["v1".to_owned()]);
    assert_eq!(f.report_accounts(), vec!["UC_A".to_owned()]);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.report_count(), 1, "no duplicate report for the same play");

    // Restarting the same song is a new play.
    f.ticks("v1", 200, 0, 30);
    assert!(wait_until(WAIT, || f.report_count() == 2));
    assert_eq!(f.api.report_videos(), vec!["v1".to_owned(), "v1".to_owned()]);
    f.shutdown();
}

#[test]
fn a_joined_change_counts_each_song_exactly_once() {
    let f = Fixture::new("history-joined");
    f.sign_in("SAPISID=account-a", "UC_A");
    f.ticks("v1", 200, 0, 40);
    // Ticks arrive here all at once, not one a second, and the reporter drops
    // what overflows its queue: let it work through the first song.
    assert!(wait_until(LOADED_WAIT, || f.report_count() == 1));
    // Gapless or crossfade: the next song takes over mid-overlap, already a few
    // seconds in and still playing.
    f.ticks("v2", 200, 6, 40);
    assert!(wait_until(LOADED_WAIT, || f.report_count() == 2));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.api.report_videos(), vec!["v1".to_owned(), "v2".to_owned()]);
    f.shutdown();
}

#[test]
fn setting_off_never_reports_and_turning_it_on_reports_new_plays() {
    let f = Fixture::new("history-setting-off");
    f.sign_in("SAPISID=account-a", "UC_A");
    f.store.set("playback.reportHistory", serde_json::Value::Bool(false)).expect("setting");
    f.ticks("v1", 200, 0, 40);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.report_count(), 0);

    f.store.set("playback.reportHistory", serde_json::Value::Bool(true)).expect("setting");
    f.ticks("v2", 200, 0, 30);
    assert!(wait_until(WAIT, || f.report_count() == 1));
    assert_eq!(f.api.report_videos(), vec!["v2".to_owned()]);
    f.shutdown();
}

#[test]
fn signed_out_and_mid_song_account_switch_never_report_to_another_account() {
    let f = Fixture::new("history-account-switch");
    f.ticks("v0", 200, 0, 35);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.report_count(), 0, "signed-out playback is never reported");

    let generation_a = f.sign_in("SAPISID=account-a", "UC_A");
    f.ticks("v1", 200, 0, 20);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.report_count(), 0);

    let generation_b = f.switch_account("SAPISID=account-b", "UC_B", generation_a);
    assert_ne!(generation_a, generation_b);
    // The play that started under A must not be reported under B, even if the
    // same track keeps playing past the threshold.
    f.ticks("v1", 200, 21, 55);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.report_count(), 0);

    // A new track under B is reported to B only.
    f.ticks("v2", 200, 0, 30);
    assert!(wait_until(WAIT, || f.report_count() == 1));
    assert_eq!(f.api.report_videos(), vec!["v2".to_owned()]);
    assert_eq!(f.report_accounts(), vec!["UC_B".to_owned()]);

    // A queued job tagged with A's generation cannot go out under B's session.
    let old = f.runtime.controller().report_play_for_generation(
        "v_old",
        generation_a,
        &Cancellation::new(),
    );
    assert_eq!(old, PlayReport::SignedOut);
    assert_eq!(f.report_count(), 1);
    f.shutdown();
}

#[test]
fn stopped_answer_stops_reporting_until_reset_and_never_retries() {
    let f = Fixture::new("history-stop");
    f.sign_in("SAPISID=account-a", "UC_A");
    f.api.set_report_result(PlayReport::Stopped(PlayStop::BotCheck));
    f.ticks("v1", 200, 0, 30);
    assert!(wait_until(WAIT, || f.report_count() == 1));
    assert!(wait_until(WAIT, || f.runtime.history().is_stopped()));
    assert_eq!(f.runtime.engine_stop_reason().as_deref(), Some("bot check"));
    let view = ytm_app::driver::settings_view(&f.runtime);
    assert!(view.native_stop_active, "the existing STOP notice must be shown");
    assert_eq!(view.native_stop_reason.as_deref(), Some("bot check"));
    assert!(f._dir.path().join(NATIVE_STOP_FILE).exists());

    // No retry loop and no new report while stopped.
    f.ticks("v2", 200, 0, 40);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.report_count(), 1);

    f.runtime.reset_native_stop().expect("reset stop");
    assert!(f.runtime.engine_stop_reason().is_none());
    assert!(!f.runtime.history().is_stopped());
    assert!(!f._dir.path().join(NATIVE_STOP_FILE).exists());

    f.api.set_report_result(PlayReport::Reported);
    f.ticks("v3", 200, 0, 30);
    assert!(wait_until(WAIT, || f.report_count() == 2));
    assert_eq!(f.api.report_videos(), vec!["v1".to_owned(), "v3".to_owned()]);
    f.shutdown();
}

#[test]
fn a_failed_report_is_not_retried_and_a_later_play_still_reports() {
    let f = Fixture::new("history-failed");
    f.sign_in("SAPISID=account-a", "UC_A");
    f.api.set_report_result(PlayReport::Failed);
    f.ticks("v1", 200, 0, 40);
    assert!(wait_until(WAIT, || f.report_count() == 1));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(f.report_count(), 1, "a failure is never retried in a loop");

    f.api.set_report_result(PlayReport::Reported);
    f.ticks("v2", 200, 0, 30);
    assert!(wait_until(WAIT, || f.report_count() == 2));
    assert_eq!(f.api.report_videos(), vec!["v1".to_owned(), "v2".to_owned()]);
    f.shutdown();
}
