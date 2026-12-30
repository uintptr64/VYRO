//! The app's rules around the one playback engine: the STOP marker, failure messages, the session hand-over and a
//! bounded quit.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{FakeEngine, TempDir};
use ytm_api::Session;
use ytm_app::UiChannel;
use ytm_app::engine::{NATIVE_STOP_FILE, failure_message};
use ytm_app::session::{NullSessionSink, PlayerSessionSink, SessionSink};
use ytm_core::testing::block_on;
use ytm_core::{Command, CoreError, PlayerBackend};
use ytm_store::{SettingsStore, StorePaths};
use ytm_ui::UiEvent;

fn toasts(channel: &UiChannel) -> Vec<String> {
    channel
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            UiEvent::Toast(toast) => Some(toast.message),
            _ => None,
        })
        .collect()
}

#[test]
fn the_first_play_ever_just_plays() {
    let (engine, player) = FakeEngine::player(None);
    block_on(player.execute(Command::Play)).unwrap();
    assert_eq!(engine.executed(), vec![Command::Play]);
}

#[test]
fn a_named_track_then_play_both_reach_the_engine_at_once() {
    let (engine, player) = FakeEngine::player(None);
    let track = Command::Navigate(ytm_core::NavigateTarget::video("abc"));
    block_on(player.execute(track.clone())).unwrap();
    block_on(player.execute(Command::Play)).unwrap();
    assert_eq!(engine.executed(), vec![track, Command::Play]);
}

#[test]
fn a_block_is_persisted_blocks_play_and_only_a_reset_clears_it() {
    let dir = TempDir::new("stop-marker");
    let marker = dir.path().join(NATIVE_STOP_FILE);
    let channel = UiChannel::new();
    let (engine, player) = FakeEngine::player(Some(channel.clone()));
    player.set_stop_marker_path(Some(marker.clone()));

    engine.fail("abc", "bot_check", "bot check", true);
    assert!(marker.exists());
    assert_eq!(player.stop_reason().as_deref(), Some("bot check"));
    assert_eq!(toasts(&channel), vec![failure_message("bot_check").to_owned()]);
    block_on(player.execute(Command::Play)).unwrap();
    assert!(engine.executed().is_empty());

    // A restart reads the marker.
    let (other_engine, restarted) = FakeEngine::player(None);
    restarted.set_stop_marker_path(Some(marker.clone()));
    block_on(restarted.execute(Command::Play)).unwrap();
    assert!(other_engine.executed().is_empty());

    restarted.reset_stop().unwrap();
    assert!(!marker.exists());
    assert!(restarted.stop_reason().is_none());
    assert_eq!(other_engine.cleared.load(std::sync::atomic::Ordering::SeqCst), 1);
    block_on(restarted.execute(Command::Play)).unwrap();
    assert_eq!(other_engine.executed(), vec![Command::Play]);
}

#[test]
fn an_unavailable_track_shows_a_plain_reason_and_stops_nothing() {
    let dir = TempDir::new("unavailable");
    let marker = dir.path().join(NATIVE_STOP_FILE);
    let channel = UiChannel::new();
    let (engine, player) = FakeEngine::player(Some(channel.clone()));
    player.set_stop_marker_path(Some(marker.clone()));
    engine.fail("abc", "region_restricted", "not in your country", false);
    assert_eq!(toasts(&channel), vec!["This track isn't available in your country.".to_owned()]);
    assert!(!marker.exists());
    assert!(player.stop_reason().is_none());
}

#[test]
fn sessions_reach_the_engine_in_order_checked_or_not() {
    let (engine, player) = FakeEngine::player(None);
    let sink = PlayerSessionSink::new(Arc::new(NullSessionSink), Arc::clone(&player));
    sink.set_session_at(Some(Session::from_cookie_header("SAPISID=one")), 2);
    sink.set_session_at(
        Some(Session::from_cookie_header("SAPISID=unverified").with_account_context_valid(false)),
        3,
    );
    // A change from an older generation is dropped.
    sink.set_session_at(Some(Session::from_cookie_header("SAPISID=old")), 1);
    sink.set_session_at(None, 4);
    assert_eq!(
        *engine.sessions.lock().unwrap(),
        vec![
            Some("SAPISID=one".to_owned()),
            // Not checked yet: the engine waits instead of playing signed out.
            Some("SAPISID=unverified".to_owned()),
            None,
        ]
    );
}

#[test]
fn a_hung_engine_does_not_hold_up_quitting() {
    let (engine, player) = FakeEngine::player(None);
    *engine.hang_shutdown.lock().unwrap() = Some(Duration::from_secs(60));
    let started = Instant::now();
    assert!(matches!(block_on(player.shutdown()), Err(CoreError::Timeout(_))));
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
}

#[test]
fn a_stored_web_player_choice_still_loads() {
    let dir = TempDir::new("web-setting");
    let store = SettingsStore::load(StorePaths::from_user_data(dir.path())).unwrap();
    store.set("playback.engine", serde_json::json!("web")).unwrap();
    store.flush().unwrap();
    let store = SettingsStore::load(StorePaths::from_user_data(dir.path())).unwrap();
    assert_eq!(store.get_string("playback.engine").as_deref(), Some("web"));
}

#[test]
fn play_is_held_until_the_stored_sign_in_has_been_handed_over() {
    let (engine, player) = FakeEngine::player(None);
    player.hold_play();
    let waiting = Arc::clone(&player);
    let play = std::thread::spawn(move || {
        ytm_api::testing::block_on(waiting.execute(Command::Play)).unwrap();
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(engine.executed().is_empty(), "held until the sign-in is known");
    let sink = PlayerSessionSink::new(Arc::new(NullSessionSink), Arc::clone(&player));
    sink.account_known(Some(
        Session::from_cookie_header("SAPISID=stored").with_account_context_valid(false),
    ));
    play.join().unwrap();
    assert_eq!(*engine.sessions.lock().unwrap(), vec![Some("SAPISID=stored".to_owned())]);
    assert_eq!(engine.executed(), vec![Command::Play]);
}

#[test]
fn a_refused_or_rate_limited_song_does_not_stop_the_app() {
    let dir = TempDir::new("refused");
    let marker = dir.path().join(NATIVE_STOP_FILE);
    let (engine, player) = FakeEngine::player(None);
    player.set_stop_marker_path(Some(marker.clone()));
    for label in ["media_refused", "media_rate_limited"] {
        engine.fail("abc", label, "refused", false);
    }
    assert!(!marker.exists());
    assert!(player.stop_reason().is_none());
    assert!(engine.halted.lock().unwrap().is_empty());
}
