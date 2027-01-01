//! End of queue autoplay: when the last song ends (or Next has nothing after
//! it), recommendations fill the queue and playback continues.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Harness, wait_until};
use ytm_app::discover::Options;
use ytm_app::discover::fetch::ApiCandidates;
use ytm_core::{
    Event, PlaybackSignal, PlayerState, Queue, QueueItem, RepeatMode, Track, VideoState,
};
use ytm_recommend::{Engine, SongRef, Source};
use ytm_ui::UiAction;

const WAIT: Duration = Duration::from_secs(4);

fn seeded(name: &str) -> Harness {
    let h = Harness::new(name);
    let dir = h.dir.path().join("recommendations");
    let mut engine = Engine::open(&dir.join("signed-out"), 1);
    let songs = (0..30).map(|i| {
        let song = SongRef::new(format!("r{i}"), format!("Rec {i}"), format!("Artist {i}"));
        (song, Source::NewRelease)
    });
    engine.observe_candidates(songs.collect(), 1);
    engine.save().expect("seed candidates");
    let api = Arc::new(ApiCandidates(Arc::new(ytm_api::DemoApi::signed_out())));
    h.controller.attach_discovery(Options::new(dir, api), Arc::default());
    h.controller.start_discovery();
    h
}

fn one_song_radio() -> PlayerState {
    PlayerState {
        track_state: VideoState::Playing,
        volume: 50,
        track: Some(Track::placeholder("demo_track_03")),
        queue: Some(Queue {
            items: vec![QueueItem::new("demo_track_03", "Title demo_track_03")],
            selected_item_index: 0,
            repeat_mode: RepeatMode::None,
            is_infinite: true,
            ..Queue::default()
        }),
        ..PlayerState::default()
    }
}

#[test]
fn the_end_of_the_only_song_fills_with_recommendations_and_plays_the_next() {
    let h = seeded("autoplay-end");
    let mut ended = one_song_radio();
    ended.track_state = VideoState::Paused;
    ended.queue.as_mut().expect("queue").is_infinite = false;
    h.player.set_state(ended);
    h.player.publish(Event::PlaybackSignal(PlaybackSignal::EndOfQueue));
    assert!(wait_until(WAIT, || !h.player.restored().is_empty()), "no recommendation queue");
    let restored = h.player.restored();
    let snapshot = restored.last().expect("snapshot");
    assert_eq!(snapshot.track_state, VideoState::Playing);
    let queue = snapshot.queue.as_ref().expect("queue");
    assert_eq!(queue.items.len(), 11, "current plus ten recommendations");
    assert_eq!(queue.selected_item_index, 1);
    let first = queue.items[1].video_id.clone();
    assert_eq!(snapshot.track.as_ref().map(|t| t.id.as_str()), Some(first.as_str()));
    assert!(first.starts_with('r'), "recommended song: {first}");
    let mut ids: Vec<&str> = queue.items.iter().map(|i| i.video_id.as_str()).collect();
    let len = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), len, "no duplicate songs");
}

#[test]
fn recommendations_off_does_not_fill_at_the_end() {
    let h = seeded("autoplay-off");
    h.store.set("recommendations.enabled", serde_json::json!(false)).expect("setting");
    h.controller.refresh_discovery();
    let mut ended = one_song_radio();
    ended.track_state = VideoState::Paused;
    ended.queue.as_mut().expect("queue").is_infinite = false;
    h.player.set_state(ended);
    h.player.publish(Event::PlaybackSignal(PlaybackSignal::EndOfQueue));
    std::thread::sleep(Duration::from_millis(250));
    assert!(h.player.restored().is_empty());
}

#[test]
fn after_clear_queue_the_end_of_the_song_brings_recommendations() {
    let mut h = seeded("autoplay-cleared");
    h.player.apply_queue_edits(true);
    let mut ended = one_song_radio();
    ended.track_state = VideoState::Paused;
    ended.queue.as_mut().expect("queue").is_infinite = false;
    h.player.set_state(ended);
    h.perform(UiAction::ClearQueue);
    h.player.publish(Event::PlaybackSignal(PlaybackSignal::EndOfQueue));
    assert!(wait_until(WAIT, || !h.player.restored().is_empty()), "playback stopped");
    let restored = h.player.restored();
    let snapshot = restored.last().expect("snapshot");
    assert_eq!(snapshot.track_state, VideoState::Playing);
    assert!(snapshot.track.as_ref().is_some_and(|track| track.id.starts_with('r')));
}

#[test]
fn after_clear_queue_nothing_plays_with_recommendations_off() {
    let mut h = seeded("autoplay-cleared-off");
    h.player.apply_queue_edits(true);
    h.store.set("recommendations.enabled", serde_json::json!(false)).expect("setting");
    h.controller.refresh_discovery();
    let mut ended = one_song_radio();
    ended.track_state = VideoState::Paused;
    ended.queue.as_mut().expect("queue").is_infinite = false;
    h.player.set_state(ended);
    h.perform(UiAction::ClearQueue);
    h.player.publish(Event::PlaybackSignal(PlaybackSignal::EndOfQueue));
    std::thread::sleep(Duration::from_millis(250));
    assert!(h.player.restored().is_empty());
}
