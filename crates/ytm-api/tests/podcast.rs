//! Podcast pages against the local fake server. Every reply is synthetic, shaped
//! after public parsers; nothing contacts YouTube.

mod support;

use std::time::Duration;

use serde_json::json;
use support::{Reply, TestServer, fixture, router};
use ytm_api::client::{ClientConfig, InnerTubeClient};
use ytm_api::testing::block_on;
use ytm_api::{Cancellation, ItemKind, MusicApi, SearchFilter};

const SHOW: &str = "MPSPPLsyntheticshow";

fn serve(show: &'static str) -> TestServer {
    TestServer::start(router(move |_, body| {
        match (body["browseId"].as_str(), body["continuation"].as_str()) {
            (Some(SHOW), _) => Reply::json(&fixture("synthetic", show)),
            (_, Some("synthetic-old")) => {
                Reply::json(&fixture("synthetic", "podcast_continuation_old.json"))
            }
            (_, Some("synthetic-new")) => {
                Reply::json(&fixture("synthetic", "podcast_continuation_new.json"))
            }
            // What the old code asked for: a `VL` list that is no podcast.
            _ => Reply::json(r#"{"contents":{}}"#),
        }
    }))
}

fn client(server: &TestServer) -> InnerTubeClient {
    let config = ClientConfig::default()
        .with_loopback_test_base_url(server.base_url())
        .with_timeout(Duration::from_secs(3));
    InnerTubeClient::with_config(config, None, None)
}

#[test]
fn a_show_page_is_read_and_a_bad_row_is_skipped_and_counted() {
    let server = serve("podcast_show.json");
    let cancel = Cancellation::new();
    let page = block_on(client(&server).playlist(SHOW, None, &cancel)).expect("podcast");
    assert_eq!(page.title, "Synthetic Talk Show");
    assert_eq!(page.author.as_deref(), Some("Synthetic Studio"));
    assert_eq!(page.description.as_deref(), Some("An invented show for tests."));
    assert!(page.in_library);
    let ids: Vec<&str> = page.tracks.iter().map(|t| t.video_id.as_str()).collect();
    assert_eq!(ids, ["synthEp0001", "synthEp0002"]);
    assert_eq!(page.tracks[0].duration_secs, Some(5100));
    assert_eq!(page.tracks[0].artist_names(), "Synthetic Talk Show");
    let podcast = page.podcast.expect("details");
    assert_eq!(podcast.skipped, 1);
    assert_eq!(podcast.playlist_id, "PLsyntheticshow");
    assert_eq!(podcast.episodes[1].length.as_deref(), Some("25 min"));
    assert_eq!(podcast.episodes[0].date.as_deref(), Some("Mar 5, 2024"));
    assert!(page.continuation.is_some());
}

#[test]
fn both_continuation_forms_bring_more_episodes() {
    let server = serve("podcast_show.json");
    let client = client(&server);
    let cancel = Cancellation::new();
    let first = block_on(client.playlist(SHOW, None, &cancel)).unwrap();
    let second = block_on(client.playlist(SHOW, first.continuation, &cancel)).unwrap();
    assert_eq!(second.tracks[0].video_id, "synthEp0003");
    assert_eq!(second.podcast.as_ref().unwrap().episodes.len(), 1);
    let third = block_on(client.playlist(SHOW, second.continuation, &cancel)).unwrap();
    assert_eq!(third.tracks[0].video_id, "synthEp0004");
    assert_eq!(third.tracks[0].duration_secs, Some(3 * 3600));
    assert!(third.continuation.is_none());
}

#[test]
fn an_empty_show_is_a_page_not_an_error() {
    let server = serve("podcast_empty.json");
    let cancel = Cancellation::new();
    let page = block_on(client(&server).playlist(SHOW, None, &cancel)).expect("empty show");
    assert_eq!(page.title, "Synthetic Talk Show");
    assert!(page.tracks.is_empty());
}

#[test]
fn the_queue_reply_names_episodes_and_an_episode_result_its_show() {
    let panel = |id: &str, kind: &str| {
        json!({"playlistPanelVideoRenderer": {"videoId": id, "title": {"runs": [{"text": "T"}]},
            "navigationEndpoint": {"watchEndpoint": {"videoId": id,
                "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig":
                    {"musicVideoType": kind}}}}}})
    };
    let queue = json!({"contents": {"playlistPanelRenderer": {"contents": [
        panel("synthEp0001", "MUSIC_VIDEO_TYPE_PODCAST_EPISODE"),
        panel("synthMix001", "MUSIC_VIDEO_TYPE_UGC"),
    ]}}})
    .to_string();
    let column = |run: serde_json::Value| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [run]}}});
    let link = |id: &str, kind: &str| {
        json!({"browseEndpoint": {"browseId": id, "browseEndpointContextSupportedConfigs":
            {"browseEndpointContextMusicConfig": {"pageType": kind}}}})
    };
    let search = json!({"contents": {"sectionListRenderer": {"contents": [{"musicShelfRenderer":
    {"contents": [{"musicResponsiveListItemRenderer": {"flexColumns": [
        column(json!({"text": "An episode", "navigationEndpoint": link("MPEDsynthEp0001",
            "MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE")})),
        column(json!({"text": "The Show", "navigationEndpoint": link(SHOW,
            "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE")})),
    ]}}]}}]}}})
    .to_string();
    let server = TestServer::start(router(move |request, _| {
        Reply::json(if request.path().starts_with("/youtubei/v1/next") { &queue } else { &search })
    }));
    let client = client(&server);
    let cancel = Cancellation::new();
    let queue = block_on(client.queue(None, Some("PLsyntheticshow"), None, &cancel)).unwrap();
    assert_eq!(queue.episodes, ["synthEp0001"]);
    let page = block_on(client.search("x", SearchFilter::All, None, &cancel)).unwrap();
    let item = &page.shelves[0].items[0];
    assert_eq!(item.browse_id.as_deref(), Some(SHOW));
    assert_eq!(item.subtitle.rsplit(" • ").next(), Some("The Show"));
}

#[test]
fn search_results_name_shows_and_episodes() {
    let page_type = |kind: &str| {
        json!({"browseEndpointContextSupportedConfigs":
            {"browseEndpointContextMusicConfig": {"pageType": kind}}})
    };
    let row = |title: &str, id: &str, kind: &str| {
        let mut endpoint = page_type(kind);
        endpoint["browseId"] = json!(id);
        json!({"musicResponsiveListItemRenderer": {"flexColumns": [
            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                {"text": title, "navigationEndpoint": {"browseEndpoint": endpoint}}]}}}]}})
    };
    let reply = json!({"contents": {"tabbedSearchResultsRenderer": {"tabs": [{"tabRenderer":
    {"content": {"sectionListRenderer": {"contents": [{"musicShelfRenderer": {"contents": [
        row("A show", SHOW, "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"),
        row("An episode", "MPEDsynthEp0001", "MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE"),
    ]}}]}}}}]}}})
    .to_string();
    let server = TestServer::start(router(move |_, _| Reply::json(&reply)));
    let cancel = Cancellation::new();
    let page =
        block_on(client(&server).search("x", SearchFilter::All, None, &cancel)).expect("search");
    let items = &page.shelves[0].items;
    assert_eq!((items[0].kind, items[0].id.as_str()), (ItemKind::Podcast, SHOW));
    assert_eq!(items[1].kind, ItemKind::Episode);
    assert_eq!(items[1].playable_video_id(), Some("synthEp0001"));
}
