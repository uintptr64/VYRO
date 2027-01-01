mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{Gate, Harness, SessionCall, TempDir, TestApi, TestPlayer, block_on_api, wait_until};
use ytm_api::{
    AccountProfile, AccountState, Cancellation, CreatePlaylistRequest, LibrarySection,
    LibraryTarget, LikeState, LikeTarget, MusicApi, PlaylistEdit, Session,
};
use ytm_core::{Command, LikeStatus, PlayerState, Track, VideoState};
use ytm_ui::view_model::{LyricsLoadView, UpdaterStateView};
use ytm_ui::{PlayerAvailability, Route, UiAction, UiEvent};

const WAIT: Duration = Duration::from_secs(4);

fn playing_track(id: &str) -> PlayerState {
    let mut track = Track::placeholder(id);
    track.like_status = LikeStatus::Indifferent;
    PlayerState { track_state: VideoState::Playing, track: Some(track), ..PlayerState::default() }
}

fn has_page_loaded(events: &[UiEvent], want: impl Fn(&Route) -> bool) -> bool {
    events.iter().any(|event| match event {
        UiEvent::PageLoaded { route, .. } => want(route),
        _ => false,
    })
}

#[test]
fn every_ui_action_is_handled() {
    let mut h = Harness::new("all-actions");
    let data_routes = [
        (Route::Home, "home"),
        (Route::Search { query: "Nova".into(), filter: Default::default() }, "search"),
        (Route::Artist { id: "UCdemo_01".into() }, "artist"),
        (Route::Album { id: "MPREb_demo_01".into() }, "album"),
        (Route::Playlist { id: "PLdemo_roadtrip".into() }, "playlist"),
        (Route::Library { section: LibrarySection::Songs }, "library"),
        (Route::History, "history"),
        (Route::Queue, "queue"),
        (Route::Lyrics { video_id: "demo_track_02".into() }, "lyrics"),
    ];
    for (route, name) in data_routes {
        h.perform(UiAction::Navigate(route.clone()));
        let events = h.events_until(WAIT, |events| has_page_loaded(events, |r| r == &route));
        assert!(has_page_loaded(&events, |r| r == &route), "route {name} never loaded: {events:?}");
    }
    // Window routes and navigation history.
    h.perform(UiAction::Navigate(Route::Settings));
    h.perform(UiAction::CloseSettings);
    h.perform(UiAction::Navigate(Route::SignIn));
    h.perform(UiAction::Back);
    h.perform(UiAction::Forward);
    h.perform(UiAction::Refresh);
    h.perform(UiAction::Navigate(Route::Home));
    let events = h.events_until(WAIT, |events| has_page_loaded(events, |r| *r == Route::Home));
    assert!(has_page_loaded(&events, |r| *r == Route::Home));
    h.perform(UiAction::LoadMore);
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| match event {
            UiEvent::PageLoaded { route: Route::Home, page: ytm_ui::LoadedPage::Home(home) } => {
                home.shelves.len() > 4
            }
            _ => false,
        })
    });
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::PageLoaded { page: ytm_ui::LoadedPage::Home(home), .. } if home.shelves.len() > 4
        )),
        "LoadMore did not merge the next page: {events:?}"
    );

    // Playback actions.
    let playback_actions = [
        UiAction::PlayPause,
        UiAction::Play,
        UiAction::Pause,
        UiAction::Next,
        UiAction::Previous,
        UiAction::SeekTo(42.0),
        UiAction::SetVolume(55),
        UiAction::ToggleMute,
        UiAction::ToggleShuffle,
        UiAction::CycleRepeatMode,
        UiAction::PlayTrack {
            video_id: "demo_track_01".into(),
            playlist_id: Some("PLdemo_roadtrip".into()),
            queue_index: Some(0),
            as_video: false,
        },
        UiAction::QueueAdd { video_id: "demo_track_02".into() },
        UiAction::QueueRemove { index: 0 },
    ];
    for action in playback_actions {
        h.perform(action);
    }
    assert!(
        wait_until(WAIT, || h.player.executed().len() >= 14),
        "expected 14 player commands, got {:?}",
        h.player.executed()
    );
    let executed = h.player.executed();
    for expected in [
        Command::PlayPause,
        Command::Play,
        Command::Pause,
        Command::Next,
        Command::Previous,
        Command::SeekTo(42.0),
        Command::SetVolume(55),
        Command::ToggleMute,
        Command::Shuffle,
        Command::CycleRepeatMode,
        Command::QueueAdd(ytm_core::command::QueueAddRequest {
            video_id: "demo_track_02".into(),
            playlist_id: None,
            index: None,
        }),
        Command::QueueRemove(0),
    ] {
        assert!(executed.contains(&expected), "missing {expected:?} in {executed:?}");
    }
    assert!(executed.iter().any(|command| matches!(
        command,
        Command::Navigate(target) if target.video_id == "demo_track_01" && target.playlist_id.as_deref() == Some("PLdemo_roadtrip")
    )));

    // Write actions.
    h.player.set_state(playing_track("demo_track_07"));
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_07"),
        state: LikeState::Liked,
    });
    assert!(wait_until(WAIT, || {
        let cancel = Cancellation::new();
        block_on_api(h.api.inner.album("MPREb_demo_02", &cancel))
            .ok()
            .and_then(|album| {
                album.tracks.into_iter().find(|track| track.video_id == "demo_track_07")
            })
            .map(|track| track.like == LikeState::Liked)
            .unwrap_or(false)
    }));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Added to playlist")))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Added to playlist"))));
    h.perform(UiAction::CreatePlaylist(CreatePlaylistRequest::new("Test Playlist")));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Created playlist")))
    });
    assert!(events.iter().any(
        |event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Created playlist"))
    ));
    h.perform(UiAction::EditPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        edit: PlaylistEdit::UpdateDetails {
            title: Some("Road Trip Renamed".into()),
            description: None,
            privacy: None,
        },
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Playlist updated")))
    });
    assert!(events.iter().any(
        |event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Playlist updated"))
    ));
    h.perform(UiAction::SetLibrary {
        target: LibraryTarget::Track { video_id: "demo_track_25".into() },
        add: true,
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Added to library")))
    });
    assert!(events.iter().any(
        |event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Added to library"))
    ));

    // Session / host / window actions.
    h.perform(UiAction::OpenSignIn);
    h.perform(UiAction::SignOut);
    h.perform(UiAction::OpenSettings);
    h.perform(UiAction::CloseSettings);
    h.perform(UiAction::MinimizeWindow);
    h.perform(UiAction::ToggleMaximizeWindow);
    h.perform(UiAction::CloseWindow);

    assert!(wait_until(WAIT, || h.host.calls().contains(&common::HostCall::SignOut)));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::WindowState(_)))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::WindowState(_))));
    assert!(h.window.commands().contains(&ytm_app::WindowCommand::Minimize));
    assert!(h.window.commands().contains(&ytm_app::WindowCommand::ToggleMaximize));
    assert!(h.window.commands().contains(&ytm_app::WindowCommand::Close));
}

#[test]
fn stale_results_are_dropped_and_superseded_requests_cancelled() {
    let mut h = Harness::new("stale");
    let gate = Gate::new();
    h.api.set_home_gate(Some(gate.clone()));
    h.perform(UiAction::Refresh);
    assert!(gate.wait_started(WAIT), "home request never started");
    h.perform(UiAction::Navigate(Route::Album { id: "MPREb_demo_01".into() }));
    assert!(gate.wait_cancel_seen(WAIT), "superseded home request was not cancelled");
    gate.release();
    let events = h.events_until(WAIT, |events| {
        has_page_loaded(events, |route| matches!(route, Route::Album { .. }))
    });
    assert!(has_page_loaded(&events, |route| matches!(route, Route::Album { .. })));
    assert!(
        !has_page_loaded(&events, |route| *route == Route::Home),
        "stale home answer was emitted: {events:?}"
    );
    assert!(h.controller.stale_dropped() >= 1);
    assert!(h.controller.cancelled_requests() >= 1);
}

#[test]
fn likes_are_optimistic_and_roll_back_on_failure() {
    let mut h = Harness::new("rollback");
    h.player.set_state(playing_track("demo_track_07"));
    let _ = h.channel.drain();
    let gate = Gate::new();
    h.api.set_like_gate(Some(gate.clone()));
    h.api.set_like_fails(true);
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_07"),
        state: LikeState::Liked,
    });
    assert!(gate.wait_started(WAIT));
    let optimistic = h.channel.drain();
    assert!(
        optimistic.iter().any(|event| matches!(
            event,
            UiEvent::PlayerState(state)
                if state.track.as_ref().is_some_and(|track| track.like_status == LikeStatus::Like)
        )),
        "no optimistic like state: {optimistic:?}"
    );
    gate.release();
    // The toast is sent last, so wait for it, not for the rolled-back state.
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::Notice(toast) if toast.mark() == ytm_ui::notice::Mark::Warning))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PlayerState(state)
            if state.track.as_ref().is_some_and(|track| track.like_status == LikeStatus::Indifferent)
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Notice(toast) if toast.mark() == ytm_ui::notice::Mark::Warning && toast.text(1).contains("Couldn't update your like")
    )));
}

#[test]
fn session_rotation_and_expiry_keep_one_current_session() {
    let mut h = Harness::new("session");
    let profile = AccountProfile {
        name: "Test Listener".into(),
        handle: None,
        channel_id: None,
        datasync_id: None,
        avatar: None,
        is_premium: false,
        membership_unknown: false,
    };
    let first = Session::from_cookie_header("SAPISID=one").with_account(profile);
    let generation = h.controller.set_session(first);
    assert_eq!(generation, 1);
    assert!(h.controller.current_session().is_some());
    assert_eq!(h.sink.calls(), vec![SessionCall::Set(Some("SAPISID=one".into()))]);
    let second = Session::from_cookie_header("SAPISID=two");
    assert_eq!(h.controller.rotate_session(second), 2);
    assert_eq!(h.sink.calls().last(), Some(&SessionCall::Rotate(Some("SAPISID=two".into()))));
    let stale_rotation = Session::from_cookie_header("SAPISID=stale");
    assert!(h.controller.rotate_session_if_current(stale_rotation, 1).is_none());
    assert_eq!(h.sink.calls().len(), 2);
    let current_rotation = Session::from_cookie_header("SAPISID=three");
    assert_eq!(h.controller.rotate_session_if_current(current_rotation, 2), Some(3));

    // A write rejected with SessionExpired clears the session and sets Account::Expired.
    h.player.set_state(playing_track("demo_track_07"));
    h.api.set_account_state(AccountState::Expired);
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_07"),
        state: LikeState::Liked,
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired)))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))));
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::Expired);
    assert_eq!(h.sink.calls().last(), Some(&SessionCall::Set(None)));
    assert!(h.controller.session_generation() >= 4);

    // Sign-out from expired clears to SignedOut.
    h.perform(UiAction::SignOut);
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::SignedOut)))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::SignedOut))));
    assert_eq!(h.controller.account(), AccountState::SignedOut);
}

#[test]
fn player_crash_restarts_and_repeated_failures_stop_retrying() {
    let mut h = Harness::new("crash");
    h.player.set_state(playing_track("demo_track_01"));
    h.perform(UiAction::PlayPause);
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::PlayPause)));
    assert!(wait_until(WAIT, || h.controller.player_availability() == PlayerAvailability::Running));
    assert_eq!(h.player.start_calls(), 1);

    h.player.simulate_crash();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::PlayerAvailability(PlayerAvailability::Unavailable { .. }))
        })
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PlayerAvailability(PlayerAvailability::Unavailable { .. })
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PlayerState(state) if state.track_state == VideoState::Paused
    )));

    // Next play restarts the backend and runs the command.
    h.perform(UiAction::Play);
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::Play)));
    assert!(wait_until(WAIT, || h.controller.player_availability() == PlayerAvailability::Running));
    assert_eq!(h.player.start_calls(), 2);

    // Repeated start failures are bounded to 3 attempts inside the 60 s window.
    h.player.simulate_crash();
    let _ = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::PlayerAvailability(PlayerAvailability::Unavailable { .. }))
        })
    });
    h.player.set_fail_starts(true);
    let before = h.player.start_calls();
    for _ in 0..5 {
        h.perform(UiAction::PlayPause);
    }
    assert!(wait_until(WAIT, || h.player.start_calls() >= before + 3));
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(h.player.start_calls(), before + 3, "restart attempts were not bounded");
    // One more action reports the exhausted budget without starting again.
    h.perform(UiAction::PlayPause);
    assert!(wait_until(WAIT, || matches!(
        h.controller.player_availability(),
        PlayerAvailability::Unavailable { ref reason } if reason.contains("Playback stopped unexpectedly")
    )));
    assert_eq!(h.player.start_calls(), before + 3);
}

#[test]
fn idle_channel_wakes_only_on_events() {
    let mut h = Harness::new("idle");
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    h.channel.set_wake(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(wakes.load(Ordering::SeqCst), 0, "idle UI was woken without an event");
    h.perform(UiAction::PlayPause);
    assert!(wait_until(WAIT, || wakes.load(Ordering::SeqCst) > 0));
}

#[test]
fn temp_helpers_are_constructible() {
    let _dir = TempDir::new("helper");
    let _api = TestApi::signed_out();
    let _player = TestPlayer::new();
}

#[test]
fn navigation_events_drive_the_view_model() {
    let mut h = Harness::new("nav");
    let route = Route::Album { id: "MPREb_demo_01".into() };
    h.perform(UiAction::Navigate(route.clone()));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::Navigated { route: r, .. } if r == &route))
    });
    for event in events {
        h.vm.apply_event(event);
    }
    assert_eq!(h.vm.route, route);
}

#[test]
fn retry_stream_is_wired() {
    let mut h = Harness::new("retry");
    h.perform(UiAction::RetryStream);
    assert!(wait_until(WAIT, || h.host.calls().contains(&common::HostCall::RetryStream)));
}

#[test]
fn lyrics_and_updater_events_update_the_view_model() {
    let mut vm = ytm_ui::ViewModel::default();
    vm.apply_event(UiEvent::LyricsLoading { video_id: "v1".into() });
    assert!(matches!(vm.lyrics.load, LyricsLoadView::Loading));
    vm.apply_event(UiEvent::LyricsLoaded { video_id: "v1".into(), lyrics: None });
    assert!(matches!(vm.lyrics.load, LyricsLoadView::Loaded(None)));
    vm.apply_event(UiEvent::LyricsFailed { video_id: "v1".into(), error: "boom".into() });
    assert!(matches!(vm.lyrics.load, LyricsLoadView::Failed(_)));
    vm.apply_event(UiEvent::UpdaterState(UpdaterStateView {
        state: "not_available".into(),
        not_available: true,
        ..UpdaterStateView::default()
    }));
    assert_eq!(vm.updater.state, "not_available");
    assert!(vm.updater.not_available);
}

#[test]
fn seek_clamps_to_the_buffered_range() {
    use ytm_core::BufferedRange;
    let mut state = playing_track("demo_track_01");
    state.buffered_range = Some(BufferedRange::new(0.0, 60.0));
    assert_eq!(state.clamp_seek(120.0), 60.0);
    assert_eq!(state.clamp_seek(30.0), 30.0);
    assert_eq!(state.clamp_seek(-1.0), -1.0);
    assert_eq!(state.buffered_end(), Some(60.0));
    let json = serde_json::to_string(&state).unwrap();
    let back: PlayerState = serde_json::from_str(&json).unwrap();
    assert_eq!(back.buffered_range, Some(BufferedRange::new(0.0, 60.0)));
}

#[test]
fn stale_client_session_callbacks_do_not_change_a_signed_out_controller() {
    let h = Harness::new("stale-session");
    h.controller.apply_client_expiry();
    assert!(h.controller.current_session().is_none());
    h.controller.apply_client_rotation(Session::from_cookie_header("SAPISID=late"));
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.sink.calls().len(), 0);
}

#[test]
fn host_failure_stays_unavailable_without_app_crash_and_retry_recovers() {
    use common::HostCall;
    use ytm_app::controller::HostControl as _;
    let mut h = Harness::new("host-failure-retry");
    h.perform(UiAction::PlayPause);
    assert!(wait_until(WAIT, || h.controller.player_availability() == PlayerAvailability::Running));
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::PlayPause)));

    // A typed host failure is a playback failure, never an app panic/crash.
    h.host.set_host_failed(true);
    h.controller.report_host_failure(
        "player host crashed 4 times within 60 s; manual restart required".into(),
    );
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::PlayerAvailability(PlayerAvailability::Unavailable { reason })
                    if reason.contains("crashed 4 times")
            )
        })
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PlayerAvailability(PlayerAvailability::Unavailable { reason })
            if reason.contains("crashed 4 times")
    )));
    assert!(!h.lifecycle.is_crashed(), "host failure must not enter the crash screen");
    assert!(!h.state.is_blocked(), "host failure must not block app state writes");

    // Browsing/navigation stays available while the player is unavailable.
    h.perform(UiAction::Navigate(Route::Album { id: "MPREb_demo_01".into() }));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::PageLoaded { route, .. } if matches!(route, Route::Album { .. })
            )
        })
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PageLoaded { route, .. } if matches!(route, Route::Album { .. })
    )));

    // Explicit "Try again" restarts the failed host and clears the failure once
    // the supervisor reports it running again.
    h.perform(UiAction::RetryStream);
    assert!(wait_until(WAIT, || h.host.calls().contains(&HostCall::RetryHost)));
    assert_eq!(h.controller.player_availability(), PlayerAvailability::Starting);
    assert!(!h.host.host_failed(), "retry clears the failed host flag");
    h.controller.report_player_availability(PlayerAvailability::Running);
    assert_eq!(h.controller.player_availability(), PlayerAvailability::Running);

    // Playback works again after the successful retry.
    h.perform(UiAction::PlayTrack {
        video_id: "after_retry".into(),
        playlist_id: None,
        queue_index: None,
        as_video: false,
    });
    assert!(wait_until(WAIT, || h.player.executed().iter().any(|command| matches!(
        command,
        Command::Navigate(target) if target.video_id == "after_retry"
    ))));
    assert_eq!(h.controller.player_availability(), PlayerAvailability::Running);

    // A user Play/next action while failed also restarts the host instead of
    // silently clearing the failure state.
    h.host.set_host_failed(true);
    h.controller.report_host_failure(
        "player host crashed 4 times within 60 s; manual restart required".into(),
    );
    assert!(matches!(h.controller.player_availability(), PlayerAvailability::Unavailable { .. }));
    let retries_before = h.host.calls().iter().filter(|call| **call == HostCall::RetryHost).count();
    h.perform(UiAction::Pause);
    assert!(wait_until(WAIT, || {
        h.host.calls().iter().filter(|call| **call == HostCall::RetryHost).count() > retries_before
    }));
    assert_eq!(h.controller.player_availability(), PlayerAvailability::Starting);
    h.controller.report_player_availability(PlayerAvailability::Running);
    assert_eq!(h.controller.player_availability(), PlayerAvailability::Running);
}

#[test]
fn failed_host_retry_reports_reason_and_stays_unavailable() {
    let mut h = Harness::new("host-retry-fail");
    h.perform(UiAction::PlayPause);
    assert!(wait_until(WAIT, || h.controller.player_availability() == PlayerAvailability::Running));
    h.host.set_host_failed(true);
    h.controller.report_host_failure("WebView2 Runtime is not installed".into());
    assert!(matches!(h.controller.player_availability(), PlayerAvailability::Unavailable { .. }));
    h.host.set_retry_host_fails(true);
    h.perform(UiAction::RetryStream);
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::PlayerAvailability(PlayerAvailability::Unavailable { reason })
                    if reason.contains("Playback couldn't restart")
            )
        })
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PlayerAvailability(PlayerAvailability::Unavailable { reason })
            if reason.contains("Playback couldn't restart")
    )));
    assert!(!h.lifecycle.is_crashed());
    assert!(!h.state.is_blocked());
}

#[test]
fn sign_in_says_it_is_unavailable_until_something_implements_it() {
    let mut h = Harness::new("sign-in-unavailable");
    h.perform(UiAction::OpenSignIn);
    let unavailable = |events: &[UiEvent]| {
        events.iter().any(|event| {
            matches!(event, UiEvent::Notice(toast) if toast.text(1) == "Sign-in isn't available in this build.")
        })
    };
    assert!(unavailable(&h.events_until(WAIT, unavailable)));

    struct Counting(std::sync::atomic::AtomicUsize);
    impl ytm_app::sign_in_start::SignInStarter for Counting {
        fn start_sign_in(&self) -> Result<(), ytm_core::CoreError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }
    let counting = std::sync::Arc::new(Counting(Default::default()));
    h.controller.set_sign_in(counting.clone());
    h.perform(UiAction::OpenSignIn);
    h.perform(UiAction::Navigate(Route::SignIn));
    assert!(wait_until(WAIT, || counting.0.load(std::sync::atomic::Ordering::SeqCst) == 2));
}

#[test]
fn the_sleep_timer_pauses_and_can_be_switched_off() {
    let mut h = Harness::new("sleep");
    h.player.set_state(playing_track("demo_track_07"));
    let _ = h.channel.drain();
    h.perform(UiAction::SetSleepTimer { minutes: Some(30) });
    h.perform(UiAction::SetSleepTimer { minutes: None });
    h.perform(UiAction::SetSleepTimer { minutes: Some(0) });
    let paused = |events: &[UiEvent]| {
        events.iter().any(|event| {
            matches!(event, UiEvent::Notice(toast) if toast.text(1).starts_with("Sleep timer"))
        })
    };
    assert!(paused(&h.events_until(WAIT, paused)));
}
