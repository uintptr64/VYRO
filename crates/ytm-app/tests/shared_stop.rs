//! One stop for the whole app: whoever finds a bot check, warning or block.

mod common;
#[path = "../../ytm-api/tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{FakeEngine, TempDir};
use ytm_api::client::{ClientConfig, InnerTubeClient};
use ytm_api::testing::block_on;
use ytm_api::{Cancellation, LikeState, LikeTarget, MusicApi, PlayStop, Session};
use ytm_app::engine::link_client;

#[test]
fn a_stop_from_any_part_halts_the_engine_once_noticed_until_reset() {
    let dir = TempDir::new("shared-stop");
    let marker = dir.path().join("STOP");
    let (engine, player) = FakeEngine::player(None);
    player.set_stop_marker_path(Some(marker.clone()));
    let resets = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&resets);
    player.set_reset_hook(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });

    player.stop(PlayStop::BotCheck);
    player.stop(PlayStop::Block);
    assert_eq!(player.stop_reason().as_deref(), Some("bot check"), "the first one stays");
    assert_eq!(*engine.halted.lock().unwrap(), ["bot check", "blocked"]);

    // After a restart the engine is told again.
    let (again, restarted) = FakeEngine::player(None);
    restarted.set_stop_marker_path(Some(marker.clone()));
    assert_eq!(*again.halted.lock().unwrap(), ["bot check"]);

    player.reset_stop().expect("reset");
    assert_eq!(player.stop_reason(), None);
    assert!(!marker.exists());
    assert_eq!(engine.cleared.load(Ordering::SeqCst), 1);
    assert_eq!(resets.load(Ordering::SeqCst), 1);
}

fn session() -> Session {
    Session::from_cookie_header("SAPISID=fake; __Secure-3PAPISID=fake; LOGIN_INFO=fake")
}

fn fake_youtube() -> support::TestServer {
    let bootstrap = include_str!("../../ytm-api/tests/fixtures/synthetic/bootstrap.html");
    support::TestServer::start(Arc::new(move |request| {
        if request.method == "GET" && request.path() == "/" {
            support::Reply::html(bootstrap)
        } else {
            support::Reply::json("{}")
        }
    }))
}

fn client(server: &support::TestServer) -> Arc<InnerTubeClient> {
    let config = ClientConfig::default()
        .with_loopback_test_base_url(server.base_url())
        .with_timeout(Duration::from_secs(3));
    Arc::new(InnerTubeClient::with_config(config, Some(session()), None))
}

/// A read (also discovery's), a write, a history report and a setup-page probe.
fn try_everything(client: &InnerTubeClient) {
    let cancel = Cancellation::new();
    let _ = block_on(client.home(None, &cancel));
    let _ = block_on(client.set_like(&LikeTarget::track("v1"), LikeState::Liked, &cancel));
    let _ = block_on(client.report_play("v1", &cancel));
    let _ = block_on(client.verify_session(&session(), &cancel));
}

#[test]
fn a_stop_from_any_source_holds_every_request_until_reset_also_after_a_restart() {
    for source in ["history", "discovery", "playback"] {
        let dir = TempDir::new("client-stop");
        let marker = dir.path().join("STOP");
        let server = fake_youtube();
        let api = client(&server);
        let (engine, player) = FakeEngine::player(None);
        player.set_stop_marker_path(Some(marker.clone()));
        link_client(&player, &api);

        match source {
            // History and discovery both call the app's stop.
            "history" => player.stop(PlayStop::Block),
            "discovery" => player.stop(PlayStop::BotCheck),
            _ => engine.fail("v1", "bot_check", "bot check", true),
        }
        try_everything(&api);
        // As after the back-off has run out.
        api.clear_cooldown();
        try_everything(&api);
        assert_eq!(server.request_count(), 0, "{source}");

        let again = client(&server);
        let (_engine, restarted) = FakeEngine::player(None);
        restarted.set_stop_marker_path(Some(marker.clone()));
        link_client(&restarted, &again);
        try_everything(&again);
        assert_eq!(server.request_count(), 0, "{source}, after a restart");

        restarted.reset_stop().expect("reset");
        try_everything(&again);
        assert!(server.request_count() > 0, "{source}, after the reset");
    }
}

#[test]
fn an_unavailable_song_or_plain_failure_holds_nothing() {
    let server = fake_youtube();
    let api = client(&server);
    let (engine, player) = FakeEngine::player(None);
    link_client(&player, &api);
    engine.fail("v1", "region_restricted", "not here", false);
    engine.fail("v2", "stream_network", "403 on the media address", false);
    try_everything(&api);
    assert!(server.request_count() > 0);
    assert_eq!(player.stop_reason(), None);
}
