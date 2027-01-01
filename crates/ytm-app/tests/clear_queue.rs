mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Gate, Harness, block_on_api, wait_until};
use ytm_app::discover::Options;
use ytm_app::discover::fetch::ApiCandidates;
use ytm_core::{
    Command, PlayerBackend, PlayerState, Queue, QueueItem, RepeatMode, Track, VideoState,
};
use ytm_ui::route::{ContentState, LoadState};
use ytm_ui::{Route, ToastAction, UiAction, UiEvent};

const WAIT: Duration = Duration::from_secs(4);

fn started(name: &str) -> Harness {
    let h = Harness::new(name);
    block_on_api(PlayerBackend::start(&*h.player)).expect("start player");
    h.player.apply_queue_edits(true);
    h
}

fn state_with_queue(ids: &[&str], selected: usize, playing: bool) -> PlayerState {
    let track = Track::placeholder(ids[selected]);
    let items = ids
        .iter()
        .map(|id| {
            let mut item = QueueItem::new(*id, format!("Title {id}"));
            item.author = "Artist".into();
            item.duration = 123;
            item
        })
        .collect();
    PlayerState {
        track_state: if playing { VideoState::Playing } else { VideoState::Paused },
        video_progress: 12.5,
        volume: 55,
        track: Some(track),
        queue: Some(Queue {
            items,
            selected_item_index: selected,
            shuffle_enabled: true,
            repeat_mode: RepeatMode::All,
            autoplay: true,
            is_infinite: true,
            is_generating: true,
            ..Queue::default()
        }),
        playlist_id: Some("PLdemo_roadtrip".into()),
        ..PlayerState::default()
    }
}

fn apply_events(h: &mut Harness, events: Vec<UiEvent>) {
    for event in events {
        h.vm.apply_event(event);
    }
}

fn queue_ids(state: &PlayerState) -> Vec<String> {
    state
        .queue
        .as_ref()
        .map(|queue| queue.items.iter().map(|item| item.video_id.clone()).collect())
        .unwrap_or_default()
}

fn queue_titles(state: &PlayerState) -> Vec<String> {
    state
        .queue
        .as_ref()
        .map(|queue| queue.items.iter().map(|item| item.title.clone()).collect())
        .unwrap_or_default()
}

fn load_queue_page(h: &mut Harness) {
    h.perform(UiAction::Navigate(Route::Queue));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Queue, .. }))
    });
    apply_events(h, events);
    assert!(matches!(h.vm.content, ContentState::Queue(LoadState::Ready(_))));
}

#[test]
fn clear_queue_keeps_current_updates_disk_and_undo_restores_order() {
    let mut h = started("clear-queue");
    h.player.set_state(state_with_queue(
        &["demo_track_03", "demo_track_04", "demo_track_05", "demo_track_06"],
        0,
        true,
    ));
    load_queue_page(&mut h);
    let queue_calls = h.api.auth_calls("queue");

    h.perform(UiAction::ClearQueue);
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::ClearQueue)));
    let events = h.events_until(WAIT, |events| {
        events
            .iter()
            .any(|event| matches!(event, UiEvent::Toast(toast) if toast.message == "Queue cleared"))
    });
    let toast = events
        .iter()
        .find_map(|event| match event {
            UiEvent::Toast(toast) if toast.message == "Queue cleared" => Some(toast),
            _ => None,
        })
        .expect("queue cleared toast");
    assert_eq!(toast.action, Some(ToastAction::UndoClearQueue));
    assert!(toast.expires_at.is_some());
    apply_events(&mut h, events);

    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state()).len() == 1));
    let state = h.controller.player_state();
    assert_eq!(state.track.as_ref().map(|track| track.id.as_str()), Some("demo_track_03"));
    assert_eq!(state.track_state, VideoState::Playing);
    assert_eq!(state.video_progress, 12.5);
    let queue = state.queue.as_ref().expect("queue");
    assert_eq!(queue_ids(&state), ["demo_track_03"]);
    assert!(queue.shuffle_enabled, "shuffle changed");
    assert_eq!(queue.repeat_mode, RepeatMode::All, "repeat changed");
    assert!(!queue.autoplay && !queue.is_infinite && !queue.is_generating);
    assert!(queue.automix_items.is_empty());
    assert_eq!(h.api.auth_calls("queue"), queue_calls, "clearing made a request");

    assert!(matches!(
        &h.vm.content,
        ContentState::Queue(LoadState::Ready(page)) if page.up_next.is_empty() && page.continuation.is_none()
    ));

    let resume = h.dir.path().join("resume.json");
    assert!(
        wait_until(WAIT, || std::fs::read_to_string(&resume)
            .is_ok_and(|text| !text.contains("Title demo_track_04"))),
        "cleared songs stayed in the saved queue"
    );
    let bytes = std::fs::read(&resume).expect("resume file");
    let mut restarted = Harness::with_resume_file("clear-queue-restart", &bytes);
    restarted.controller.resume_playback_if_configured();
    let events = restarted.channel.drain();
    apply_events(&mut restarted, events);
    assert_eq!(queue_ids(&restarted.vm.player.state), ["demo_track_03"]);

    h.perform(UiAction::UndoClearQueue);
    assert!(wait_until(WAIT, || {
        h.player.executed().iter().any(|command| {
            matches!(
                command,
                Command::QueueRestore { items, index: None }
                    if items.iter().map(|item| item.video_id.as_str()).collect::<Vec<_>>()
                        == ["demo_track_04", "demo_track_05", "demo_track_06"]
            )
        })
    }));
    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state()).len() == 4));
    let state = h.controller.player_state();
    assert_eq!(
        queue_ids(&state),
        ["demo_track_03", "demo_track_04", "demo_track_05", "demo_track_06"]
    );
    assert_eq!(
        queue_titles(&state),
        [
            "Title demo_track_03",
            "Title demo_track_04",
            "Title demo_track_05",
            "Title demo_track_06"
        ]
    );
    let events = h.channel.drain();
    apply_events(&mut h, events);
    if let ContentState::Queue(LoadState::Ready(page)) = &h.vm.content {
        assert_eq!(
            page.up_next.iter().map(|entry| entry.track.video_id.as_str()).collect::<Vec<_>>(),
            ["demo_track_04", "demo_track_05", "demo_track_06"]
        );
    }
}

#[test]
fn undo_after_song_change_puts_old_songs_after_new_and_skips_current() {
    let mut h = started("clear-undo-changed");
    h.player.set_state(state_with_queue(
        &["demo_track_03", "demo_track_04", "demo_track_05"],
        0,
        true,
    ));
    h.perform(UiAction::ClearQueue);
    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state()).len() == 1));

    // The song changed to one of the cleared songs and a new song is queued.
    h.player.set_state(state_with_queue(&["demo_track_04", "demo_track_09"], 0, true));
    h.perform(UiAction::UndoClearQueue);
    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state()).len() == 3));
    let state = h.controller.player_state();
    assert_eq!(queue_ids(&state), ["demo_track_04", "demo_track_09", "demo_track_05"]);
}

#[test]
fn undo_after_new_songs_puts_old_after_new() {
    let mut h = started("clear-undo-new");
    h.player.set_state(state_with_queue(
        &["demo_track_03", "demo_track_04", "demo_track_05"],
        0,
        true,
    ));
    h.perform(UiAction::ClearQueue);
    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state()).len() == 1));
    h.perform(UiAction::QueueAdd { video_id: "demo_track_09".into() });
    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state()).len() == 2));
    h.perform(UiAction::UndoClearQueue);
    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state()).len() == 4));
    assert_eq!(
        queue_ids(&h.controller.player_state()),
        ["demo_track_03", "demo_track_09", "demo_track_04", "demo_track_05"]
    );
}

#[test]
fn clear_queue_ignores_a_late_load_more_result() {
    let mut h = started("clear-late-more");
    h.player.set_state(state_with_queue(
        &["demo_track_03", "demo_track_04", "demo_track_05"],
        0,
        true,
    ));
    load_queue_page(&mut h);
    let gate = Gate::new();
    h.api.set_queue_gate(Some(gate.clone()));
    h.perform(UiAction::LoadMore);
    assert!(gate.wait_started(WAIT), "load more never reached the API");
    h.perform(UiAction::ClearQueue);
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::ClearQueue)));
    let events = h.channel.drain();
    apply_events(&mut h, events);
    assert!(matches!(
        &h.vm.content,
        ContentState::Queue(LoadState::Ready(page)) if page.up_next.is_empty() && page.continuation.is_none()
    ));
    gate.release();
    std::thread::sleep(Duration::from_millis(120));
    let events = h.channel.drain();
    apply_events(&mut h, events);
    assert!(
        matches!(
            &h.vm.content,
            ContentState::Queue(LoadState::Ready(page)) if page.up_next.is_empty()
        ),
        "late load-more result refilled the cleared queue"
    );
    assert_eq!(queue_ids(&h.controller.player_state()), ["demo_track_03"]);
}

#[test]
fn play_next_inserts_after_current_and_moves_queue_rows() {
    let mut h = started("play-next");
    h.player.set_state(state_with_queue(
        &["demo_track_03", "demo_track_04", "demo_track_05"],
        0,
        true,
    ));
    h.perform(UiAction::PlayNext { video_id: "demo_track_09".into(), queue_index: None });
    assert!(wait_until(WAIT, || {
        h.player.executed().iter().any(|command| {
            matches!(
                command,
                Command::QueueAdd(request)
                    if request.video_id == "demo_track_09" && request.index == Some(1)
            )
        })
    }));
    assert!(wait_until(WAIT, || {
        queue_ids(&h.controller.player_state())
            == ["demo_track_03", "demo_track_09", "demo_track_04", "demo_track_05"]
    }));
    let events = h.channel.drain();
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Toast(toast) if toast.message == "Playing next" && toast.kind == ytm_ui::ToastKind::Success
    )));
    apply_events(&mut h, events);

    // Several play-next in a row: the last chosen plays first.
    h.perform(UiAction::PlayNext { video_id: "demo_track_06".into(), queue_index: None });
    assert!(wait_until(WAIT, || {
        queue_ids(&h.controller.player_state())
            == ["demo_track_03", "demo_track_06", "demo_track_09", "demo_track_04", "demo_track_05"]
    }));

    // A queue row moves its own entry instead of inserting a duplicate.
    h.perform(UiAction::PlayNext { video_id: "demo_track_05".into(), queue_index: Some(3) });
    assert!(wait_until(WAIT, || {
        h.player
            .executed()
            .iter()
            .any(|command| matches!(command, Command::QueueMove { from_index: 4, to_index: 1 }))
    }));
    assert!(wait_until(WAIT, || {
        queue_ids(&h.controller.player_state())
            == ["demo_track_03", "demo_track_05", "demo_track_06", "demo_track_09", "demo_track_04"]
    }));
}

#[test]
fn play_next_starts_the_song_when_nothing_is_playing() {
    let mut h = started("play-next-empty");
    h.player.set_state(PlayerState::default());
    h.perform(UiAction::PlayNext { video_id: "demo_track_09".into(), queue_index: None });
    assert!(wait_until(WAIT, || {
        let commands = h.player.executed();
        commands.iter().any(|command| {
            matches!(
                command,
                Command::Navigate(target) if target.video_id == "demo_track_09"
            )
        }) && commands.contains(&Command::Play)
    }));
    assert!(
        !h.player.executed().iter().any(|command| matches!(command, Command::QueueAdd(_))),
        "empty queue should start the song instead of adding it"
    );
}

#[test]
fn not_interested_queue_row_toast_undo_restores_entry_and_clears_rating() {
    let mut h = started("not-interested-undo");
    h.player.set_state(state_with_queue(
        &["demo_track_03", "demo_track_04", "demo_track_05"],
        0,
        true,
    ));
    load_queue_page(&mut h);
    let dir = h.dir.path().join("recommendations");
    let api = Arc::new(ApiCandidates(Arc::new(ytm_api::DemoApi::new())));
    h.controller.attach_discovery(Options::new(dir, api), Arc::default());
    h.controller.start_discovery();

    h.perform(UiAction::SetNotInterested {
        video_id: "demo_track_04".into(),
        on: true,
        queue_index: Some(2),
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::Toast(toast)
                    if toast.message == "Removed from queue. You'll get fewer like this."
                        && toast.action == Some(ToastAction::UndoNotInterested)
            )
        })
    });
    apply_events(&mut h, events);
    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state())
        == ["demo_track_03", "demo_track_05"]));
    assert!(wait_until(WAIT, || {
        h.controller.player_state().queue.as_ref().is_some_and(|queue| queue.items.len() == 2)
    }));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(
            |event| matches!(event, UiEvent::NotInterested(ids) if ids.contains("demo_track_04")),
        )
    });
    apply_events(&mut h, events);

    h.perform(UiAction::UndoNotInterested);
    assert!(wait_until(WAIT, || {
        queue_ids(&h.controller.player_state())
            == ["demo_track_03", "demo_track_04", "demo_track_05"]
    }));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(
            |event| matches!(event, UiEvent::NotInterested(ids) if !ids.contains("demo_track_04")),
        )
    });
    apply_events(&mut h, events);
    assert!(!h.vm.not_interested.contains("demo_track_04"));
}

#[test]
fn not_interested_on_the_playing_song_skips_toasts_and_undo_stays_put() {
    let mut h = started("not-interested-skip");
    let mut state = state_with_queue(&["demo_track_03", "demo_track_04"], 0, true);
    state.queue.as_mut().expect("queue").repeat_mode = RepeatMode::None;
    h.player.set_state(state);
    let dir = h.dir.path().join("recommendations");
    let api = Arc::new(ApiCandidates(Arc::new(ytm_api::DemoApi::new())));
    h.controller.attach_discovery(Options::new(dir, api), Arc::default());
    h.controller.start_discovery();

    h.perform(UiAction::SetNotInterested {
        video_id: "demo_track_03".into(),
        on: true,
        queue_index: None,
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::Toast(toast)
                    if toast.message == "Skipped. You'll get fewer like this."
                        && toast.action == Some(ToastAction::UndoNotInterested)
            )
        })
    });
    apply_events(&mut h, events);
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::Next)));

    h.perform(UiAction::UndoNotInterested);
    let events = h.events_until(WAIT, |events| {
        events.iter().any(
            |event| matches!(event, UiEvent::NotInterested(ids) if !ids.contains("demo_track_03")),
        )
    });
    apply_events(&mut h, events);
    let skips = |command: &&Command| matches!(command, Command::Next | Command::Previous);
    assert_eq!(h.player.executed().iter().filter(skips).count(), 1, "undo does not jump back");
}

fn page_rows(h: &mut Harness) -> Vec<String> {
    let events = h.channel.drain();
    apply_events(h, events);
    match &h.vm.content {
        ContentState::Queue(LoadState::Ready(page)) => {
            page.up_next.iter().map(|entry| entry.track.video_id.clone()).collect()
        }
        _ => Vec::new(),
    }
}

/// The player holds what the page lists, and the page shows exactly the order
/// the player will play after each change.
fn queue_page_of(name: &str) -> (Harness, Vec<String>) {
    let mut h = started(name);
    // The engine is buffering while its list is on the way.
    let mut fetching = state_with_queue(&["demo_track_01"], 0, true);
    fetching.track_state = VideoState::Buffering;
    h.player.set_state(fetching);
    load_queue_page(&mut h);
    let rows: Vec<String> = page_rows(&mut h);
    assert!(rows.len() >= 4);
    let mut ids = vec!["demo_track_01"];
    ids.extend(rows.iter().map(String::as_str));
    h.player.set_state(state_with_queue(&ids, 0, true));
    assert_eq!(page_rows(&mut h), rows);
    (h, rows)
}

fn expect_order(h: &mut Harness, rows: &[String]) {
    let mut expected = vec!["demo_track_01".to_owned()];
    expected.extend(rows.iter().cloned());
    assert!(wait_until(WAIT, || queue_ids(&h.controller.player_state()) == expected));
    // The page follows the player's state event.
    let mut shown = page_rows(h);
    let until = std::time::Instant::now() + WAIT;
    while shown != rows && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
        shown = page_rows(h);
    }
    assert_eq!(shown, rows);
    let state = h.controller.player_state();
    assert_eq!(state.track.as_ref().map(|track| track.id.as_str()), Some("demo_track_01"));
}

#[test]
fn play_next_shows_at_once_on_the_queue_page() {
    let (mut h, mut rows) = queue_page_of("play-next-page");
    h.perform(UiAction::PlayNext { video_id: rows[2].clone(), queue_index: Some(2) });
    let row = rows.remove(2);
    rows.insert(0, row);
    expect_order(&mut h, &rows);
}

#[test]
fn moving_and_removing_rows_moves_those_songs_on_the_page_and_in_the_player() {
    let (mut h, mut rows) = queue_page_of("move-queue-row");
    // A drag up, then down.
    for (from, to) in [(2, 0), (0, 3)] {
        h.perform(UiAction::QueueMove { from_index: from, to_index: to });
        let row = rows.remove(from);
        rows.insert(to, row);
        expect_order(&mut h, &rows);
    }
    h.perform(UiAction::QueueRemove { index: 1 });
    rows.remove(1);
    expect_order(&mut h, &rows);
}

fn page_ids(h: &Harness) -> Vec<String> {
    match &h.vm.content {
        ContentState::Queue(LoadState::Ready(page)) => {
            page.up_next.iter().map(|entry| entry.track.video_id.clone()).collect()
        }
        _ => Vec::new(),
    }
}

fn drain_until(h: &mut Harness, done: impl Fn(&Harness) -> bool) -> bool {
    wait_until(WAIT, || {
        let events = h.events_until(Duration::from_millis(20), |_| false);
        apply_events(h, events);
        done(h)
    })
}

#[test]
fn a_skip_by_not_interested_leaves_the_queue_page_right() {
    let mut h = started("not-interested-skip-page");
    let ids = ["demo_track_03", "demo_track_04", "demo_track_05"];
    let mut state = state_with_queue(&ids, 0, true);
    state.queue.as_mut().expect("queue").repeat_mode = RepeatMode::None;
    h.player.set_state(state.clone());
    load_queue_page(&mut h);
    let dir = h.dir.path().join("recommendations");
    let api = Arc::new(ApiCandidates(Arc::new(ytm_api::DemoApi::new())));
    h.controller.attach_discovery(Options::new(dir, api), Arc::default());
    h.controller.start_discovery();

    h.perform(UiAction::SetNotInterested { video_id: ids[0].into(), on: true, queue_index: None });
    assert!(wait_until(WAIT, || h.player.executed().contains(&Command::Next)));
    // The player moves on, as the engine does for Next.
    state.track = Some(Track::placeholder(ids[1]));
    state.queue.as_mut().expect("queue").selected_item_index = 1;
    h.player.set_state(state);
    assert!(drain_until(&mut h, |h| page_ids(h) == ["demo_track_05"]), "{:?}", page_ids(&h));

    h.perform(UiAction::UndoNotInterested);
    assert!(drain_until(&mut h, |h| !h.vm.not_interested.contains("demo_track_03")));
    assert_eq!(page_ids(&h), ["demo_track_05"], "undo only clears the mark");
}

#[test]
fn load_more_on_the_queue_page_keeps_the_songs_and_the_player_gets_them() {
    let mut h = started("queue-load-more");
    h.player.set_state(state_with_queue(&["demo_track_03", "demo_track_04"], 0, true));
    load_queue_page(&mut h);
    let before = page_ids(&h);
    let held = queue_ids(&h.controller.player_state());
    h.perform(UiAction::LoadMore);
    assert!(
        drain_until(&mut h, |h| queue_ids(&h.controller.player_state()).len() > held.len()),
        "the player got no further songs"
    );
    let added: Vec<String> = queue_ids(&h.controller.player_state())[held.len()..].to_vec();
    assert!(
        drain_until(&mut h, |h| added.iter().all(|id| page_ids(h).contains(id))),
        "loaded songs disappeared: {added:?} not in {:?} (before {before:?})",
        page_ids(&h)
    );
}

#[test]
fn home_hide_actions_emit_hidden_home_and_record_song_feedback() {
    let mut h = Harness::new("home-hide");
    let dir = h.dir.path().join("recommendations");
    let api = Arc::new(ApiCandidates(Arc::new(ytm_api::DemoApi::new())));
    h.controller.attach_discovery(Options::new(dir, api), Arc::default());
    h.controller.start_discovery();

    h.perform(UiAction::HideHomeCard {
        card: "video:demo_track_01".into(),
        video_id: Some("demo_track_01".into()),
    });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::HomeHidden { cards, .. } if cards.contains("video:demo_track_01"))
        }) && events.iter().any(|event| {
            matches!(event, UiEvent::NotInterested(ids) if ids.contains("demo_track_01"))
        })
    });
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::HomeHidden { cards, .. } if cards.contains("video:demo_track_01")
        )),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::NotInterested(ids) if ids.contains("demo_track_01")
        )),
        "{events:?}"
    );

    h.perform(UiAction::HideHomeShelf { shelf: "made for you".into() });
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::HomeHidden { shelves, .. } if shelves.contains("made for you"))
        })
    });
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::HomeHidden { shelves, .. } if shelves.contains("made for you")
        )),
        "{events:?}"
    );
}
