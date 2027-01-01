mod common;

use std::time::Duration;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{Gate, Harness, HostCall, QueueRunner, SessionCall, wait_until};
use ytm_api::{
    AccountProfile, AccountState, ApiError, LibrarySection, LikeState, LikeTarget, Session,
};
use ytm_core::{Command, LikeStatus, PlayerState, Track, VideoState};
use ytm_ui::route::{ContentState, LoadState};
use ytm_ui::{Route, UiAction, UiEvent};

const WAIT: Duration = Duration::from_secs(4);

fn profile(name: &str, channel_id: &str, premium: bool) -> AccountProfile {
    AccountProfile {
        name: name.into(),
        handle: None,
        channel_id: Some(channel_id.into()),
        datasync_id: None,
        avatar: None,
        is_premium: premium,
        membership_unknown: false,
    }
}

/// A host-shaped session: only the cookie header (and optional request context),
/// never an `AccountProfile`, exactly like the real player host export.
fn host_session(cookie: &str) -> Session {
    Session::from_cookie_header(cookie)
}

fn signed_in(h: &Harness, cookie: &str, name: &str, channel_id: &str) -> Session {
    let session = host_session(cookie);
    h.api.set_session_verification(
        &session,
        Ok(AccountState::SignedIn(profile(name, channel_id, false))),
    );
    session
}

fn signed_in_with(h: &Harness, session: Session, account: AccountProfile) -> Session {
    h.api.set_session_verification(&session, Ok(AccountState::SignedIn(account)));
    session
}

fn establish(h: &Harness, cookie: &str, name: &str, channel_id: &str) -> Session {
    let session = signed_in(h, cookie, name, channel_id);
    h.controller.set_session(session.clone());
    // `set_session` starts one background playlist-choice fetch. Wait for it to
    // leave the fake API before arming auth failures/count baselines.
    assert!(wait_until(WAIT, || h.api.auth_calls("library") >= 1));
    std::thread::sleep(Duration::from_millis(30));
    session
}

fn rotate_calls(h: &Harness, cookie: &str) -> usize {
    h.sink
        .calls()
        .into_iter()
        .filter(|call| *call == SessionCall::Rotate(Some(cookie.to_string())))
        .count()
}

fn toasts_with(events: &[UiEvent], needle: &str) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains(needle)))
        .count()
}

#[test]
fn refresh_works_and_retries_the_request_once() {
    let mut h = Harness::new("refresh-works");
    h.controller.set_session_refresh_min_interval(Duration::from_secs(60));
    establish(&h, "SAPISID=initial", "Listener A", "UC_A");
    let candidate = signed_in(&h, "SAPISID=refreshed", "Listener A", "UC_A");
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    let before = h.api.auth_calls("library");

    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    });

    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    );
    assert_eq!(h.api.auth_calls("library"), before + 2, "one failed attempt plus one retry");
    assert_eq!(h.host.refresh_calls(), 1);
    assert_eq!(rotate_calls(&h, "SAPISID=refreshed"), 1);
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=refreshed");
    // The verified account metadata from the existing in-memory session survives.
    assert_eq!(
        h.controller.current_session().unwrap().account().map(|p| p.channel_id.clone()),
        Some(Some("UC_A".to_string()))
    );
    assert!(matches!(h.controller.account(), AccountState::SignedIn(_)));
    assert!(!events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))));
}

#[test]
fn refresh_failure_enters_the_clear_sign_in_again_state() {
    for reply in ["error", "none"] {
        let mut h = Harness::new(&format!("refresh-fails-{reply}"));
        establish(&h, "SAPISID=initial", "Listener A", "UC_A");
        if reply == "error" {
            h.host.push_refresh_error("player export failed");
        } else {
            h.host.push_refresh_none();
        }
        h.api.fail_next_auth("library", 1, ApiError::NotSignedIn);
        let before = h.api.auth_calls("library");

        h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
        let events = h.events_until(WAIT, |events| {
            events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired)))
        });

        assert!(
            events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))),
            "expected Expired account for {reply}: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::Notice(toast) if toast.text(1).contains("sign-in expired")
        )));
        assert_eq!(h.host.refresh_calls(), 1);
        assert_eq!(h.api.auth_calls("library"), before + 1, "failed refresh must not retry");
        assert!(h.controller.current_session().is_none());
        assert_eq!(h.controller.account(), AccountState::Expired);
        assert!(matches!(h.sink.calls().last(), Some(SessionCall::Set(None))));
    }
}

#[test]
fn refresh_works_for_a_forbidden_unauthorised_response() {
    let mut h = Harness::new("refresh-forbidden");
    establish(&h, "SAPISID=initial", "Listener A", "UC_A");
    let candidate = signed_in(&h, "SAPISID=forbidden-refresh", "Listener A", "UC_A");
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth(
        "library",
        1,
        ApiError::Server { status: 403, message: "forbidden".into() },
    );
    let before = h.api.auth_calls("library");
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    );
    assert_eq!(h.api.auth_calls("library"), before + 2);
    assert_eq!(h.host.refresh_calls(), 1);
    assert_eq!(rotate_calls(&h, "SAPISID=forbidden-refresh"), 1);
    assert!(matches!(h.controller.account(), AccountState::SignedIn(_)));
}

#[test]
fn parallel_requests_cause_one_refresh_and_both_retry() {
    let mut h = Harness::new("refresh-parallel");
    h.controller.set_session_refresh_min_interval(Duration::from_secs(60));
    establish(&h, "SAPISID=initial", "Listener A", "UC_A");
    let gate = Gate::new();
    h.host.set_refresh_gate(Some(gate.clone()));
    let candidate = signed_in(&h, "SAPISID=parallel-refresh", "Listener A", "UC_A");
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("add_to_playlist", 2, ApiError::SessionExpired);

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    assert!(gate.wait_started(WAIT), "first refresh never reached the fake host");
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        video_id: "demo_track_02".into(),
    });
    assert!(wait_until(WAIT, || h.api.auth_calls("add_to_playlist") >= 2));
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(h.host.refresh_calls(), 1, "second caller must wait, not export again");
    gate.release();

    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 2);
    assert_eq!(toasts_with(&events, "Added to playlist"), 2);
    assert_eq!(h.host.refresh_calls(), 1);
    assert_eq!(h.api.auth_calls("add_to_playlist"), 4, "2 failed attempts + 2 retries");
    assert_eq!(rotate_calls(&h, "SAPISID=parallel-refresh"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_A"), Some(&4));
    assert_eq!(h.api.writes_by_account().get("UC_B"), None);
    assert!(h.controller.current_session().is_some());
    assert!(matches!(h.controller.account(), AccountState::SignedIn(_)));
}

#[test]
fn one_retry_only_and_rate_limit_does_not_export_again() {
    let mut h = Harness::new("refresh-rate-limit");
    h.controller.set_session_refresh_min_interval(Duration::from_secs(60));
    establish(&h, "SAPISID=initial", "Listener A", "UC_A");
    let candidate = signed_in(&h, "SAPISID=first-refresh", "Listener A", "UC_A");
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("add_to_playlist", 1, ApiError::SessionExpired);

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("Added to playlist")))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Notice(toast) if toast.text(1).contains("Added to playlist")
    )));
    assert_eq!(h.host.refresh_calls(), 1);

    h.api.fail_next_auth("add_to_playlist", 1, ApiError::SessionExpired);
    let before = h.api.auth_calls("add_to_playlist");
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        video_id: "demo_track_02".into(),
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired)))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))));
    assert_eq!(h.host.refresh_calls(), 1, "rate limit must suppress a second export");
    assert_eq!(h.api.auth_calls("add_to_playlist"), before + 1, "no retry after rate limit");
    assert!(h.controller.current_session().is_none());
}

#[test]
fn reinstalling_the_same_session_keeps_generation_and_pending_page() {
    let mut h = Harness::new("same-session-idempotent");
    let gate = Gate::new();
    h.api.set_home_gate(Some(gate.clone()));
    let session = signed_in(&h, "SAPISID=same", "Listener A", "UC_A");
    h.controller.set_session(session.clone());
    let generation = h.controller.session_generation();

    h.perform(UiAction::Navigate(Route::Home));
    assert!(gate.wait_started(WAIT), "home request never reached the fake API");
    h.controller.set_session(session);
    assert_eq!(
        h.controller.session_generation(),
        generation,
        "re-installing the same cookie must not start a new session generation"
    );
    gate.release();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Home, .. }))
    });
    assert!(
        events.iter().any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Home, .. })),
        "pending page was dropped by a duplicate session install: {events:?}"
    );
}

#[test]
fn account_change_meanwhile_discards_the_stale_refresh() {
    let mut h = Harness::new("refresh-account-change");
    establish(&h, "SAPISID=initial-a", "Listener A", "UC_A");
    let gate = Gate::new();
    h.host.set_refresh_gate(Some(gate.clone()));
    h.host.push_refresh_session(signed_in(&h, "SAPISID=stale-refresh-a", "Listener A", "UC_A"));
    h.api.fail_next_auth("add_to_playlist", 1, ApiError::SessionExpired);

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    assert!(gate.wait_started(WAIT));

    // The user switches account while the old export is still in flight.
    h.controller.set_session(signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B"));
    assert!(wait_until(WAIT, || {
        h.controller.current_session().map(|session| session.cookie_header().to_string())
            == Some("SAPISID=account-b".to_string())
    }));
    gate.release();
    std::thread::sleep(Duration::from_millis(120));

    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=account-b");
    assert_eq!(
        h.controller.current_session().unwrap().account().map(|p| p.channel_id.clone()),
        Some(Some("UC_B".to_string()))
    );
    assert_eq!(rotate_calls(&h, "SAPISID=stale-refresh-a"), 0);
    assert!(matches!(
        h.sink.calls().last(),
        Some(SessionCall::Set(Some(cookie))) if cookie == "SAPISID=account-b"
    ));
    assert_eq!(h.host.refresh_calls(), 1);
    assert_eq!(toasts_with(&h.controller.drain_events(), "Added to playlist"), 0);
}

#[test]
fn refreshed_export_for_a_different_account_switches_account_without_retry() {
    let mut h = Harness::new("refresh-profile-mismatch");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let before_generation = h.controller.session_generation();
    // The webview now says it is signed in as a different account; the session
    // object itself carries no profile (like the real host export).
    h.host.push_refresh_session(signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B"));
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")
    )));
    assert!(!events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))));
    let b_pos = events
        .iter()
        .position(|event| matches!(
            event,
            UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")
        ))
        .expect("account B event");
    assert!(
        !events[..b_pos]
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. })),
        "stale account A library page was delivered before the switch: {events:?}"
    );
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=account-b");
    assert!(matches!(
        &h.controller.account(),
        AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_B")
    ));
    assert!(h.controller.session_generation() > before_generation);
    assert_eq!(h.host.refresh_calls(), 1);
    assert_eq!(rotate_calls(&h, "SAPISID=account-b"), 0);
    assert!(matches!(
        h.sink.calls().last(),
        Some(SessionCall::Set(Some(cookie))) if cookie == "SAPISID=account-b"
    ));
}

#[test]
fn sign_out_meanwhile_does_not_reinstall_the_refreshed_session() {
    let mut h = Harness::new("refresh-signed-out");
    establish(&h, "SAPISID=initial-a", "Listener A", "UC_A");
    let gate = Gate::new();
    h.host.set_refresh_gate(Some(gate.clone()));
    h.host.push_refresh_session(host_session("SAPISID=late-refresh"));
    h.api.fail_next_auth("add_to_playlist", 1, ApiError::SessionExpired);

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    assert!(gate.wait_started(WAIT));

    h.perform(UiAction::SignOut);
    assert!(wait_until(WAIT, || {
        h.controller.current_session().is_none()
            && h.controller.account() == AccountState::SignedOut
    }));
    gate.release();
    std::thread::sleep(Duration::from_millis(120));

    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::SignedOut);
    assert_eq!(rotate_calls(&h, "SAPISID=late-refresh"), 0);
    assert!(matches!(h.sink.calls().last(), Some(SessionCall::Set(None))));
    assert_eq!(h.host.refresh_calls(), 1);
    assert_eq!(toasts_with(&h.controller.drain_events(), "Added to playlist"), 0);
}

#[test]
fn silent_account_switch_then_like_never_writes_under_new_account() {
    let mut h = Harness::new("classic-switch-like");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    h.controller.set_session_refresh_min_interval(Duration::from_secs(60));
    // Something else silently switched the webview to account B; the controller only
    // learns about it from the next refused request's fresh webview export.
    h.host.push_refresh_session(signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B"));
    h.api.fail_next_auth("set_like", 1, ApiError::SessionExpired);
    let before_like = h.api.auth_calls("set_like");

    h.perform(UiAction::SetLike {
        target: LikeTarget::track("demo_track_01"),
        state: LikeState::Liked,
    });
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")))
            && toasts_with(events, "your account changed") >= 1
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")
    )));
    assert_eq!(
        toasts_with(&events, "your account changed"),
        1,
        "the like must be reported not done"
    );
    assert_eq!(h.api.auth_calls("set_like"), before_like + 1, "the like must not be retried");
    let writes = h.api.writes_by_account();
    assert_eq!(writes.get("UC_A"), Some(&1), "the failed attempt belonged to account A");
    assert_eq!(writes.get("UC_B"), None, "no like may be sent under account B");
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=account-b");
    assert!(matches!(
        &h.controller.account(),
        AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_B")
    ));
}

#[test]
fn switch_between_401_and_retry_cancels_the_write() {
    let mut h = Harness::new("switch-before-retry");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let candidate = signed_in(&h, "SAPISID=refreshed-a", "Listener A", "UC_A");
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A", false))),
        gate.clone(),
    );
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("add_to_playlist", 1, ApiError::SessionExpired);
    let before_add = h.api.auth_calls("add_to_playlist");

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    assert!(gate.wait_started(WAIT), "verification never started");
    // Account switch while the refresh candidate is still being verified.
    h.controller.set_session(signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B"));
    assert!(matches!(
        &h.controller.account(),
        AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_B")
    ));
    gate.release();
    let events = h.events_until(WAIT, |events| toasts_with(events, "your account changed") >= 1);
    assert_eq!(toasts_with(&events, "your account changed"), 1);
    assert_eq!(h.api.auth_calls("add_to_playlist"), before_add + 1, "no retry after switch");
    let writes = h.api.writes_by_account();
    assert_eq!(writes.get("UC_A"), Some(&1));
    assert_eq!(writes.get("UC_B"), None);
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=account-b");
    assert_eq!(toasts_with(&events, "Added to playlist"), 0);
}

#[test]
fn switch_while_two_requests_wait_cancels_both_retries() {
    let mut h = Harness::new("switch-two-waiters");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let gate = Gate::new();
    h.host.set_refresh_gate(Some(gate.clone()));
    h.host.push_refresh_session(signed_in(&h, "SAPISID=refreshed-a", "Listener A", "UC_A"));
    h.api.fail_next_auth("add_to_playlist", 2, ApiError::SessionExpired);
    let before_add = h.api.auth_calls("add_to_playlist");

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    assert!(gate.wait_started(WAIT));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        video_id: "demo_track_02".into(),
    });
    assert!(wait_until(WAIT, || h.api.auth_calls("add_to_playlist") >= before_add + 2));
    std::thread::sleep(Duration::from_millis(40));

    h.controller.set_session(signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B"));
    gate.release();
    let events = h.events_until(WAIT, |events| toasts_with(events, "your account changed") >= 2);
    assert_eq!(toasts_with(&events, "your account changed"), 2);
    assert_eq!(toasts_with(&events, "Added to playlist"), 0);
    assert_eq!(h.api.auth_calls("add_to_playlist"), before_add + 2, "no waiter may retry");
    let writes = h.api.writes_by_account();
    assert_eq!(writes.get("UC_A"), Some(&2));
    assert_eq!(writes.get("UC_B"), None);
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=account-b");
}

#[test]
fn brand_account_with_same_display_name_is_a_different_account() {
    let mut h = Harness::new("brand-same-name");
    establish(&h, "SAPISID=primary", "Same Display Name", "UC_PRIMARY");
    let before_generation = h.controller.session_generation();
    h.host.push_refresh_session(signed_in(&h, "SAPISID=brand", "Same Display Name", "UC_BRAND"));
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_BRAND")))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_BRAND")
    )));
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=brand");
    assert!(h.controller.session_generation() > before_generation);
    let brand_pos = events
        .iter()
        .position(|event| matches!(
            event,
            UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_BRAND")
        ))
        .expect("brand account event");
    assert!(
        !events[..brand_pos]
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. })),
        "stale primary-account library page was delivered before the switch: {events:?}"
    );
}

#[test]
fn auth_user_context_distinguishes_accounts() {
    let mut h = Harness::new("auth-user-context");
    let primary =
        signed_in_with(&h, host_session("SAPISID=slot0"), profile("Same Person", "UC_SAME", false));
    h.controller.set_session(primary);
    assert!(wait_until(WAIT, || h.api.auth_calls("library") >= 1));
    let before_generation = h.controller.session_generation();
    let second_slot = Session::from_cookie_header("SAPISID=slot1").with_auth_user(1);
    let second_slot = signed_in_with(&h, second_slot, profile("Same Person", "UC_SAME", false));
    h.host.push_refresh_session(second_slot);
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    assert!(wait_until(WAIT, || {
        h.controller.current_session().map(|s| s.auth_user()) == Some(1)
    }));
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=slot1");
    assert!(h.controller.session_generation() > before_generation);
}

#[test]
fn normal_brand_account_refresh_keeps_page_context_and_allows_writes() {
    let mut h = Harness::new("brand-page-refresh");
    let session = Session::from_cookie_header("SAPISID=brand-initial")
        .with_auth_user(1)
        .with_page_id("BRAND_PAGE");
    let session = signed_in_with(&h, session, profile("Brand", "UC_BRAND", false));
    h.controller.set_session(session);
    assert!(wait_until(WAIT, || h.api.auth_calls("library") >= 1));
    std::thread::sleep(Duration::from_millis(30));
    let generation = h.controller.session_generation();

    let candidate = Session::from_cookie_header("SAPISID=brand-refreshed")
        .with_auth_user(1)
        .with_page_id("BRAND_PAGE");
    let candidate = signed_in_with(&h, candidate, profile("Brand", "UC_BRAND", false));
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    );
    let current = h.controller.current_session().expect("brand session");
    assert_eq!(current.cookie_header(), "SAPISID=brand-refreshed");
    assert_eq!(current.auth_user(), 1);
    assert_eq!(current.page_id(), Some("BRAND_PAGE"));
    assert_eq!(
        h.controller.session_generation(),
        generation,
        "normal brand refresh is same-account"
    );
    assert!(!h.controller.account_checking());
    assert!(!h.controller.account_context_invalid());

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 1);
    assert_eq!(toasts_with(&events, "Added to playlist"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_BRAND"), Some(&1));
}

#[test]
fn switching_between_personal_and_brand_accounts_bumps_generation_both_ways() {
    let mut h = Harness::new("personal-brand-switch");
    let brand =
        Session::from_cookie_header("SAPISID=brand").with_auth_user(1).with_page_id("BRAND_PAGE");
    let brand = signed_in_with(&h, brand, profile("Same Channel", "UC_SAME", false));
    h.controller.set_session(brand);
    assert!(wait_until(WAIT, || h.api.auth_calls("library") >= 1));
    std::thread::sleep(Duration::from_millis(30));
    let brand_generation = h.controller.session_generation();

    // Brand -> personal: the validated context says no delegated session id.
    let personal = Session::from_cookie_header("SAPISID=personal").with_auth_user(1);
    let personal = signed_in_with(&h, personal, profile("Same Channel", "UC_SAME", false));
    h.host.push_refresh_session(personal);
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    assert!(wait_until(WAIT, || h.controller.session_generation() > brand_generation));
    let current = h.controller.current_session().expect("personal session");
    assert_eq!(current.cookie_header(), "SAPISID=personal");
    assert_eq!(current.page_id(), None);
    let personal_generation = h.controller.session_generation();
    std::thread::sleep(Duration::from_millis(80));
    let _ = h.controller.drain_events();

    // Personal -> brand.
    let brand_again = Session::from_cookie_header("SAPISID=brand-again")
        .with_auth_user(1)
        .with_page_id("BRAND_PAGE");
    let brand_again = signed_in_with(&h, brand_again, profile("Same Channel", "UC_SAME", false));
    h.host.push_refresh_session(brand_again);
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    // The page was just read, so a visit would not ask; an explicit refresh does.
    h.perform(UiAction::Refresh);
    assert!(wait_until(WAIT, || h.controller.session_generation() > personal_generation));
    let current = h.controller.current_session().expect("brand session");
    assert_eq!(current.cookie_header(), "SAPISID=brand-again");
    assert_eq!(current.page_id(), Some("BRAND_PAGE"));
}

#[test]
fn unverified_network_failure_is_not_permanent_and_never_retries() {
    let mut h = Harness::new("verify-network-failure");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let candidate = host_session("SAPISID=offline-refresh");
    h.api.set_session_verification(&candidate, Err(ApiError::Offline));
    h.host.push_refresh_session(candidate.clone());
    h.api.fail_next_auth("add_to_playlist", 1, ApiError::SessionExpired);
    let before_add = h.api.auth_calls("add_to_playlist");
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired)))
            && events.iter().any(|event| {
                matches!(
                    event,
                    UiEvent::Notice(toast) if toast.text(1).contains("sign-in expired")
                )
            })
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Notice(toast) if toast.text(1).contains("sign-in expired")
    )));
    assert_eq!(h.api.auth_calls("add_to_playlist"), before_add + 1, "unverified must not retry");
    assert_eq!(h.api.writes_by_account().get("UC_A"), Some(&1));
    assert_eq!(h.api.writes_by_account().get("UC_B"), None);
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::Expired);
    assert!(!h.sink.calls().iter().any(|call| matches!(
        call,
        SessionCall::Rotate(Some(cookie)) | SessionCall::Set(Some(cookie))
            if cookie == "SAPISID=offline-refresh"
    )));
    assert!(
        !h.host.calls().iter().any(|call| matches!(call, HostCall::SignOut)),
        "a verification network failure must not clear the webview sign-in"
    );

    // Network recovers and a later sign-in/import succeeds; the user is not
    // permanently signed out.
    h.api.set_session_verification(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A", false))),
    );
    h.controller.set_session(candidate.clone());
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=offline-refresh");
    assert!(matches!(h.controller.account(), AccountState::SignedIn(_)));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 1);
    assert_eq!(toasts_with(&events, "Added to playlist"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_A"), Some(&2));
}

#[test]
fn missing_identifier_keeps_session_for_reads_refuses_writes_and_try_again_confirms() {
    let mut h = Harness::new("verify-no-id");
    let candidate = host_session("SAPISID=no-id");
    let nameless = AccountProfile {
        name: "Listener A".into(),
        handle: None,
        channel_id: None,
        datasync_id: None,
        avatar: None,
        is_premium: false,
        membership_unknown: false,
    };
    h.api.set_session_verification(&candidate, Ok(AccountState::SignedIn(nameless)));
    h.controller.set_session(candidate.clone());
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::AccountStatus { unconfirmed: true, .. }))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::AccountStatus { checking: false, unconfirmed: true, context_invalid: false }
    )));
    assert!(h.controller.account_unconfirmed());
    assert!(!h.controller.account_checking());
    assert!(h.controller.current_session().is_some());
    assert!(matches!(h.controller.account(), AccountState::SignedIn(_)));

    // Reads still work.
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    );

    // Writes are refused with the explicit message and never reach the API.
    let before_add = h.api.auth_calls("add_to_playlist");
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "Signed in, but the account could not be confirmed") >= 1
    });
    assert!(toasts_with(&events, "Signed in, but the account could not be confirmed") >= 1);
    assert_eq!(h.api.auth_calls("add_to_playlist"), before_add);
    assert!(h.api.writes_by_account().is_empty());

    // Try again with the same session now returning a stable channel id.
    h.api.set_session_verification(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_NEW", false))),
    );
    h.host.push_refresh_session(candidate.clone());
    h.controller.dispatch(UiAction::RetryAccountVerification);
    assert!(wait_until(WAIT, || !h.controller.account_unconfirmed()));
    assert!(!h.controller.account_checking());
    assert!(matches!(
        &h.controller.account(),
        AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_NEW")
    ));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 1);
    assert_eq!(toasts_with(&events, "Added to playlist"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_NEW"), Some(&1));
}

#[test]
fn sign_out_during_refresh_verification_does_not_install() {
    let mut h = Harness::new("signout-verify-refresh");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let candidate = signed_in(&h, "SAPISID=refreshed-a", "Listener A", "UC_A");
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A", false))),
        gate.clone(),
    );
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("add_to_playlist", 1, ApiError::SessionExpired);
    let before_add = h.api.auth_calls("add_to_playlist");
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    assert!(gate.wait_started(WAIT));
    h.perform(UiAction::SignOut);
    assert!(wait_until(WAIT, || {
        h.controller.current_session().is_none()
            && h.controller.account() == AccountState::SignedOut
    }));
    gate.release();
    std::thread::sleep(Duration::from_millis(120));
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::SignedOut);
    assert!(matches!(h.sink.calls().last(), Some(SessionCall::Set(None))));
    assert_eq!(h.api.auth_calls("add_to_playlist"), before_add + 1);
    assert_eq!(rotate_calls(&h, "SAPISID=refreshed-a"), 0);
}

#[test]
fn sign_out_during_session_install_verification_is_discarded() {
    let h = Harness::new("signout-verify-install");
    let candidate = signed_in(&h, "SAPISID=pending", "Listener A", "UC_A");
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A", false))),
        gate.clone(),
    );
    let controller = h.controller.clone();
    let install_candidate = candidate.clone();
    let handle = std::thread::spawn(move || controller.set_session(install_candidate));
    assert!(gate.wait_started(WAIT));
    let before = h.controller.session_generation();
    h.controller.sign_out();
    assert!(wait_until(WAIT, || h.controller.session_generation() > before));
    gate.release();
    let _ = handle.join();
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::SignedOut);
    assert!(!h.sink.calls().iter().any(|call| matches!(
        call,
        SessionCall::Set(Some(cookie)) | SessionCall::Rotate(Some(cookie))
            if cookie == "SAPISID=pending"
    )));
}

#[test]
fn refresh_playlist_choices_handles_auth_failure_like_other_requests() {
    let h = Harness::new("playlist-auth-failure");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    h.host.push_refresh_none();
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    let before_library = h.api.auth_calls("library");
    h.controller.refresh_playlist_choices();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired)))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))));
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::Expired);
    assert_eq!(h.api.auth_calls("library"), before_library + 1);
    assert_eq!(h.host.refresh_calls(), 1);
}

/// Waits for a sidebar list that satisfies `wanted`.
fn sidebar_when(
    h: &Harness,
    wanted: impl Fn(&ytm_ui::LibrarySidebarVm) -> bool,
) -> ytm_ui::LibrarySidebarVm {
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::LibrarySidebar(view) if wanted(view)))
    });
    events
        .into_iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::LibrarySidebar(view) if wanted(&view) => Some(*view),
            _ => None,
        })
        .expect("sidebar list")
}

#[test]
fn the_sidebar_follows_the_library_the_player_and_the_account() {
    let mut h = Harness::new("sidebar");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    h.controller.refresh_playlist_choices();
    let first = sidebar_when(&h, |view| !view.playlists.is_empty());
    let count = first.playlists.len();

    h.perform(UiAction::CreatePlaylist(ytm_api::CreatePlaylistRequest::new("Sidebar mix")));
    let created = sidebar_when(&h, |view| view.playlists.len() == count + 1);
    let id = created
        .playlists
        .iter()
        .find(|list| list.title == "Sidebar mix")
        .expect("created list")
        .id
        .clone();
    h.perform(UiAction::DeletePlaylist { playlist_id: id });
    sidebar_when(&h, |view| view.playlists.len() == count);

    let playlist = first.playlists[0].id.clone();
    h.perform(UiAction::PlayPlaylist { playlist_id: playlist.clone() });
    assert!(wait_until(WAIT, || h.player.executed().contains(&ytm_core::Command::Play)));
    assert!(h.player.executed().iter().any(|command| matches!(
        command,
        ytm_core::Command::Navigate(target) if target.playlist_id.as_deref() == Some(&*playlist)
    )));
    h.player.set_state(ytm_core::PlayerState {
        playlist_id: Some(playlist.clone()),
        track: Some(ytm_core::Track::placeholder("v1")),
        ..ytm_core::PlayerState::default()
    });
    sidebar_when(&h, |view| view.playing_id.as_deref() == Some(&*playlist));
    h.perform(UiAction::PlayPlaylist { playlist_id: playlist });
    assert!(wait_until(WAIT, || h.player.executed().contains(&ytm_core::Command::PlayPause)));

    h.perform(UiAction::SignOut);
    sidebar_when(&h, |view| view.playlists.is_empty() && view.liked.is_none());
}

#[test]
fn host_install_verifies_cookie_only_session_before_it_is_used() {
    let mut h = Harness::new("host-install-verified");
    let candidate = signed_in(&h, "SAPISID=imported", "Listener A", "UC_A");
    assert!(h.controller.current_session().is_none());
    let generation = h.controller.set_session(candidate.clone());
    assert!(generation > 0);
    let current = h.controller.current_session().expect("installed");
    assert_eq!(current.cookie_header(), "SAPISID=imported");
    assert_eq!(current.account().and_then(|p| p.channel_id.as_deref()), Some("UC_A"));
    assert!(matches!(
        &h.controller.account(),
        AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_A")
    ));

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 1);
    assert_eq!(toasts_with(&events, "Added to playlist"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_A"), Some(&1));
}

#[test]
fn startup_import_requires_verification_and_recovers_after_network_failure() {
    let h = Harness::new("import-verified");
    let candidate = signed_in(&h, "SAPISID=startup", "Listener A", "UC_A");
    h.host.push_export_session(candidate.clone());
    assert!(h.controller.import_webview_session());
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=startup");
    assert!(matches!(h.controller.account(), AccountState::SignedIn(_)));

    let h = Harness::new("import-unverified");
    let candidate = host_session("SAPISID=startup-offline");
    h.api.set_session_verification(&candidate, Err(ApiError::Offline));
    h.host.push_export_session(candidate);
    assert!(!h.controller.import_webview_session());
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::Expired);
    assert!(!h.host.calls().iter().any(|call| matches!(call, HostCall::SignOut)));
}

#[test]
fn write_queued_before_account_switch_is_never_sent_under_the_new_account() {
    let runner = QueueRunner::new();
    let h = Harness::with_runner("write-before-switch", runner.clone());
    let a = signed_in(&h, "SAPISID=account-a", "Listener A", "UC_A");
    h.controller.set_session(a.clone());
    runner.run_all();
    let b = signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B");
    h.controller.dispatch(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    // The worker has been queued with account A's snapshot; the user switches
    // account before it starts.
    h.controller.set_session(b);
    runner.run_all();
    let writes = h.api.writes_by_account();
    assert_eq!(writes.get("UC_A"), None, "stale write must not run after the switch: {writes:?}");
    assert_eq!(writes.get("UC_B"), None, "stale write must not be sent as account B: {writes:?}");
    assert!(
        h.events_until(WAIT, |events| toasts_with(events, "your account changed") >= 1).iter().any(
            |event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains("your account changed"))
        )
    );
}

#[test]
fn write_in_flight_when_account_switches_stays_under_the_old_account() {
    let mut h = Harness::new("write-in-flight-switch");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let b = signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B");
    let controller = h.controller.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let hook_fired = Arc::clone(&fired);
    h.api.set_before_write_hook(Some(Arc::new(move || {
        if !hook_fired.swap(true, Ordering::SeqCst) {
            let controller = controller.clone();
            let b = b.clone();
            std::thread::spawn(move || {
                controller.set_session(b);
            });
            // Give the switch thread time to attempt installation while the write
            // is still inside the API call. The session gate must keep it waiting.
            std::thread::sleep(Duration::from_millis(60));
        }
    })));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    assert!(wait_until(WAIT, || {
        matches!(&h.controller.account(), AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_B"))
    }));
    h.api.set_before_write_hook(None);
    let writes = h.api.writes_by_account();
    assert_eq!(writes.get("UC_A"), Some(&1), "the click belonged to account A: {writes:?}");
    assert_eq!(writes.get("UC_B"), None, "the write must not move to account B: {writes:?}");
}

#[test]
fn stale_account_refresh_cannot_overwrite_the_new_account() {
    let mut h = Harness::new("stale-account-refresh");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let gate = Gate::new();
    h.api.set_account_gate(Some(gate.clone()));
    h.perform(UiAction::Refresh);
    assert!(gate.wait_started(WAIT), "account refresh never reached the API");
    let b = signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B");
    let controller = h.controller.clone();
    let release = gate.clone();
    let switcher = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        release.release();
        controller.set_session(b);
    });
    assert!(wait_until(WAIT, || {
        matches!(&h.controller.account(), AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_B"))
    }));
    switcher.join().unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        matches!(&h.controller.account(), AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_B")),
        "stale A account response overwrote B: {:?}",
        h.controller.account()
    );
    let events = h.controller.drain_events();
    let b_pos = events.iter().position(|event| {
        matches!(event, UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B"))
    });
    if let Some(b_pos) = b_pos {
        assert!(
            !events[b_pos + 1..].iter().any(|event| matches!(
                event,
                UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_A")
            )),
            "stale A account event arrived after B: {events:?}"
        );
    }
}

#[test]
fn account_switch_and_sign_out_clear_the_displayed_page() {
    let mut h = Harness::new("clear-displayed-page");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    });
    for event in events {
        h.vm.apply_event(event);
    }
    assert!(matches!(h.vm.content, ContentState::Library { load: LoadState::Ready(_), .. }));
    h.state.set_last_track("old_private_track", "PL_private_a");
    h.state.set_last_url("https://music.youtube.com/watch?v=old_private_track&list=PL_private_a");
    let b = signed_in(&h, "SAPISID=account-b", "Listener B", "UC_B");
    h.controller.set_session(b);
    assert!(h.state.resume_track(true).is_none(), "old account resume state survived the switch");
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(
            event,
            UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")
        ))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoading { route: Route::Library { .. } })),
        "account change did not clear the displayed page: {events:?}"
    );
    let account_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")
            )
        })
        .expect("account B event");
    for event in events.into_iter().take(account_pos + 1) {
        h.vm.apply_event(event);
    }
    assert!(
        !matches!(h.vm.content, ContentState::Library { load: LoadState::Ready(_), .. }),
        "old account page is still displayed under the new account"
    );

    h.perform(UiAction::SignOut);
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::SignedOut)))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::PageLoading { .. })));
}

#[test]
fn like_shortcut_uses_the_verified_native_api_not_the_player_webview() {
    let h = Harness::new("like-shortcut-native");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let mut track = Track::placeholder("demo_track_01");
    track.like_status = LikeStatus::Indifferent;
    h.player.set_state(PlayerState {
        track_state: VideoState::Playing,
        track: Some(track),
        ..PlayerState::default()
    });
    h.controller.execute_command(Command::ToggleLike);
    assert!(wait_until(WAIT, || h.api.auth_calls("set_like") >= 1));
    assert_eq!(h.api.writes_by_account().get("UC_A"), Some(&1));
    assert!(
        !h.player.executed().iter().any(|command| matches!(command, Command::ToggleLike)),
        "toggleLike reached the player webview: {:?}",
        h.player.executed()
    );
}

#[test]
fn verification_that_never_answers_times_out_without_blocking_refresh() {
    let mut h = Harness::new("verify-timeout");
    h.controller.set_session_verification_timeout(Duration::from_millis(80));
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let candidate = host_session("SAPISID=stuck-refresh");
    let gate = Gate::new(); // never released
    h.api.set_session_verification_gated(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A", false))),
        gate.clone(),
    );
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let started = std::time::Instant::now();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired)))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout took too long: {:?}",
        started.elapsed()
    );
    assert_eq!(h.host.refresh_calls(), 1);
    assert!(h.controller.current_session().is_none());

    // The gate did not stay wedged: a fresh sign-in/import can verify again.
    let sign_in_gate = Gate::new();
    let fresh = host_session("SAPISID=fresh-after-timeout");
    h.api.set_session_verification_gated(
        &fresh,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A", false))),
        sign_in_gate.clone(),
    );
    sign_in_gate.release();
    let controller = h.controller.clone();
    let fresh_for_thread = fresh.clone();
    let handle = std::thread::spawn(move || controller.set_session(fresh_for_thread));
    handle.join().unwrap();
    assert_eq!(
        h.controller.current_session().unwrap().cookie_header(),
        "SAPISID=fresh-after-timeout"
    );
}

#[test]
fn sign_out_unblocks_waiters_behind_a_stuck_verification() {
    let mut h = Harness::new("verify-stuck-signout");
    h.controller.set_session_verification_timeout(Duration::from_secs(30));
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let candidate = host_session("SAPISID=stuck-signout");
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &candidate,
        Ok(AccountState::SignedIn(profile("Listener A", "UC_A", false))),
        gate.clone(),
    );
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("add_to_playlist", 2, ApiError::SessionExpired);
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    assert!(gate.wait_started(WAIT));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        video_id: "demo_track_02".into(),
    });
    assert!(wait_until(WAIT, || h.api.auth_calls("add_to_playlist") >= 2));
    h.perform(UiAction::SignOut);
    let started = std::time::Instant::now();
    assert!(wait_until(WAIT, || h.controller.current_session().is_none()));
    let events = h.events_until(WAIT, |events| toasts_with(events, "your account changed") >= 2);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(toasts_with(&events, "your account changed"), 2);
    assert_eq!(h.api.writes_by_account().get("UC_B"), None);
    gate.release();
}

#[test]
fn handle_only_account_stays_signed_in_across_refresh() {
    let mut h = Harness::new("handle-only-refresh");
    let handle_only = AccountProfile {
        name: "Handle Listener".into(),
        handle: Some("@handlelistener".into()),
        channel_id: None,
        datasync_id: None,
        avatar: None,
        is_premium: true,
        membership_unknown: false,
    };
    let initial = host_session("SAPISID=handle-initial");
    h.api.set_session_verification(&initial, Ok(AccountState::SignedIn(handle_only.clone())));
    h.controller.set_session(initial);
    assert!(wait_until(WAIT, || h.api.auth_calls("library") >= 1));
    let candidate = host_session("SAPISID=handle-refreshed");
    h.api.set_session_verification(&candidate, Ok(AccountState::SignedIn(handle_only)));
    h.host.push_refresh_session(candidate);
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    let before = h.api.auth_calls("library");
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    );
    assert!(!events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))));
    assert_eq!(h.api.auth_calls("library"), before + 2);
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=handle-refreshed");
}

#[test]
fn hundred_parallel_auth_failures_share_one_refresh_and_one_verification() {
    let h = Harness::new("parallel-hundred");
    h.controller.set_session_refresh_min_interval(Duration::from_secs(60));
    establish(&h, "SAPISID=initial", "Listener A", "UC_A");
    let gate = Gate::new();
    h.host.set_refresh_gate(Some(gate.clone()));
    let candidate = signed_in(&h, "SAPISID=parallel-hundred", "Listener A", "UC_A");
    h.host.push_refresh_session(candidate);
    let verifications_before = h.api.verification_calls().len();
    h.api.fail_next_auth("add_to_playlist", 100, ApiError::SessionExpired);
    for index in 0..100 {
        h.controller.dispatch(UiAction::AddToPlaylist {
            playlist_id: "PLdemo_evening".into(),
            video_id: format!("demo_track_{:02}", (index % 8) + 1),
        });
    }
    assert!(wait_until(WAIT, || h.api.auth_calls("add_to_playlist") >= 100));
    assert!(gate.wait_started(WAIT), "first refresh never reached the fake host");
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.host.refresh_calls(), 1, "only one host export may run for 100 failures");
    gate.release();
    let events = h.events_until(Duration::from_secs(10), |events| {
        toasts_with(events, "Added to playlist") >= 100
    });
    assert_eq!(toasts_with(&events, "Added to playlist"), 100);
    assert_eq!(h.host.refresh_calls(), 1);
    assert_eq!(
        h.api.verification_calls().len() - verifications_before,
        1,
        "only one account verification may run for 100 failures"
    );
    assert_eq!(h.api.auth_calls("add_to_playlist"), 200);
    let writes = h.api.writes_by_account();
    assert_eq!(writes.get("UC_A"), Some(&200));
    assert_eq!(writes.get("UC_B"), None);
}

#[test]
fn rotation_without_account_metadata_cannot_replace_a_verified_session() {
    let h = Harness::new("rotation-missing-profile");
    establish(&h, "SAPISID=verified-a", "Listener A", "UC_A");
    h.controller.apply_client_rotation(Session::from_cookie_header("SAPISID=unverified-other"));
    assert_eq!(
        h.controller.current_session().unwrap().cookie_header(),
        "SAPISID=verified-a",
        "a rotation that cannot name the account must not replace the verified session"
    );
    assert_eq!(
        h.controller.current_session().unwrap().account().and_then(|p| p.channel_id.as_deref()),
        Some("UC_A")
    );
}

#[test]
fn concurrent_context_check_does_not_invalidate_session_installed_by_import() {
    use ytm_app::account_context::PageAccountContext;

    let h = Harness::new("import-context-race");
    let session = host_session("SAPISID=account-a");
    let account = profile("Listener A", "UC_A", false);
    let ctx_gate = Gate::new();
    let import_gate = Gate::new();
    h.api.push_session_verification_gated(
        &session,
        Ok(AccountState::SignedIn(account.clone())),
        ctx_gate.clone(),
    );
    h.api.push_session_verification_gated(
        &session,
        Ok(AccountState::SignedIn(account.clone())),
        import_gate.clone(),
    );
    h.api.push_session_verification(&session, Ok(AccountState::SignedIn(account)));
    // First export belongs to the page-context check; the retry after the
    // import finishes gets the second one. The explicit import uses export_session.
    h.host.push_refresh_session(session.clone());
    h.host.push_refresh_session(session.clone());
    h.host.push_export_session(session.clone());
    let _ = h.controller.drain_events();

    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(0),
        delegated_session_id: None,
        valid: true,
    });
    assert!(ctx_gate.wait_started(WAIT), "context verification did not start");
    let controller = h.controller.clone();
    let import = std::thread::spawn(move || controller.import_webview_session());
    assert!(import_gate.wait_started(WAIT), "import verification did not start");
    import_gate.release();
    assert!(import.join().unwrap());
    assert!(wait_until(WAIT, || h.controller.current_session().is_some()));
    assert!(
        wait_until(WAIT, || {
            h.controller.account_context_invalid()
                || (h.api.verification_calls().len() >= 3 && !h.controller.account_checking())
        }),
        "context check did not settle"
    );
    let current = h.controller.current_session().expect("imported session");
    assert!(
        current.account_context_valid(),
        "context check invalidated the session installed by import"
    );
    assert!(!h.controller.account_context_invalid());
    assert!(!h.controller.account_unconfirmed());
    let events = h.controller.drain_events();
    assert!(!events.iter().any(|event| matches!(
        event,
        UiEvent::Notice(toast) if toast.text(1).contains("Could not confirm")
    )));
}

#[test]
fn context_event_switches_account_blocks_writes_while_checking_and_uses_new_headers() {
    use ytm_app::account_context::PageAccountContext;

    let mut h = Harness::new("context-event-switch");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let _ = h.controller.drain_events();

    let b = Session::from_cookie_header("SAPISID=account-b").with_auth_user(1);
    let b = signed_in_with(&h, b, profile("Listener B", "UC_B", false));
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &b,
        Ok(AccountState::SignedIn(profile("Listener B", "UC_B", false))),
        gate.clone(),
    );
    h.host.push_refresh_session(b.clone());
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(1),
        delegated_session_id: None,
        valid: true,
    });
    assert!(gate.wait_started(WAIT), "context change did not verify at once");
    assert!(wait_until(WAIT, || h.controller.account_checking()));
    let before_add = h.api.auth_calls("add_to_playlist");
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "being checked") >= 1);
    assert!(toasts_with(&events, "being checked") >= 1);
    assert_eq!(h.api.auth_calls("add_to_playlist"), before_add);
    assert!(h.api.writes_by_account().is_empty());

    gate.release();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(
            event,
            UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")
        ))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_B")
    )));
    assert!(wait_until(WAIT, || !h.controller.account_checking()));
    let current = h.controller.current_session().unwrap();
    assert_eq!(current.cookie_header(), "SAPISID=account-b");
    assert_eq!(current.auth_user(), 1);
    assert!(!h.controller.account_unconfirmed());
    assert!(!h.controller.account_context_invalid());

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 1);
    assert_eq!(toasts_with(&events, "Added to playlist"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_B"), Some(&1));
    assert_eq!(h.api.writes_by_account().get("UC_A"), None);
}

#[test]
fn signing_out_of_one_of_two_accounts_switches_to_the_remaining_account_then_signs_out_last() {
    use ytm_app::account_context::PageAccountContext;

    let h = Harness::new("context-signout-one-of-two");
    establish(&h, "SAPISID=slot0", "Listener Zero", "UC_ZERO");
    let _ = h.controller.drain_events();
    let slot1 = Session::from_cookie_header("SAPISID=slot1").with_auth_user(1);
    let slot1 = signed_in_with(&h, slot1, profile("Listener One", "UC_ONE", false));
    h.host.push_refresh_session(slot1);

    // Page signed out slot 0; slot 1 is now active (SESSION_INDEX changed, still logged in).
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(1),
        delegated_session_id: None,
        valid: true,
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(
            event,
            UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_ONE")
        ))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Account(AccountState::SignedIn(p)) if p.channel_id.as_deref() == Some("UC_ONE")
    )));
    assert_eq!(h.controller.current_session().unwrap().auth_user(), 1);
    assert!(!h.controller.account_checking());

    // Last account signed out: the page reports logged out.
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(false),
        session_index: None,
        delegated_session_id: None,
        valid: false,
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::SignedOut)))
    });
    assert!(events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::SignedOut))));
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::SignedOut);
    assert!(!h.controller.account_checking());
    assert!(!h.controller.account_unconfirmed());
    assert!(!h.controller.account_context_invalid());
}

#[test]
fn missing_context_blocks_writes_but_allows_reads_until_context_is_confirmed() {
    use ytm_app::account_context::PageAccountContext;

    let mut h = Harness::new("missing-context");
    let invalid = Session::from_cookie_header("SAPISID=slot1")
        .with_auth_user(1)
        .with_account_context_valid(false);
    let invalid = signed_in_with(&h, invalid, profile("Listener A", "UC_A", false));
    h.controller.set_session(invalid.clone());
    assert!(wait_until(WAIT, || h.controller.account_context_invalid()));
    assert!(h.controller.current_session().is_some());
    assert!(!h.controller.account_unconfirmed());

    // Reads may work.
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    );

    // Writes are refused with the context message.
    let before_add = h.api.auth_calls("add_to_playlist");
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "We couldn't confirm your account details") >= 1
    });
    assert!(toasts_with(&events, "We couldn't confirm your account details") >= 1);
    assert_eq!(h.api.auth_calls("add_to_playlist"), before_add);
    assert!(h.api.writes_by_account().is_empty());

    // A valid context refresh uses the real auth_user/page_id and unblocks writes.
    let valid = Session::from_cookie_header("SAPISID=slot1")
        .with_auth_user(1)
        .with_account_context_valid(true);
    h.host.push_refresh_session(valid);
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(1),
        delegated_session_id: None,
        valid: true,
    });
    assert!(wait_until(WAIT, || {
        !h.controller.account_context_invalid() && !h.controller.account_checking()
    }));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 1);
    assert_eq!(toasts_with(&events, "Added to playlist"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_A"), Some(&1));
}

#[test]
fn rapid_context_changes_are_coalesced_and_only_latest_is_verified() {
    use ytm_app::account_context::PageAccountContext;

    let h = Harness::new("context-burst");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let _ = h.controller.drain_events();

    let stale = signed_in_with(
        &h,
        Session::from_cookie_header("SAPISID=account-b-stale").with_auth_user(1),
        profile("Listener B", "UC_B", false),
    );
    let latest = signed_in_with(
        &h,
        Session::from_cookie_header("SAPISID=account-b-final").with_auth_user(1),
        profile("Listener B", "UC_B", false),
    );
    h.host.push_refresh_session(stale);
    h.host.push_refresh_session(latest.clone());
    let gate = Gate::new();
    h.host.set_refresh_gate(Some(gate.clone()));
    let before = h.host.refresh_calls();

    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(1),
        delegated_session_id: None,
        valid: true,
    });
    assert!(wait_until(WAIT, || h.host.refresh_calls() > before));
    // While the first export is in flight, a burst of newer contexts must queue
    // behind it instead of spawning a worker per event.
    for _ in 0..7 {
        h.controller.report_page_account_context(PageAccountContext {
            logged_in: Some(true),
            session_index: Some(1),
            delegated_session_id: None,
            valid: true,
        });
    }
    assert!(wait_until(WAIT, || h.controller.account_checking()));
    // Let any extra worker threads reach the host before asserting coalescing.
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        h.host.refresh_calls() - before,
        1,
        "a burst of context events must share one verification worker"
    );
    gate.release();
    assert!(wait_until(WAIT, || {
        h.controller.current_session().map(|session| session.cookie_header().to_owned())
            == Some("SAPISID=account-b-final".to_owned())
            && !h.controller.account_checking()
    }));
    assert_eq!(
        h.host.refresh_calls() - before,
        2,
        "only one follow-up export is allowed for the latest context"
    );
    assert_eq!(h.controller.current_session().unwrap().auth_user(), 1);
    assert!(!h.controller.account_context_invalid());
    assert!(!h.controller.account_unconfirmed());
}

#[test]
fn auth_failed_read_with_invalid_context_keeps_session_for_later_reads() {
    use ytm_app::account_context::PageAccountContext;

    let mut h = Harness::new("context-invalid-read");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let _ = h.controller.drain_events();
    let invalid =
        Session::from_cookie_header("SAPISID=account-a").with_account_context_valid(false);
    h.host.push_refresh_session(invalid);
    // A read gets a transient auth failure while the fresh context is invalid.
    h.api.fail_next_auth("library", 1, ApiError::SessionExpired);
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    assert!(wait_until(WAIT, || {
        h.controller.account_context_invalid() && !h.controller.account_checking()
    }));
    assert!(
        h.controller.current_session().is_some(),
        "invalid context must keep the session for reads instead of expiring it"
    );
    assert!(matches!(h.controller.account(), AccountState::SignedIn(_)));

    // Subsequent reads still work.
    h.perform(UiAction::Navigate(Route::Library { section: LibrarySection::Songs }));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Library { .. }, .. }))
    );

    // Writes stay refused until the context is confirmed.
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "We couldn't confirm your account details") >= 1
    });
    assert!(toasts_with(&events, "We couldn't confirm your account details") >= 1);
    assert!(h.api.writes_by_account().is_empty());

    let valid = Session::from_cookie_header("SAPISID=account-a");
    h.host.push_refresh_session(valid);
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(0),
        delegated_session_id: None,
        valid: true,
    });
    assert!(wait_until(WAIT, || {
        !h.controller.account_context_invalid() && !h.controller.account_checking()
    }));
}

#[test]
fn explore_reloads_for_switched_account_after_checking_and_drops_old_page() {
    use ytm_app::account_context::PageAccountContext;

    let mut h = Harness::new("explore-account-switch");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let _ = h.controller.drain_events();
    h.perform(UiAction::Navigate(Route::Explore));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(
            event,
            UiEvent::PageLoaded { route: Route::Explore, page: ytm_ui::LoadedPage::Explore(page) }
                if page.title == "Explore A"
        ))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PageLoaded { route: Route::Explore, page: ytm_ui::LoadedPage::Explore(page) }
            if page.title == "Explore A"
    )));
    let explore_calls = h.api.auth_calls("explore");

    let b = signed_in_with(
        &h,
        Session::from_cookie_header("SAPISID=account-b").with_auth_user(1),
        profile("Listener B", "UC_B", false),
    );
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &b,
        Ok(AccountState::SignedIn(profile("Listener B", "UC_B", false))),
        gate.clone(),
    );
    h.host.push_refresh_session(b.clone());
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(1),
        delegated_session_id: None,
        valid: true,
    });
    assert!(gate.wait_started(WAIT));
    assert!(wait_until(WAIT, || h.controller.account_checking()));

    // A read refresh while checking still uses the current account and does not
    // accept the old Explore page as belonging to the incoming account.
    h.perform(UiAction::Refresh);
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(
            event,
            UiEvent::PageLoaded { route: Route::Explore, page: ytm_ui::LoadedPage::Explore(page) }
                if page.title == "Explore A"
        ))
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PageLoaded { route: Route::Explore, page: ytm_ui::LoadedPage::Explore(page) }
            if page.title == "Explore A"
    )));
    assert!(h.api.auth_calls("explore") > explore_calls);

    // While checking, a write is refused before reaching the API.
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "being checked") >= 1);
    assert!(toasts_with(&events, "being checked") >= 1);
    assert!(h.api.writes_by_account().is_empty());

    gate.release();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(
            event,
            UiEvent::PageLoaded { route: Route::Explore, page: ytm_ui::LoadedPage::Explore(page) }
                if page.title == "Explore B"
        ))
    });
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::PageLoaded { route: Route::Explore, page: ytm_ui::LoadedPage::Explore(page) }
                if page.title == "Explore B"
        )),
        "Explore was not reloaded for account B: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(event, UiEvent::PageLoading { route: Route::Explore }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Account(AccountState::SignedIn(profile)) if profile.channel_id.as_deref() == Some("UC_B")
    )));
    assert_eq!(h.controller.current_session().unwrap().cookie_header(), "SAPISID=account-b");
    assert!(!h.controller.account_checking());
    assert!(!h.controller.account_context_invalid());
}

#[test]
fn player_failure_during_context_check_keeps_memory_session_reads_and_try_again() {
    use ytm_app::account_context::PageAccountContext;

    let mut h = Harness::new("player-fail-context");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let _ = h.controller.drain_events();
    h.host.set_host_failed(true);
    h.controller.report_host_failure("WebView2 Runtime is not installed".into());
    assert!(matches!(
        h.controller.player_availability(),
        ytm_ui::PlayerAvailability::Unavailable { .. }
    ));

    // A context check cannot reach the failed player host: the account is marked
    // not verifiable, but the in-memory session remains usable for reads.
    h.host.push_refresh_error("player host is not available");
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(0),
        delegated_session_id: None,
        valid: true,
    });
    assert!(wait_until(WAIT, || {
        h.controller.account_context_invalid() && !h.controller.account_checking()
    }));
    assert!(h.controller.current_session().is_some());
    assert!(matches!(h.controller.account(), AccountState::SignedIn(_)));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::AccountStatus { checking: false, context_invalid: true, .. })
        })
    });
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::AccountStatus { checking: false, context_invalid: true, .. }
    )));

    h.perform(UiAction::Navigate(Route::Explore));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(
            event,
            UiEvent::PageLoaded { route: Route::Explore, page: ytm_ui::LoadedPage::Explore(page) }
                if page.title == "Explore A"
        ))
    });
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::PageLoaded { route: Route::Explore, page: ytm_ui::LoadedPage::Explore(page) }
                if page.title == "Explore A"
        )),
        "reads did not use the in-memory session: {events:?}"
    );

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "We couldn't confirm your account details") >= 1
    });
    assert!(toasts_with(&events, "We couldn't confirm your account details") >= 1);
    assert!(h.api.writes_by_account().is_empty());

    // Try again while the host is still unavailable keeps the account
    // unverifiable; once the host can verify, Try again unlocks writes.
    h.host.push_refresh_error("player host is not available");
    h.controller.dispatch(UiAction::RetryAccountVerification);
    assert!(wait_until(WAIT, || {
        !h.controller.account_checking() && h.controller.account_context_invalid()
    }));
    h.host.set_host_failed(false);
    let valid = Session::from_cookie_header("SAPISID=account-a");
    h.host.push_refresh_session(valid);
    h.controller.dispatch(UiAction::RetryAccountVerification);
    assert!(wait_until(WAIT, || {
        !h.controller.account_checking() && !h.controller.account_context_invalid()
    }));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 1);
    assert_eq!(toasts_with(&events, "Added to playlist"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_A"), Some(&1));
}

#[test]
fn contradictory_context_keeps_existing_session_for_reads_and_blocks_writes() {
    use ytm_app::account_context::PageAccountContext;

    let mut h = Harness::new("contradictory-context");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let invalid =
        Session::from_cookie_header("SAPISID=account-a").with_account_context_valid(false);
    h.host.push_refresh_session(invalid);
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(false),
        session_index: Some(0),
        delegated_session_id: None,
        valid: false,
    });
    assert!(wait_until(WAIT, || {
        h.controller.account_context_invalid() && !h.controller.account_checking()
    }));
    let current = h.controller.current_session().expect("existing session kept");
    assert_eq!(current.cookie_header(), "SAPISID=account-a");
    assert!(matches!(
        &h.controller.account(),
        AccountState::SignedIn(p) if p.channel_id.as_deref() == Some("UC_A")
    ));

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "We couldn't confirm your account details") >= 1
    });
    assert!(toasts_with(&events, "We couldn't confirm your account details") >= 1);
    assert!(h.api.writes_by_account().is_empty());

    let valid = Session::from_cookie_header("SAPISID=account-a");
    h.host.push_refresh_session(valid);
    h.controller.report_page_account_context(PageAccountContext {
        logged_in: Some(true),
        session_index: Some(0),
        delegated_session_id: None,
        valid: true,
    });
    assert!(wait_until(WAIT, || {
        !h.controller.account_context_invalid() && !h.controller.account_checking()
    }));
    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_evening".into(),
        video_id: "demo_track_01".into(),
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Added to playlist") >= 1);
    assert_eq!(toasts_with(&events, "Added to playlist"), 1);
    assert_eq!(h.api.writes_by_account().get("UC_A"), Some(&1));
}
