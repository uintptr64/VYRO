//! A queue the app offers by itself is not the session to continue: only what
//! the user really played is saved for the next launch.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Harness, wait_until};
use ytm_app::discover::Options;
use ytm_app::discover::fetch::ApiCandidates;
use ytm_core::{PlayerState, Track, VideoState};
use ytm_recommend::{Engine, SongRef, Source};
use ytm_ui::UiAction;

const WAIT: Duration = Duration::from_secs(4);

#[test]
fn an_offered_queue_is_saved_only_once_it_has_played() {
    let mut h = Harness::new("offered-queue");
    let dir = h.dir.path().join("recommendations");
    let mut engine = Engine::open(&dir.join("signed-out"), 1);
    let songs = (0..30).map(|i| {
        let song = SongRef::new(format!("s{i}"), format!("Song {i}"), format!("Artist {i}"));
        (song, Source::NewRelease)
    });
    engine.observe_candidates(songs.collect(), 1);
    engine.save().expect("seed the candidates");

    let api = Arc::new(ApiCandidates(Arc::new(ytm_api::DemoApi::signed_out())));
    h.controller.attach_discovery(Options::new(dir, api), Arc::default());
    h.controller.start_discovery();
    let mut offered = None;
    assert!(wait_until(WAIT, || {
        for event in h.channel.drain() {
            h.vm.apply_event(event);
        }
        offered = h.vm.player.state.track.as_ref().map(|track| track.id.clone());
        offered.is_some()
    }));
    let offered = offered.expect("a queue");
    let saved = h.dir.path().join("resume.json");
    let holds = |id: &str| {
        std::fs::read_to_string(&saved).is_ok_and(|text| text.contains(&format!("\"{id}\"")))
    };
    assert!(!holds(&offered), "offering it saved it");

    h.perform(UiAction::PlayPause);
    let report = |state: VideoState| PlayerState {
        track_state: state,
        track: Some(Track::placeholder(offered.clone())),
        ..PlayerState::default()
    };
    h.player.set_state(report(VideoState::Buffering));
    assert!(!holds(&offered), "loading is not playing");
    h.player.set_state(report(VideoState::Playing));
    assert!(wait_until(WAIT, || holds(&offered)));
}
