mod common;

use std::time::Duration;

use common::{Harness, block_on_api, wait_until};
use ytm_api::{
    AccountProfile, AccountState, ApiError, Cancellation, CreatePlaylistRequest, MusicApi,
    PlaylistEdit, PlaylistPage, Session,
};
use ytm_core::{PlayerBackend, PlayerState, Queue, QueueItem, VideoState};
use ytm_ui::{Route, UiAction, UiEvent};

const WAIT: Duration = Duration::from_secs(5);

fn profile(name: &str, channel_id: &str) -> AccountProfile {
    AccountProfile {
        name: name.into(),
        handle: None,
        channel_id: Some(channel_id.into()),
        datasync_id: None,
        avatar: None,
        is_premium: true,
        membership_unknown: false,
    }
}

fn establish(h: &Harness, cookie: &str, name: &str, channel_id: &str) -> Session {
    let session = Session::from_cookie_header(cookie);
    h.api.set_session_verification(&session, Ok(AccountState::SignedIn(profile(name, channel_id))));
    h.controller.set_session(session.clone());
    assert!(wait_until(WAIT, || h.api.auth_calls("library") >= 1));
    std::thread::sleep(Duration::from_millis(30));
    session
}

fn playlist_route(id: &str) -> Route {
    Route::Playlist { id: id.to_owned() }
}

fn loaded_playlist(events: &[UiEvent], id: &str) -> Option<PlaylistPage> {
    events.iter().rev().find_map(|event| match event {
        UiEvent::PageLoaded {
            route: Route::Playlist { id: rid },
            page: ytm_ui::LoadedPage::Playlist(page),
        } if rid == id => Some(page.clone()),
        _ => None,
    })
}

fn navigate_to_playlist(h: &mut Harness, id: &str) -> PlaylistPage {
    let _ = h.channel.drain();
    let route = playlist_route(id);
    h.perform(UiAction::Navigate(route.clone()));
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(event, UiEvent::PageLoaded { route: r, page: ytm_ui::LoadedPage::Playlist(_) } if *r == route)
        })
    });
    loaded_playlist(&events, id).expect("playlist page loaded")
}

fn toasts_with(events: &[UiEvent], needle: &str) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, UiEvent::Notice(toast) if toast.text(1).contains(needle)))
        .count()
}

fn sidebar_count(events: &[UiEvent], id: &str) -> Option<Option<u32>> {
    events.iter().rev().find_map(|event| match event {
        UiEvent::LibrarySidebar(view) => {
            view.playlists.iter().find(|playlist| playlist.id == id).map(|playlist| playlist.count)
        }
        _ => None,
    })
}

#[test]
fn removing_a_song_updates_the_page_saved_playlist_sidebar_and_keeps_the_queue() {
    let mut h = Harness::new("playlist-remove-ok");
    let sidebar_dir = h.dir.path().join("sidebar");
    h.controller.attach_sidebar_cache(sidebar_dir.clone());
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    assert!(wait_until(WAIT, || {
        h.channel.drain().iter().any(|event| matches!(
            event,
            UiEvent::LibrarySidebar(view)
                if view.playlists.iter().any(|p| p.id == "PLdemo_roadtrip" && p.count == Some(24))
        ))
    }));

    let queue = Queue {
        items: vec![QueueItem::new("demo_track_02", "Queued track")],
        selected_item_index: 0,
        ..Queue::default()
    };
    let mut player = PlayerState {
        track_state: VideoState::Playing,
        queue: Some(queue.clone()),
        ..PlayerState::default()
    };
    player.track = Some(ytm_core::Track::placeholder("demo_track_02"));
    h.player.set_state(player);
    let _ = h.channel.drain();

    let page = navigate_to_playlist(&mut h, "PLdemo_roadtrip");
    assert_eq!(page.track_count, 24);
    assert_eq!(page.tracks.len(), 10);
    let removed = page.tracks[1].clone();
    let removed_set = removed.set_video_id.clone().expect("row set id");
    let original_ids: Vec<_> = page.tracks.iter().map(|t| t.video_id.clone()).collect();
    let _ = h.channel.drain();

    h.perform(UiAction::EditPlaylist {
        playlist_id: "VLPLdemo_roadtrip".into(),
        edit: PlaylistEdit::RemoveVideo {
            video_id: removed.video_id.clone(),
            set_video_id: Some(removed_set.clone()),
        },
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "Removed from playlist") > 0
            && sidebar_count(events, "PLdemo_roadtrip") == Some(Some(23))
    });
    assert_eq!(toasts_with(&events, "Couldn't remove this song from the playlist"), 0);
    assert!(toasts_with(&events, "Removed from playlist") > 0, "{events:?}");

    // The optimistic page update came first: the row vanished at once and the
    // count dropped, before the success toast.
    let optimistic_at = events
        .iter()
        .position(|event| matches!(
            event,
            UiEvent::PageLoaded { route, page: ytm_ui::LoadedPage::Playlist(page) }
                if *route == playlist_route("PLdemo_roadtrip")
                    && page.track_count == 23
                    && page.tracks.len() == 9
                    && page.tracks.iter().all(|t| t.set_video_id.as_deref() != Some(&removed_set))
        ))
        .expect("optimistic removed page event");
    let toast_at = events
        .iter()
        .position(
            |event| matches!(event, UiEvent::Notice(t) if t.text(1) == "Removed from playlist"),
        )
        .expect("success toast");
    assert!(optimistic_at < toast_at, "row must disappear before the write finishes");

    // Exactly one edit request, with the normalized playlist id and set id.
    let edits = h.api.edit_calls();
    assert_eq!(edits.len(), 1, "one edit request per user action: {edits:?}");
    assert_eq!(edits[0].0, "PLdemo_roadtrip");
    match &edits[0].1 {
        PlaylistEdit::RemoveVideo { video_id, set_video_id } => {
            assert_eq!(video_id, &removed.video_id);
            assert_eq!(set_video_id.as_deref(), Some(removed_set.as_str()));
        }
        other => panic!("unexpected edit {other:?}"),
    }

    // The service-side saved playlist is updated, with the chosen row gone and
    // the other rows in their original order.
    let saved = block_on_api(h.api.inner.playlist("PLdemo_roadtrip", None, &Cancellation::new()))
        .expect("saved playlist");
    assert_eq!(saved.track_count, 23);
    let mut expected_ids = original_ids.clone();
    expected_ids.remove(1);
    // The server page refills from the next entry after the removed one.
    expected_ids.push("demo_track_11".to_owned());
    let saved_ids: Vec<_> = saved.tracks.iter().map(|t| t.video_id.clone()).collect();
    assert_eq!(saved_ids, expected_ids);
    assert!(saved.tracks.iter().all(|t| t.set_video_id.as_deref() != Some(&removed_set)));

    // The sidebar's saved copy on disk carries the new count too.
    let files: Vec<_> = std::fs::read_dir(&sidebar_dir)
        .expect("sidebar dir")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert!(!files.is_empty(), "sidebar cache file written");
    let saved_sidebar = std::fs::read_to_string(&files[0]).expect("sidebar cache");
    assert!(saved_sidebar.contains("\"count\":23"), "{saved_sidebar}");

    // Songs already in the queue stay.
    assert_eq!(h.player.state().queue.as_ref(), Some(&queue));

    // Going back and returning reloads the playlist without the removed song.
    h.perform(UiAction::Navigate(Route::Home));
    let _ = h.events_until(WAIT, |events| {
        events.iter().any(|event| matches!(event, UiEvent::PageLoaded { route: Route::Home, .. }))
    });
    let _ = h.channel.drain();
    h.perform(UiAction::Back);
    let events = h.events_until(WAIT, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                UiEvent::PageLoaded { route, page: ytm_ui::LoadedPage::Playlist(_) }
                    if *route == playlist_route("PLdemo_roadtrip")
            )
        })
    });
    let returned = loaded_playlist(&events, "PLdemo_roadtrip").expect("returned page");
    assert_eq!(returned.track_count, 23);
    assert!(returned.tracks.iter().all(|t| t.set_video_id.as_deref() != Some(&removed_set)));
}

#[test]
fn failed_remove_restores_the_row_at_its_old_place_and_toasts_the_reason() {
    let mut h = Harness::new("playlist-remove-fail");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let page = navigate_to_playlist(&mut h, "PLdemo_roadtrip");
    let removed = page.tracks[1].clone();
    let removed_set = removed.set_video_id.clone().expect("row set id");
    let original_ids: Vec<_> = page.tracks.iter().map(|t| t.video_id.clone()).collect();
    let _ = h.channel.drain();

    h.api.fail_next_auth(
        "edit_playlist",
        1,
        ApiError::Server {
            status: 400,
            message: "YouTube Music rejected the playlist edit".into(),
        },
    );
    h.perform(UiAction::EditPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        edit: PlaylistEdit::RemoveVideo {
            video_id: removed.video_id.clone(),
            set_video_id: Some(removed_set.clone()),
        },
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "Couldn't remove this song from the playlist") > 0
    });
    let toast = events
        .iter()
        .find_map(|event| match event {
            UiEvent::Notice(toast)
                if toast.text(1).contains("Couldn't remove this song from the playlist") =>
            {
                Some(toast.text(1).clone())
            }
            _ => None,
        })
        .expect("failure toast");
    assert_eq!(
        toast,
        "Couldn't remove this song from the playlist. YouTube Music rejected the playlist edit"
    );
    let pages: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::PageLoaded { route, page: ytm_ui::LoadedPage::Playlist(page) }
                if *route == playlist_route("PLdemo_roadtrip") =>
            {
                Some(page.clone())
            }
            _ => None,
        })
        .collect();
    assert!(pages.len() >= 2, "optimistic removal then rollback: {pages:?}");
    assert_eq!(pages[0].tracks.len(), 9, "row removed at once");
    let restored = pages.last().unwrap();
    assert_eq!(restored.track_count, 24);
    assert_eq!(
        restored.tracks.iter().map(|t| t.video_id.clone()).collect::<Vec<_>>(),
        original_ids
    );
    assert_eq!(restored.tracks[1].set_video_id.as_deref(), Some(removed_set.as_str()));
    assert_eq!(h.api.edit_calls().len(), 1, "no automatic retry of a failed write");
    let saved = block_on_api(h.api.inner.playlist("PLdemo_roadtrip", None, &Cancellation::new()))
        .expect("saved playlist");
    assert_eq!(saved.track_count, 24);
}

#[test]
fn a_page_without_set_ids_refetches_once_then_removes_the_right_entry() {
    let mut h = Harness::new("playlist-remove-refetch");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let expected_set =
        block_on_api(h.api.inner.playlist("PLdemo_roadtrip", None, &Cancellation::new()))
            .expect("saved playlist")
            .tracks[0]
            .set_video_id
            .clone()
            .expect("set id");

    h.api.strip_set_video_ids_once();
    let playlist_calls = h.api.auth_calls("playlist");
    let page = navigate_to_playlist(&mut h, "PLdemo_roadtrip");
    assert_eq!(page.tracks[0].set_video_id, None, "old saved page has no set id");
    assert_eq!(h.api.auth_calls("playlist"), playlist_calls + 1);
    let video_id = page.tracks[0].video_id.clone();
    let _ = h.channel.drain();

    h.perform(UiAction::EditPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        edit: PlaylistEdit::RemoveVideo { video_id: video_id.clone(), set_video_id: None },
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "Removed from playlist") > 0
            || toasts_with(events, "Couldn't remove this song from the playlist") > 0
    });
    assert_eq!(toasts_with(&events, "Removed from playlist"), 1, "{events:?}");
    assert_eq!(
        h.api.auth_calls("playlist"),
        playlist_calls + 2,
        "initial page plus exactly one refetch to obtain the set id"
    );
    let edits = h.api.edit_calls();
    assert_eq!(edits.len(), 1);
    match &edits[0].1 {
        PlaylistEdit::RemoveVideo { video_id: id, set_video_id } => {
            assert_eq!(id, &video_id);
            assert_eq!(set_video_id.as_deref(), Some(expected_set.as_str()));
        }
        other => panic!("unexpected edit {other:?}"),
    }
    let final_page = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::PageLoaded { route, page: ytm_ui::LoadedPage::Playlist(page) }
                if *route == playlist_route("PLdemo_roadtrip") =>
            {
                Some(page.clone())
            }
            _ => None,
        })
        .expect("updated page");
    assert_eq!(final_page.track_count, 23);
    assert!(
        final_page.tracks.iter().all(|t| t.set_video_id.as_deref() != Some(expected_set.as_str()))
    );
}

#[test]
fn a_row_still_without_a_set_id_after_refetch_is_restored_with_a_clear_message() {
    let mut h = Harness::new("playlist-remove-missing-set-id");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    h.api.set_strip_set_video_ids(true);
    let page = navigate_to_playlist(&mut h, "PLdemo_roadtrip");
    let playlist_calls = h.api.auth_calls("playlist");
    let original_ids: Vec<_> = page.tracks.iter().map(|t| t.video_id.clone()).collect();
    let video_id = page.tracks[0].video_id.clone();
    let _ = h.channel.drain();

    h.perform(UiAction::EditPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        edit: PlaylistEdit::RemoveVideo { video_id, set_video_id: None },
    });
    let events = h.events_until(WAIT, |events| {
        toasts_with(events, "Couldn't remove this song from the playlist") > 0
    });
    let toast = events
        .iter()
        .find_map(|event| match event {
            UiEvent::Notice(toast)
                if toast.text(1).contains("Couldn't remove this song from the playlist") =>
            {
                Some(toast.text(1).clone())
            }
            _ => None,
        })
        .expect("clear missing id toast");
    assert!(
        toast.contains("didn't identify this playlist entry"),
        "message must explain the missing entry id: {toast}"
    );
    assert_eq!(h.api.auth_calls("playlist"), playlist_calls + 1, "one refetch only");
    assert!(h.api.edit_calls().is_empty(), "never guess and never send a write");
    let final_page = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::PageLoaded { route, page: ytm_ui::LoadedPage::Playlist(page) }
                if *route == playlist_route("PLdemo_roadtrip") =>
            {
                Some(page.clone())
            }
            _ => None,
        })
        .expect("restored page");
    assert_eq!(final_page.track_count, 24);
    assert_eq!(
        final_page.tracks.iter().map(|t| t.video_id.clone()).collect::<Vec<_>>(),
        original_ids
    );
}

#[test]
fn removing_one_of_two_identical_songs_removes_only_the_chosen_entry() {
    let mut h = Harness::new("playlist-remove-duplicate");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let request = CreatePlaylistRequest {
        title: "Duplicates".into(),
        description: String::new(),
        privacy: ytm_api::PlaylistPrivacy::Private,
        video_ids: vec!["demo_track_01".into(), "demo_track_01".into(), "demo_track_02".into()],
    };
    let summary = block_on_api(h.api.inner.create_playlist(request, &Cancellation::new()))
        .expect("create playlist");
    let page = navigate_to_playlist(&mut h, &summary.id);
    assert_eq!(page.tracks.len(), 3);
    let first_set = page.tracks[0].set_video_id.clone().expect("first set id");
    let second_set = page.tracks[1].set_video_id.clone().expect("second set id");
    assert_ne!(first_set, second_set);
    assert_eq!(page.tracks[0].video_id, page.tracks[1].video_id);
    let _ = h.channel.drain();

    h.perform(UiAction::EditPlaylist {
        playlist_id: summary.id.clone(),
        edit: PlaylistEdit::RemoveVideo {
            video_id: "demo_track_01".into(),
            set_video_id: Some(second_set.clone()),
        },
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Removed from playlist") > 0);
    assert_eq!(toasts_with(&events, "Couldn't remove this song from the playlist"), 0);
    let final_page = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::PageLoaded { route, page: ytm_ui::LoadedPage::Playlist(page) }
                if *route == playlist_route(&summary.id) =>
            {
                Some(page.clone())
            }
            _ => None,
        })
        .expect("updated page");
    assert_eq!(final_page.track_count, 2);
    assert_eq!(
        final_page.tracks.iter().map(|t| t.video_id.as_str()).collect::<Vec<_>>(),
        vec!["demo_track_01", "demo_track_02"]
    );
    assert_eq!(final_page.tracks[0].set_video_id.as_deref(), Some(first_set.as_str()));
    let saved = block_on_api(h.api.inner.playlist(&summary.id, None, &Cancellation::new()))
        .expect("saved playlist");
    assert_eq!(saved.tracks.len(), 2);
    assert_eq!(saved.tracks[0].set_video_id.as_deref(), Some(first_set.as_str()));
}

#[test]
fn moving_a_song_updates_the_page_and_sends_both_set_video_ids() {
    let mut h = Harness::new("playlist-move-ok");
    establish(&h, "SAPISID=account-a", "Listener A", "UC_A");
    let page = navigate_to_playlist(&mut h, "PLdemo_roadtrip");
    let first = page.tracks[0].clone();
    let second = page.tracks[1].clone();
    let first_set = first.set_video_id.clone().expect("first set id");
    let second_set = second.set_video_id.clone().expect("second set id");
    let _ = h.channel.drain();

    h.perform(UiAction::EditPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        edit: PlaylistEdit::MoveVideo {
            video_id: second.video_id.clone(),
            before_video_id: Some(first.video_id.clone()),
            set_video_id: Some(second_set.clone()),
            before_set_video_id: Some(first_set.clone()),
        },
    });
    let events = h.events_until(WAIT, |events| toasts_with(events, "Playlist updated") > 0);
    assert_eq!(toasts_with(&events, "Couldn't move this song in the playlist"), 0);
    let edits = h.api.edit_calls();
    assert_eq!(edits.len(), 1);
    match &edits[0].1 {
        PlaylistEdit::MoveVideo {
            video_id,
            before_video_id,
            set_video_id,
            before_set_video_id,
        } => {
            assert_eq!(video_id, &second.video_id);
            assert_eq!(before_video_id.as_deref(), Some(first.video_id.as_str()));
            assert_eq!(set_video_id.as_deref(), Some(second_set.as_str()));
            assert_eq!(before_set_video_id.as_deref(), Some(first_set.as_str()));
        }
        other => panic!("unexpected edit {other:?}"),
    }
    let final_page = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::PageLoaded { route, page: ytm_ui::LoadedPage::Playlist(page) }
                if *route == playlist_route("PLdemo_roadtrip") =>
            {
                Some(page.clone())
            }
            _ => None,
        })
        .expect("updated page");
    assert_eq!(final_page.tracks[0].video_id, second.video_id);
    assert_eq!(final_page.tracks[1].video_id, first.video_id);
    assert_eq!(final_page.tracks[0].set_video_id.as_deref(), Some(second_set.as_str()));
    assert_eq!(final_page.tracks[1].set_video_id.as_deref(), Some(first_set.as_str()));
    let saved = block_on_api(h.api.inner.playlist("PLdemo_roadtrip", None, &Cancellation::new()))
        .expect("saved playlist");
    assert_eq!(saved.tracks[0].video_id, second.video_id);
    assert_eq!(saved.tracks[1].video_id, first.video_id);
}
