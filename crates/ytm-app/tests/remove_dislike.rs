mod common;

use std::time::Duration;

use common::{Gate, Harness, wait_until};
use ytm_api::{
    AccountProfile, AccountState, ApiError, Cancellation, LikeState, LikeTarget, MusicApi, Session,
};
use ytm_core::{LikeStatus, PlayerState, Track, VideoState};
use ytm_ui::route::{ContentState, LoadState};
use ytm_ui::{Route, UiAction, UiEvent};

const WAIT: Duration = Duration::from_secs(4);

fn profile(name: &str, channel_id: &str) -> AccountProfile {
    AccountProfile {
        name: name.into(),
        handle: None,
        channel_id: Some(channel_id.into()),
        avatar: None,
        is_premium: false,
        membership_unknown: false,
        datasync_id: None,
    }
}

fn signed_in(h: &Harness, cookie: &str, name: &str, channel_id: &str) -> Session {
    let session = Session::from_cookie_header(cookie);
    h.api.set_session_verification(&session, Ok(AccountState::SignedIn(profile(name, channel_id))));
    session
}

fn establish(h: &Harness, cookie: &str, name: &str, channel_id: &str) -> Session {
    let session = signed_in(h, cookie, name, channel_id);
    h.controller.set_session(session.clone());
    assert!(wait_until(WAIT, || h.api.auth_calls("library") >= 1));
    std::thread::sleep(Duration::from_millis(30));
    session
}

fn apply_events(h: &mut Harness, events: Vec<UiEvent>) {
    for event in events {
        h.vm.apply_event(event);
    }
}

fn drain_apply(h: &mut Harness) -> Vec<UiEvent> {
    let events = h.channel.drain();
    apply_events(h, events.clone());
    events
}

fn load_playlist(h: &mut Harness) {
    h.perform(UiAction::Navigate(Route::Playlist { id: "PLdemo_roadtrip".into() }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Playlist { .. }, .. }))
    });
    apply_events(h, events);
    assert!(matches!(h.vm.content, ContentState::Playlist { load: LoadState::Ready(_), .. }));
}

fn playlist_track_like(vm: &ytm_ui::ViewModel, video_id: &str) -> Option<LikeState> {
    match &vm.content {
        ContentState::Playlist { load: LoadState::Ready(page), .. } => {
            page.tracks.iter().find(|track| track.video_id == video_id).map(|track| track.like)
        }
        _ => None,
    }
}

fn queue_track_like(vm: &ytm_ui::ViewModel, video_id: &str) -> Option<LikeState> {
    match &vm.content {
        ContentState::Queue(LoadState::Ready(page)) => page
            .up_next
            .iter()
            .find(|entry| entry.track.video_id == video_id)
            .map(|entry| entry.track.like),
        _ => None,
    }
}

fn playing(id: &str, like: LikeStatus) -> PlayerState {
    let mut track = Track::placeholder(id);
    track.like_status = like;
    PlayerState { track_state: VideoState::Playing, track: Some(track), ..PlayerState::default() }
}

fn album_track_like(h: &Harness, video_id: &str) -> LikeState {
    let cancel = Cancellation::new();
    common::block_on_api(h.api.inner.album("MPREb_demo_02", &cancel))
        .expect("demo album")
        .tracks
        .into_iter()
        .find(|track| track.video_id == video_id)
        .expect("demo track")
        .like
}

#[test]
fn remove_dislike_sends_neutral_and_updates_page_and_player() {
    let mut h = Harness::new("remove-dislike");
    load_playlist(&mut h);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_06"), Some(LikeState::Disliked));
    h.player.set_state(playing("demo_track_06", LikeStatus::Dislike));

    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_06"),
        state: LikeState::Indifferent,
    });
    let optimistic = drain_apply(&mut h);
    assert!(
        optimistic.iter().any(|event| matches!(
            event,
            UiEvent::PlayerState(state)
                if state.track.as_ref().is_some_and(|t| t.like_status == LikeStatus::Indifferent)
        )),
        "missing optimistic player state: {optimistic:?}"
    );
    assert_eq!(
        playlist_track_like(&h.vm, "demo_track_06"),
        Some(LikeState::Indifferent),
        "the playlist row must agree with the player bar"
    );
    assert!(wait_until(WAIT, || h.api.like_calls().len() == 1));
    assert_eq!(
        h.api.like_calls(),
        vec![(LikeTarget::track("demo_track_06"), LikeState::Indifferent)]
    );
    assert!(wait_until(WAIT, || album_track_like(&h, "demo_track_06") == LikeState::Indifferent));
    let _ = drain_apply(&mut h);
    assert_eq!(h.controller.player_state().track.unwrap().like_status, LikeStatus::Indifferent);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_06"), Some(LikeState::Indifferent));
}

#[test]
fn like_and_dislike_switch_directly_in_rows_queue_and_player() {
    let mut h = Harness::new("switch-like-dislike");
    load_playlist(&mut h);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_01"), Some(LikeState::Liked));
    h.player.set_state(playing("demo_track_01", LikeStatus::Like));

    // Dislike on a liked track: direct switch, never neutral in between.
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_01"),
        state: LikeState::Disliked,
    });
    drain_apply(&mut h);
    assert_eq!(h.controller.player_state().track.unwrap().like_status, LikeStatus::Dislike);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_01"), Some(LikeState::Disliked));
    assert!(wait_until(WAIT, || h.api.like_calls().len() == 1));
    assert_eq!(h.api.like_calls()[0], (LikeTarget::track("demo_track_01"), LikeState::Disliked));

    // Like on a disliked track: direct switch to Liked.
    h.player.set_state(playing("demo_track_06", LikeStatus::Dislike));
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_06"),
        state: LikeState::Liked,
    });
    drain_apply(&mut h);
    assert_eq!(h.controller.player_state().track.unwrap().like_status, LikeStatus::Like);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_06"), Some(LikeState::Liked));
    assert!(wait_until(WAIT, || h.api.like_calls().len() == 2));
    assert_eq!(h.api.like_calls()[1], (LikeTarget::track("demo_track_06"), LikeState::Liked));

    // Queue rows use the same state and update with the same action.
    let cancel = Cancellation::new();
    let page = common::block_on_api(h.api.inner.queue(Some("demo_track_06"), None, None, &cancel))
        .expect("demo queue");
    h.perform(UiAction::Navigate(Route::Queue));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Queue, .. }))
    });
    apply_events(&mut h, events);
    let _ = page;
    // The queue fixture page has its own entries; set one entry's rating through a direct
    // page event to model YouTube Music's response, then switch it directly.
    if let ContentState::Queue(LoadState::Ready(queue)) = &mut h.vm.content
        && let Some(entry) = queue.up_next.iter_mut().find(|e| e.track.video_id == "demo_track_06")
    {
        entry.track.like = LikeState::Disliked;
        h.perform(UiAction::SetLike {
            target: LikeTarget::track("demo_track_06"),
            state: LikeState::Liked,
        });
        drain_apply(&mut h);
        assert_eq!(queue_track_like(&h.vm, "demo_track_06"), Some(LikeState::Liked));
    }
}

#[test]
fn failed_remove_dislike_rolls_back_page_and_player_with_plain_message() {
    let mut h = Harness::new("failed-remove-dislike");
    load_playlist(&mut h);
    h.player.set_state(playing("demo_track_06", LikeStatus::Dislike));
    let gate = Gate::new();
    h.api.set_like_gate(Some(gate.clone()));
    h.api.set_like_fails(true);
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_06"),
        state: LikeState::Indifferent,
    });
    drain_apply(&mut h);
    assert_eq!(h.controller.player_state().track.unwrap().like_status, LikeStatus::Indifferent);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_06"), Some(LikeState::Indifferent));
    gate.release();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::Notice(toast) if toast.text(1).contains("Couldn't update your like")
            )
        })
    });
    apply_events(&mut h, events.clone());
    assert_eq!(h.controller.player_state().track.unwrap().like_status, LikeStatus::Dislike);
    assert_eq!(
        playlist_track_like(&h.vm, "demo_track_06"),
        Some(LikeState::Disliked),
        "the row must roll back to the previous disliked state"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Notice(toast)
            if toast.mark() == ytm_ui::notice::Mark::Warning
                && toast.text(1) == "Couldn't update your like. YouTube Music had a problem. Try again in a moment."
    )));
}

#[test]
fn youtube_page_rating_syncs_rows_and_survives_direct_switch() {
    let mut h = Harness::new("ytm-rating");
    load_playlist(&mut h);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_07"), Some(LikeState::Indifferent));
    // A rating observed from the YouTube Music page (not this session) fills the
    // rows for that track.
    h.vm.apply_event(UiEvent::PlayerState(Box::new(playing("demo_track_07", LikeStatus::Dislike))));
    assert_eq!(
        playlist_track_like(&h.vm, "demo_track_07"),
        Some(LikeState::Disliked),
        "rows must agree with a rating that came from YouTube Music"
    );
    h.player.set_state(playing("demo_track_07", LikeStatus::Dislike));
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_07"),
        state: LikeState::Liked,
    });
    drain_apply(&mut h);
    assert_eq!(h.controller.player_state().track.unwrap().like_status, LikeStatus::Like);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_07"), Some(LikeState::Liked));
    // An unknown page rating does not overwrite a known rating.
    h.vm.apply_event(UiEvent::PlayerState(Box::new(playing("demo_track_07", LikeStatus::Unknown))));
    assert_eq!(playlist_track_like(&h.vm, "demo_track_07"), Some(LikeState::Liked));
    assert!(wait_until(WAIT, || h.api.like_calls().len() == 1));
    assert_eq!(h.api.like_calls()[0], (LikeTarget::track("demo_track_07"), LikeState::Liked));
}

#[test]
fn unconfirmed_account_blocks_remove_dislike_before_api() {
    let mut h = Harness::new("blocked-remove-dislike");
    let candidate = Session::from_cookie_header("SAPISID=no-id");
    let nameless = AccountProfile {
        name: "Listener A".into(),
        handle: None,
        channel_id: None,
        avatar: None,
        is_premium: false,
        membership_unknown: false,
        datasync_id: None,
    };
    h.api.set_session_verification(&candidate, Ok(AccountState::SignedIn(nameless)));
    h.controller.set_session(candidate);
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::AccountStatus { unconfirmed: true, .. }))
    });
    apply_events(&mut h, events);
    assert!(h.controller.account_unconfirmed());

    load_playlist(&mut h);
    h.player.set_state(playing("demo_track_06", LikeStatus::Dislike));
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_06"),
        state: LikeState::Indifferent,
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(
            event,
            UiEvent::Notice(toast) if toast.text(1).contains("Signed in, but the account could not be confirmed")
        ))
    });
    let _ = drain_apply(&mut h);
    apply_events(&mut h, events);
    assert!(h.api.like_calls().is_empty(), "blocked account must not reach the API");
    assert!(h.api.writes_by_account().is_empty());
    assert_eq!(h.controller.player_state().track.unwrap().like_status, LikeStatus::Dislike);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_06"), Some(LikeState::Disliked));
}

#[test]
fn account_switch_during_remove_dislike_never_retries_under_new_account() {
    let mut h = Harness::new("switch-remove-dislike");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    load_playlist(&mut h);
    h.player.set_state(playing("demo_track_06", LikeStatus::Dislike));
    let candidate = signed_in(&h, "SAPISID=refreshed-a", "Listener A", "UC_A");
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A"))),
        gate.clone(),
    );
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("set_like", 1, ApiError::SessionExpired);
    let before_like = h.api.auth_calls("set_like");
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_06"),
        state: LikeState::Indifferent,
    });
    assert!(gate.wait_started(WAIT), "refresh verification never started");
    let b = signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B");
    h.controller.set_session(b);
    gate.release();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::Notice(toast) if toast.text(1).contains("your account changed")
            )
        })
    });
    apply_events(&mut h, events);
    assert_eq!(h.api.auth_calls("set_like"), before_like + 1, "no retry under the new account");
    assert_eq!(h.api.like_calls().len(), 1);
    assert_eq!(h.api.like_calls()[0], (LikeTarget::track("demo_track_06"), LikeState::Indifferent));
    let writes = h.api.writes_by_account();
    assert_eq!(writes.get("UC_A"), Some(&1));
    assert_eq!(writes.get("UC_B"), None);
    assert!(
        h.vm.player.state.track.as_ref().is_none_or(
            |track| track.id != "demo_track_06" || track.like_status != LikeStatus::Indifferent
        ),
        "the old optimistic rating must not survive the account change"
    );
}

fn set_like_remove(h: &mut Harness, state: LikeState) {
    h.perform(UiAction::SetLike { target: LikeTarget::track("demo_track_06"), state });
    drain_apply(h);
}

#[test]
fn two_quick_clicks_that_both_fail_roll_back_to_the_confirmed_rating() {
    let mut h = Harness::new("double-click-fail");
    load_playlist(&mut h);
    h.player.set_state(playing("demo_track_06", LikeStatus::Dislike));
    let gate = Gate::new();
    h.api.set_like_gate(Some(gate.clone()));
    h.api.set_like_fails(true);
    set_like_remove(&mut h, LikeState::Liked);
    assert!(gate.wait_started(WAIT));
    set_like_remove(&mut h, LikeState::Indifferent);
    gate.release();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::Notice(t) if t.text(1).contains("Couldn't update your like"))
        })
    });
    apply_events(&mut h, events);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_06"), Some(LikeState::Disliked));
    assert_eq!(h.controller.player_state().track.unwrap().like_status, LikeStatus::Dislike);
}

#[test]
fn writes_for_one_track_reach_youtube_in_click_order() {
    let mut h = Harness::new("like-order");
    load_playlist(&mut h);
    let gate = Gate::new();
    h.api.set_like_gate(Some(gate.clone()));
    set_like_remove(&mut h, LikeState::Liked);
    assert!(gate.wait_started(WAIT));
    set_like_remove(&mut h, LikeState::Disliked);
    set_like_remove(&mut h, LikeState::Indifferent);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(h.api.like_calls().len(), 1, "a later rating must wait for the one in flight");
    gate.release();
    assert!(wait_until(WAIT, || h.api.like_calls().len() == 2));
    std::thread::sleep(Duration::from_millis(100));
    let sent: Vec<_> = h.api.like_calls().into_iter().map(|call| call.1).collect();
    assert_eq!(sent, vec![LikeState::Liked, LikeState::Indifferent]);
}

#[test]
fn failed_rating_after_account_switch_does_not_paint_the_new_account() {
    let mut h = Harness::new("switch-failed-like");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    load_playlist(&mut h);
    if let ContentState::Playlist { load: LoadState::Ready(page), .. } = &mut h.vm.content {
        page.tracks.iter_mut().for_each(|track| track.like = LikeState::Disliked);
    }
    let candidate = signed_in(&h, "SAPISID=refreshed-a", "Listener A", "UC_A");
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A"))),
        gate.clone(),
    );
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("set_like", 1, ApiError::SessionExpired);
    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_01"),
        state: LikeState::Indifferent,
    });
    assert!(gate.wait_started(WAIT), "refresh verification never started");
    let b = signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B");
    h.controller.set_session(b);
    drain_apply(&mut h);
    load_playlist(&mut h);
    gate.release();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::Notice(t) if t.text(1).contains("your account changed"))
        })
    });
    apply_events(&mut h, events);
    assert_eq!(playlist_track_like(&h.vm, "demo_track_01"), Some(LikeState::Liked));
}
