mod common;

use std::time::Duration;

use common::{Harness, wait_until};
use ytm_api::{AccountProfile, AccountState, Session};
use ytm_core::{Command, PlayerState, Queue, QueueItem, Track, VideoState};
use ytm_ui::UiAction;

const WAIT: Duration = Duration::from_secs(4);

/// What is on disk after a run that was killed: nothing was flushed or shut down.
fn killed_run(name: &str) -> Vec<u8> {
    let first = Harness::new(name);
    let mut track = Track::placeholder("demo_track_03");
    track.title = "Saved song".into();
    first.player.set_state(PlayerState {
        track_state: VideoState::Playing,
        video_progress: 42.0,
        volume: 37,
        track: Some(track),
        ..PlayerState::default()
    });
    let path = first.dir.path().join("resume.json");
    assert!(wait_until(WAIT, || path.exists()), "nothing was saved during playback");
    std::fs::read(path).expect("saved playback")
}

fn apply(h: &mut Harness) {
    for event in h.channel.drain() {
        h.vm.apply_event(event);
    }
}

fn assert_restored(h: &Harness) {
    let state = &h.vm.player.state;
    assert_eq!(state.track.as_ref().map(|t| t.title.as_str()), Some("Saved song"));
    assert_eq!(state.video_progress, 42.0);
    assert_eq!(state.volume, 37);
    assert_eq!(state.track_state, VideoState::Paused);
}

#[test]
fn a_killed_app_restores_track_position_and_volume_without_a_player() {
    let mut h = Harness::with_resume_file("resume-second", &killed_run("resume-first"));
    h.controller.resume_playback_if_configured();
    apply(&mut h);
    assert_restored(&h);
    assert!(h.player.executed().is_empty(), "restoring must not touch the player");

    h.perform(UiAction::PlayPause);
    assert!(wait_until(WAIT, || h.player.executed().len() >= 4));
    let commands = h.player.executed();
    assert_eq!(commands[0], Command::SetVolume(37), "{commands:?}");
    assert!(matches!(commands[1], Command::Navigate(_)), "{commands:?}");
    assert_eq!(commands[2], Command::SeekTo(42.0));
    assert_eq!(commands[3], Command::Play);
}

#[test]
fn the_launch_sign_in_check_keeps_the_saved_track() {
    let mut h = Harness::with_resume_file("resume-signed-in", &killed_run("resume-signed-first"));
    let session = Session::from_cookie_header("SAPISID=account-a");
    h.api.set_session_verification(
        &session,
        Ok(AccountState::SignedIn(AccountProfile {
            name: "Listener A".into(),
            handle: None,
            channel_id: Some("UC_A".into()),
            avatar: None,
            is_premium: false,
            membership_unknown: false,
            datasync_id: None,
        })),
    );
    h.controller.restore_player_view();
    h.controller.set_session(session);
    h.controller.resume_playback_if_configured();
    apply(&mut h);
    assert_restored(&h);
    let saved = std::fs::read(h.dir.path().join("resume.json")).expect("saved playback");
    assert!(String::from_utf8_lossy(&saved).contains("Saved song"), "sign-in erased it");
}

#[test]
fn an_engine_that_is_already_started_still_loads_the_restored_track() {
    let mut h = Harness::with_resume_file("resume-native", &killed_run("resume-native-first"));
    h.controller.restore_player_view();
    common::block_on_api(ytm_core::PlayerBackend::start(&*h.player)).expect("start engine");
    apply(&mut h);
    assert_restored(&h);
    h.perform(UiAction::Play);
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::Play)));
    let commands = h.player.executed();
    assert!(commands.iter().any(|c| matches!(c, Command::Navigate(_))), "{commands:?}");
}

#[test]
fn a_slow_state_subscriber_does_not_delay_the_ui_thread() {
    let mut h = Harness::with_resume_file("resume-slow", &killed_run("resume-slow-first"));
    h.controller.resume_playback_if_configured();
    apply(&mut h);
    let _slow = ytm_core::PlayerBackend::state_events(&*h.player)
        .subscribe(|_| std::thread::sleep(Duration::from_secs(5)));
    let started = std::time::Instant::now();
    h.perform(UiAction::PlayPause);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
}

/// A queue the user reordered: not the order any API fetch would give back.
fn edited_queue() -> Queue {
    Queue {
        items: ["demo_track_03", "demo_track_09", "demo_track_01"]
            .map(|id| QueueItem::new(id, id))
            .to_vec(),
        ..Queue::default()
    }
}

fn killed_run_with_queue(name: &str) -> Vec<u8> {
    let first = Harness::new(name);
    first.player.set_state(PlayerState {
        track_state: VideoState::Playing,
        video_progress: 42.0,
        volume: 37,
        track: Some(Track::placeholder("demo_track_03")),
        queue: Some(edited_queue()),
        ..PlayerState::default()
    });
    let path = first.dir.path().join("resume.json");
    assert!(wait_until(WAIT, || path.exists()), "nothing was saved during playback");
    std::fs::read(path).expect("saved playback")
}

fn assert_restore_call(h: &Harness) {
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::Play)));
    let restored = h.player.restored();
    assert_eq!(restored.len(), 1, "{restored:?}");
    assert_eq!(restored[0].queue, Some(edited_queue()));
    assert_eq!(restored[0].video_progress, 42.0);
    assert_eq!(restored[0].volume, 37);
    assert_eq!(restored[0].track_state, VideoState::Playing);
    let commands = h.player.executed();
    assert!(
        !commands.iter().any(|c| matches!(c, Command::Navigate(_) | Command::SeekTo(_))),
        "loading the track again would drop the queue: {commands:?}"
    );
}

#[test]
fn an_edited_queue_survives_a_restart_and_waits_for_play() {
    let mut h =
        Harness::with_resume_file("resume-queue", &killed_run_with_queue("resume-queue-first"));
    h.controller.resume_playback_if_configured();
    apply(&mut h);
    assert!(h.player.executed().is_empty(), "Pause on application launch must not start playback");
    assert!(h.player.restored().is_empty());
    assert_eq!(h.vm.player.state.queue, Some(edited_queue()));

    h.perform(UiAction::PlayPause);
    assert_restore_call(&h);
}

#[test]
fn resuming_at_launch_gives_the_engine_the_saved_queue() {
    let h = Harness::with_resume_file("resume-auto", &killed_run_with_queue("resume-auto-first"));
    h.store
        .set("playback.continueWhereYouLeftOffPaused", serde_json::json!(false))
        .expect("setting");
    h.controller.resume_playback_if_configured();
    assert_restore_call(&h);
}

fn listener(id: &str) -> Result<AccountState, ytm_api::ApiError> {
    Ok(AccountState::SignedIn(AccountProfile {
        name: format!("Listener {id}"),
        handle: None,
        channel_id: Some(format!("UC_{id}")),
        avatar: None,
        is_premium: false,
        membership_unknown: false,
        datasync_id: None,
    }))
}

/// One launch that signs in as `id` over `resume`; returns what is left on disk.
fn signed_in_run(name: &str, id: &str, resume: &[u8]) -> Vec<u8> {
    let h = Harness::with_resume_file(name, resume);
    let session = Session::from_cookie_header(format!("SAPISID={id}"));
    h.api.set_session_verification(&session, listener(id));
    h.controller.restore_player_view();
    h.controller.set_session(session);
    h.controller.resume_playback_if_configured();
    let path = h.dir.path().join("resume.json");
    let read = || String::from_utf8_lossy(&std::fs::read(&path).expect("resume")).into_owned();
    assert!(wait_until(WAIT, || read().contains("\"owner\":[\"")), "never tagged: {}", read());
    read().into_bytes()
}

#[test]
fn only_a_different_account_loses_the_last_song() {
    let has_song = |bytes: &[u8]| String::from_utf8_lossy(bytes).contains("Saved song");
    let first = signed_in_run("owner-first", "A", &killed_run("owner-untagged"));
    assert!(has_song(&first), "the first sign-in keeps untagged playback");
    let again = signed_in_run("owner-same", "A", &first);
    assert!(has_song(&again), "the same account keeps its song");
    let other = signed_in_run("owner-other", "B", &again);
    assert!(!has_song(&other), "another account was given the song");
    assert!(!String::from_utf8_lossy(&again).contains("UC_A"), "the id is stored unhashed");

    // Each installation salts its own tags.
    let elsewhere = signed_in_run("owner-salt", "A", &killed_run("owner-salt-untagged"));
    let tag = |bytes: &[u8]| {
        serde_json::from_slice::<serde_json::Value>(bytes).expect("json")["owner"].clone()
    };
    assert_ne!(tag(&first), tag(&elsewhere));
}
