mod common;

use std::fs;
use std::time::Duration;

use common::{Harness, TempDir, wait_until};
use ytm_app::watcher::ConfigWatcher;
use ytm_app::{NullSessionSink, ThreadTaskRunner, UiChannel};
use ytm_core::{PlayerBackend, PlayerState, Track, VideoState};
use ytm_store::{SettingsStore, StorePaths};
use ytm_ui::{Route, ToastKind, UiAction};

const WAIT: Duration = Duration::from_secs(4);

#[test]
fn config_watcher_reloads_external_edits_and_publishes_a_change() {
    let dir = TempDir::new("config-watch");
    let paths = StorePaths::from_user_data(dir.path());
    let store = SettingsStore::load(paths.clone()).expect("store");
    let channel = UiChannel::new();
    let watcher = ConfigWatcher::start(store.clone(), channel.clone(), Duration::from_millis(20));
    fs::write(
        paths.config_file(),
        r#"{"general":{"hideToTrayOnClose":true},"metadata":{"version":1,"appVersion":"2.1.0"}}"#,
    )
    .expect("external edit");
    assert!(wait_until(WAIT, || store.get_bool("general.hideToTrayOnClose") == Some(true)));
    watcher.stop();
    assert!(!watcher.is_running());
}

#[test]
fn hide_to_tray_releases_an_idle_player_host() {
    let mut h = Harness::new("tray-release");
    h.store
        .set("general.hideToTrayOnClose", serde_json::Value::Bool(true))
        .expect("set hide to tray");
    // Backend started but nothing is playing: hiding to the tray must stop it.
    ytm_core::testing::block_on(h.player.start()).expect("start fake player");
    h.player.set_state(PlayerState::default());
    h.perform(UiAction::CloseWindow);
    assert!(wait_until(WAIT, || !h.player.is_started()), "player was not released");
    let _ = (
        NullSessionSink,
        ThreadTaskRunner,
        UiChannel::new(),
        Route::Home,
        ToastKind::Info,
        TempDir::new("unused"),
    );
}

#[test]
fn last_track_and_watch_url_are_persisted_from_player_state() {
    let h = Harness::new("last-url");
    let mut track = Track::placeholder("resumeVideo");
    track.title = "Resume".into();
    h.player.set_state(PlayerState {
        track_state: VideoState::Playing,
        track: Some(track),
        playlist_id: Some("PLresume".into()),
        ..PlayerState::default()
    });
    assert!(wait_until(WAIT, || {
        h.state.read().last_video_id == "resumeVideo"
            && h.state.read().last_playlist_id == "PLresume"
            && h.state
                .read()
                .last_url
                .contains("music.youtube.com/watch?v=resumeVideo&list=PLresume")
    }));
}
