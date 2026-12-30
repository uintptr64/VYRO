mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use common::Harness;
use ytm_api::ApiError;
use ytm_app::discover::Options;
use ytm_app::discover::fetch::ApiCandidates;
use ytm_app::focus::{CACHE_TTL_SECS, FILE, MAX_SEARCHES, State, now_unix};
use ytm_core::{PlayerState, Queue, QueueItem, RepeatMode, Track, VideoState};
use ytm_ui::theme::ThemeTokens;
use ytm_ui::view_model::{FocusGroupVm, LibrarySidebarVm, Mood, SidebarPlaylist, SidebarState};
use ytm_ui::{UiAction, UiEvent};

const WAIT: Duration = Duration::from_secs(5);

fn apply_events(h: &mut Harness, events: Vec<UiEvent>) {
    for event in events {
        h.vm.apply_event(event);
    }
}

fn drain_into(h: &mut Harness) {
    let events = h.channel.drain();
    apply_events(h, events);
}

fn wait_ready(h: &Harness) -> Vec<UiEvent> {
    h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::Focus(focus) if focus.status == SidebarState::Ready && !focus.groups.is_empty()
            )
        })
    })
}

fn started_focus(name: &str) -> Harness {
    let mut h = Harness::new(name);
    h.controller.set_focus_search_gap(Duration::ZERO);
    h.perform(UiAction::SetMood(Mood::Focus));
    let events = wait_ready(&h);
    apply_events(&mut h, events);
    h
}

fn seeded_focus(name: &str, mutate: impl FnOnce(&mut State)) -> Harness {
    Harness::with_seeded_user_data(name, move |dir| {
        let path = dir.join(FILE);
        let now = now_unix();
        let mut state = State::load(path, now);
        state.mode = Mood::Focus;
        state.finish_success(
            vec![FocusGroupVm {
                title: "Deep focus".to_owned(),
                playlists: vec![SidebarPlaylist {
                    id: "PLsaved".to_owned(),
                    title: "Saved focus".to_owned(),
                    count: Some(42),
                    artwork: None,
                }]
                .into(),
            }],
            now,
        );
        mutate(&mut state);
        state.save();
    })
}

#[test]
fn switch_to_focus_searches_the_six_themes_and_keeps_the_library_untouched() {
    let mut h = Harness::new("focus-switch");
    h.controller.set_focus_search_gap(Duration::ZERO);
    let library = LibrarySidebarVm {
        liked: Some(SidebarPlaylist {
            id: "LM".to_owned(),
            title: "Liked music".to_owned(),
            count: Some(12),
            artwork: None,
        }),
        playlists: vec![SidebarPlaylist {
            id: "PLmine".to_owned(),
            title: "My chill list".to_owned(),
            count: Some(9),
            artwork: None,
        }]
        .into(),
        state: SidebarState::Ready,
        has_more: false,
        playing_id: None,
    };
    h.vm.apply_event(UiEvent::LibrarySidebar(Box::new(library.clone())));
    let chill_theme = h.vm.theme.clone();

    h.perform(UiAction::SetMood(Mood::Focus));
    let events = wait_ready(&h);
    apply_events(&mut h, events);

    assert_eq!(h.vm.mood, Mood::Focus);
    assert_eq!(h.vm.library, library, "switching to Focus changed the library");
    assert!(!h.vm.focus.groups.is_empty());
    assert_eq!(h.api.auth_calls("search"), MAX_SEARCHES);
    assert!(
        h.vm.focus
            .groups
            .iter()
            .flat_map(|g| g.playlists.iter())
            .all(|p| p.id.contains("community")),
        "Focus must use the community playlists filter"
    );
    assert_eq!(h.vm.theme.background, ytm_ui::theme::Color::from_hex(0x00_00_00));
    assert_eq!(h.vm.theme.fill_start, ytm_ui::theme::Color::from_hex(0xFF_FF_FF));
    assert_eq!(h.vm.theme, chill_theme, "one palette for both moods");

    h.perform(UiAction::SetMood(Mood::Chill));
    drain_into(&mut h);
    assert_eq!(h.vm.mood, Mood::Chill);
    assert_eq!(h.vm.library, library, "library changed after returning to Chill");
    assert_eq!(h.vm.theme, chill_theme);

    // Opening Focus again inside the 24 h window uses the cache: no more searches.
    h.perform(UiAction::SetMood(Mood::Focus));
    drain_into(&mut h);
    assert_eq!(h.api.auth_calls("search"), MAX_SEARCHES);
    assert!(!h.vm.focus.groups.is_empty());
}

#[test]
fn focus_mode_and_list_are_restored_at_start() {
    let seed = seeded_focus("focus-seed", |_| {});
    let path = seed.dir.path().join(FILE);
    let bytes = std::fs::read(&path).expect("focus cache");
    drop(seed);

    let mut h = Harness::with_seeded_user_data("focus-restore", |dir| {
        std::fs::write(dir.join(FILE), &bytes).expect("seed focus cache");
    });
    let initial = h.channel.drain();
    apply_events(&mut h, initial);
    assert_eq!(h.vm.mood, Mood::Focus);
    assert_eq!(h.vm.focus.groups.len(), 1);
    assert_eq!(h.vm.focus.groups[0].playlists[0].title, "Saved focus");
    assert_eq!(h.vm.theme.background, ytm_ui::theme::Color::from_hex(0x00_00_00));

    h.controller.start_focus_if_needed();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.api.auth_calls("search"), 0, "fresh saved list searched again");

    h.perform(UiAction::SetMood(Mood::Chill));
    drain_into(&mut h);
    assert_eq!(h.vm.theme, ThemeTokens::dark());
}

#[test]
fn saved_list_is_reused_for_a_day_then_refreshed_once() {
    let fresh = seeded_focus("focus-fresh", |_| {});
    let fresh_path = fresh.dir.path().join(FILE);
    let fresh_bytes = std::fs::read(&fresh_path).expect("fresh cache");
    drop(fresh);

    let mut h = Harness::with_seeded_user_data("focus-fresh-restore", |dir| {
        std::fs::write(dir.join(FILE), &fresh_bytes).expect("seed fresh cache");
    });
    h.controller.set_focus_search_gap(Duration::ZERO);
    drain_into(&mut h);
    h.controller.start_focus_if_needed();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(h.api.auth_calls("search"), 0, "fresh cache was refreshed");

    let stale = seeded_focus("focus-stale", |state| {
        state.fetched_at = Some(now_unix() - CACHE_TTL_SECS - 5);
        state.attempted_at = None;
    });
    let stale_path = stale.dir.path().join(FILE);
    let stale_bytes = std::fs::read(&stale_path).expect("stale cache");
    drop(stale);

    let mut h = Harness::with_seeded_user_data("focus-stale-restore", |dir| {
        std::fs::write(dir.join(FILE), &stale_bytes).expect("seed stale cache");
    });
    h.controller.set_focus_search_gap(Duration::ZERO);
    drain_into(&mut h);
    h.controller.start_focus_if_needed();
    assert!(common::wait_until(WAIT, || h.api.auth_calls("search") == MAX_SEARCHES));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::Focus(focus)
                if focus.status == SidebarState::Ready
                    && focus.groups.iter().flat_map(|g| g.playlists.iter()).all(|p| p.id != "PLsaved"))
        })
    });
    apply_events(&mut h, events);
    assert_eq!(h.api.auth_calls("search"), MAX_SEARCHES);
    assert!(h.vm.focus.groups.iter().flat_map(|g| g.playlists.iter()).all(|p| p.id != "PLsaved"));
}

#[test]
fn offline_failure_stops_shows_a_friendly_state_and_retry_recovers() {
    let mut h = Harness::new("focus-offline");
    h.controller.set_focus_search_gap(Duration::ZERO);
    h.api.fail_next_auth("search", 1, ApiError::Offline);

    h.perform(UiAction::SetMood(Mood::Focus));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(
            |event| matches!(event, UiEvent::Focus(focus) if focus.status == SidebarState::Offline),
        )
    });
    apply_events(&mut h, events);
    assert_eq!(h.vm.focus.status, SidebarState::Offline);
    assert!(h.vm.focus.groups.is_empty());
    assert_eq!(h.api.auth_calls("search"), 1, "a failed search must stop the batch");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("search"), 1, "failure looped");

    h.perform(UiAction::RefreshFocus);
    let events = wait_ready(&h);
    apply_events(&mut h, events);
    assert_eq!(h.vm.focus.status, SidebarState::Ready);
    assert!(!h.vm.focus.groups.is_empty());
    assert_eq!(h.api.auth_calls("search"), 1 + MAX_SEARCHES);
}

#[test]
fn blocked_search_stops_and_a_saved_list_stays_visible() {
    let mut h = seeded_focus("focus-blocked", |state| {
        state.fetched_at = Some(now_unix() - CACHE_TTL_SECS - 5);
        state.attempted_at = None;
    });
    h.controller.set_focus_search_gap(Duration::ZERO);
    drain_into(&mut h);
    h.api.fail_next_auth(
        "search",
        1,
        ApiError::Server { status: 403, message: "bot check".to_owned() },
    );
    h.controller.start_focus_if_needed();
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::Focus(focus) if matches!(focus.status, SidebarState::Failed(_)))
        })
    });
    apply_events(&mut h, events);
    assert!(matches!(h.vm.focus.status, SidebarState::Failed(_)));
    assert_eq!(h.vm.focus.groups.len(), 1, "saved list disappeared");
    assert_eq!(h.vm.focus.groups[0].playlists[0].id, "PLsaved");
    assert_eq!(h.api.auth_calls("search"), 1, "blocked search kept going");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("search"), 1, "blocked search looped");
}

#[test]
fn switching_mood_never_touches_playback() {
    let mut h = Harness::new("focus-playback");
    h.controller.set_focus_search_gap(Duration::ZERO);
    h.player.apply_queue_edits(true);
    let state = PlayerState {
        track_state: VideoState::Playing,
        video_progress: 42.5,
        volume: 61,
        track: Some(Track::placeholder("demo_track_03")),
        queue: Some(Queue {
            items: ["demo_track_03", "demo_track_04", "demo_track_05"]
                .iter()
                .map(|id| QueueItem::new(*id, format!("Title {id}")))
                .collect(),
            selected_item_index: 0,
            shuffle_enabled: false,
            repeat_mode: RepeatMode::All,
            autoplay: true,
            is_infinite: false,
            is_generating: false,
            ..Queue::default()
        }),
        ..PlayerState::default()
    };
    h.player.set_state(state.clone());
    let commands_before = h.player.executed();
    let api_before = (h.api.auth_calls("queue"), h.api.auth_calls("playlist"));
    let dir = h.dir.path().join("recommendations");
    let api = Arc::new(ApiCandidates(Arc::new(ytm_api::DemoApi::new())));
    h.controller.attach_discovery(Options::new(dir, api), Arc::default());
    h.controller.start_discovery();

    h.perform(UiAction::SetMood(Mood::Focus));
    let events = wait_ready(&h);
    apply_events(&mut h, events);
    assert_eq!(h.controller.player_state(), state);
    assert_eq!(h.player.executed(), commands_before, "Focus sent a player command");

    h.perform(UiAction::SetMood(Mood::Chill));
    drain_into(&mut h);
    assert_eq!(h.controller.player_state(), state);
    assert_eq!(h.player.executed(), commands_before, "Chill sent a player command");
    assert_eq!((h.api.auth_calls("queue"), h.api.auth_calls("playlist")), api_before);
}

#[test]
fn fetched_groups_are_deduped_and_bounded() {
    // The merge rules themselves live in the unit tests; this checks the
    // controller's fetched demo groups stay deduped and within bounds.
    let h = started_focus("focus-dedupe");
    let mut ids = HashSet::new();
    let mut total = 0;
    for group in h.vm.focus.groups.iter() {
        assert!(!group.title.is_empty());
        assert!(!group.playlists.is_empty());
        for playlist in group.playlists.iter() {
            assert!(ids.insert(playlist.id.clone()), "duplicate playlist across groups");
            assert!(playlist.count.is_some_and(|count| count >= 10));
            total += 1;
        }
    }
    assert!(total <= 30);
    assert!(total >= 6);
}
