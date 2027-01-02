//! Real InnerTube client tests against a local fake HTTP server.
//!
//! Signed-out responses come from the scrubbed recorded fixtures under
//! `tests/fixtures/live`; signed-in reads and every write use clearly labelled
//! synthetic fixtures/shapes under `tests/fixtures/synthetic`. No test contacts
//! the network or a real account.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::{Reply, TestServer, fixture, fixture_router, router};
use ytm_api::client::{ClientConfig, InnerTubeClient, SessionUpdate};
use ytm_api::testing::block_on;
use ytm_api::{
    AccountState, ApiError, Cancellation, ConfirmDelete, CreatePlaylistRequest,
    DeletePlaylistRequest, LibrarySection, LibraryTarget, LikeState, LikeTarget, MusicApi,
    PageToken, PlayReport, PlayStop, PlaylistEdit, PlaylistPrivacy, SearchFilter, Session,
};

const LIVE_ALBUM_ID: &str = "MPREb_JCxqCCAndci";
const LIVE_ARTIST_ID: &str = "UCKRnq8aBOCanYlffje7HyvA";
const LIVE_PLAYLIST_ID: &str = "RDCLAK5uy_nDL8KeBrUagwyISwNmyEiSfYgz1gVCesg";
const LIVE_VIDEO_ID: &str = "fRyhqobl0sk";
const LIVE_ALBUM_PLAYLIST_ID: &str = "OLAK5uy_kKH2xVcM6bYx26k1pBkZwYdA7gNBzxDac";

fn fast_config(server: &TestServer) -> ClientConfig {
    ClientConfig::default()
        .with_loopback_test_base_url(server.base_url())
        .with_timeout(Duration::from_secs(3))
        .with_max_read_attempts(3)
        .with_retry_base_delay(Duration::from_millis(10))
}

fn client_for(server: &TestServer, session: Option<Session>) -> InnerTubeClient {
    InnerTubeClient::with_config(fast_config(server), session, None)
}

fn session() -> Session {
    Session::from_cookie_header(
        "SAPISID=sapisid-secret-value; __Secure-1PAPISID=one-papisid-secret; __Secure-3PAPISID=three-papisid-secret; LOGIN_INFO=login-info-value",
    )
    .with_auth_user(2)
    .with_page_id("brand-page-id")
    .with_visitor_data("session-visitor-data")
}

fn logged_in_home_fixture() -> String {
    fixture("live", "home.json")
        .replace(r#"{"key":"logged_in","value":"0"}"#, r#"{"key":"logged_in","value":"1"}"#)
}

#[test]
fn signed_out_reads_parse_recorded_live_shapes() {
    let server = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server, None);
    let cancel = Cancellation::new();

    let home = block_on(client.home(None, &cancel)).expect("home");
    assert!(
        home.shelves.len() >= 2,
        "home shelves: {:?}",
        home.shelves.iter().map(|s| &s.title).collect::<Vec<_>>()
    );
    assert!(home.shelves.iter().any(|shelf| shelf.title == "Take it easy"));
    assert!(home.shelves.iter().any(|shelf| shelf.title == "Song mixes"));
    assert!(home.shelves.iter().flat_map(|shelf| &shelf.items).any(|item| item.video_id.is_some()));
    assert!(
        home.shelves.iter().flat_map(|shelf| &shelf.items).any(|item| item.playlist_id.is_some())
    );
    assert!(home.continuation.is_some());

    let search =
        block_on(client.search("mariah carey", SearchFilter::All, None, &cancel)).expect("search");
    assert_eq!(search.query, "mariah carey");
    assert_eq!(search.filter, SearchFilter::All);
    assert!(!search.shelves.is_empty());
    assert!(
        search.shelves.iter().flat_map(|s| &s.items).any(|item| item.title.contains("All I Want"))
    );

    let album = block_on(client.album(LIVE_ALBUM_ID, &cancel)).expect("album");
    assert_eq!(album.id, LIVE_ALBUM_ID);
    assert_eq!(album.title, "Merry Christmas");
    assert_eq!(album.artists.first().map(|a| a.name.as_str()), Some("Mariah Carey"));
    assert_eq!(album.year, Some(1994));
    assert_eq!(album.track_count, 10);
    assert_eq!(album.duration_secs, 2280);
    assert_eq!(album.tracks.len(), 5, "trimmed recorded fixture keeps 5 tracks");
    assert_eq!(album.tracks[0].title, "Silent Night");
    assert_eq!(album.tracks[0].duration_secs, Some(220));
    assert!(album.artwork.is_some());
    assert!(album.description.as_deref().is_some_and(|d| d.contains("Merry Christmas")));

    let artist = block_on(client.artist(LIVE_ARTIST_ID, &cancel)).expect("artist");
    assert_eq!(artist.name, "Mariah Carey");
    assert_eq!(artist.subscribers.as_deref(), Some("13.5M subscribers"));
    assert_eq!(artist.top_tracks.len(), 5);
    assert!(!artist.albums.is_empty());
    assert!(!artist.singles.is_empty());
    assert!(!artist.related.is_empty());
    assert!(artist.artwork.is_some());

    let playlist = block_on(client.playlist(LIVE_PLAYLIST_ID, None, &cancel)).expect("playlist");
    assert_eq!(playlist.id, LIVE_PLAYLIST_ID);
    assert_eq!(playlist.title, "Mellow Pop Classics");
    assert_eq!(playlist.track_count, 49);
    assert_eq!(playlist.duration_secs, 11280);
    assert_eq!(playlist.tracks.len(), 5);
    assert_eq!(playlist.tracks[0].title, "Thinking out Loud");
    assert_eq!(playlist.tracks[0].artists.first().map(|a| a.name.as_str()), Some("Ed Sheeran"));
    assert!(!playlist.editable);

    let queue = block_on(client.queue(Some(LIVE_VIDEO_ID), None, None, &cancel)).expect("queue");
    let current = queue.current.expect("selected track");
    assert_eq!(current.video_id, LIVE_VIDEO_ID);
    assert_eq!(current.title, "All I Want for Christmas Is You");
    assert_eq!(current.artists.first().map(|a| a.name.as_str()), Some("Mariah Carey"));
    assert_eq!(current.album.as_ref().map(|a| a.title.as_str()), Some("Merry Christmas"));
    assert_eq!(queue.up_next.len(), 5, "single-video queue must follow the radio mix");
    assert_eq!(queue.up_next[0].track.video_id, "1Pm112IW4bw");
    assert_eq!(queue.up_next[0].track.title, "Sleigh Ride");

    let lyrics = block_on(client.lyrics_link(LIVE_VIDEO_ID, &cancel)).expect("lyrics");
    assert_eq!(lyrics.map(|link| link.browse_id), Some("MPLYt_JCxqCCAndci-2".to_owned()));
}

#[test]
fn verify_session_uses_candidate_cookies_and_context_without_touching_main_session() {
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/account/account_menu") {
            let candidate = request.header("x-goog-authuser") == Some("3");
            let body = fixture("synthetic", "account.json")
                .replace("Synthetic Listener", if candidate { "Candidate" } else { "Main" })
                .replace(
                    "UCsyntheticchannel",
                    if candidate { "UCcandidatechannel" } else { "UCmainchannel" },
                );
            Reply::json(&body)
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let main = Session::from_cookie_header("SAPISID=main-secret");
    let candidate = Session::from_cookie_header("SAPISID=candidate-secret")
        .with_auth_user(3)
        .with_page_id("BRAND_PAGE");
    let client =
        Arc::new(InnerTubeClient::with_config(fast_config(&server), Some(main.clone()), None));
    let state = block_on(client.verify_session(&candidate, &Cancellation::new())).expect("verify");
    let profile = match state {
        AccountState::SignedIn(profile) => profile,
        other => panic!("expected SignedIn, got {other:?}"),
    };
    assert_eq!(profile.name, "Candidate");
    assert_eq!(profile.channel_id.as_deref(), Some("UCcandidatechannel"));

    let account = server
        .requests()
        .into_iter()
        .find(|request| request.path().starts_with("/youtubei/v1/account/account_menu"))
        .expect("account request");
    assert_eq!(account.header("cookie").map(|v| v.contains("candidate-secret")), Some(true));
    assert_eq!(account.header("cookie").map(|v| v.contains("main-secret")), Some(false));
    assert_eq!(account.header("x-goog-authuser"), Some("3"));
    assert_eq!(account.header("x-goog-pageid"), Some("BRAND_PAGE"));
    // The installed session and its headers were never touched.
    let still = client.session().expect("main session");
    assert_eq!(still.cookie_header(), main.cookie_header());
    assert_eq!(still.auth_user(), 0);
    assert!(still.page_id().is_none());
}

#[test]
fn verify_session_unknown_account_menu_shape_is_unconfirmed_not_rejected() {
    let handler = router(|request, _| {
        if request.path() == "/" {
            Reply::html(&fixture("synthetic", "bootstrap.html"))
        } else if request.path().starts_with("/youtubei/v1/account/account_menu") {
            Reply::json(
                r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"1"}]}]}}"#,
            )
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(Session::from_cookie_header("SAPISID=installed")));
    let candidate = Session::from_cookie_header("SAPISID=candidate");
    let state = block_on(client.verify_session(&candidate, &Cancellation::new())).expect("verify");
    match state {
        AccountState::SignedIn(profile) => {
            assert!(profile.channel_id.is_none());
            assert!(profile.handle.is_none());
            assert_eq!(profile.name, ytm_api::AccountProfile::MENU_UNREAD);
        }
        other => panic!("expected unconfirmed signed-in profile, got {other:?}"),
    }
}

#[test]
fn the_shell_read_by_the_check_serves_only_the_sign_in_it_passed() {
    let handler = router(|request, _| {
        if request.path() == "/" {
            Reply::html(&fixture("synthetic", "bootstrap.html"))
        } else if request.path().starts_with("/youtubei/v1/account/account_menu") {
            Reply::json(&fixture("synthetic", "account.json"))
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, None);
    let cancel = Cancellation::new();
    let shells = || server.requests().iter().filter(|request| request.path() == "/").count();
    let checked = Session::from_cookie_header("SAPISID=checked");

    block_on(client.verify_session(&checked, &cancel)).expect("verify");
    client.set_session(Some(checked.clone()));
    block_on(client.account(&cancel)).expect("account");
    assert_eq!(shells(), 1, "the installed sign-in reuses the checked shell");

    block_on(client.verify_session(&checked, &cancel)).expect("verify");
    client.set_session(Some(Session::from_cookie_header("SAPISID=other")));
    block_on(client.account(&cancel)).expect("account");
    assert_eq!(shells(), 3, "another sign-in reads its own shell");
}

#[test]
fn verify_session_maps_a_rejected_candidate_to_expired() {
    let handler = router(|request, _| {
        if request.path().starts_with("/youtubei/v1/account/account_menu") {
            Reply::status(401)
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(Session::from_cookie_header("SAPISID=installed")));
    let candidate = Session::from_cookie_header("SAPISID=rejected");
    let state = block_on(client.verify_session(&candidate, &Cancellation::new())).expect("verify");
    assert_eq!(state, AccountState::Expired);
    assert!(client.has_session());
}

#[test]
fn single_video_queue_loads_the_radio_playlist_the_page_loads_separately() {
    let server = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server, None);
    let cancel = Cancellation::new();

    let queue = block_on(client.queue(Some(LIVE_VIDEO_ID), None, None, &cancel)).expect("queue");
    let current = queue.current.expect("selected track");
    assert_eq!(current.video_id, LIVE_VIDEO_ID);
    let ids: Vec<&str> = queue.up_next.iter().map(|entry| entry.track.video_id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["1Pm112IW4bw", "4Hf_3b9_vi4", "yacSOSZ130g", "SZ_I0KZvezw", "hi_LZcMo47U"]
    );
    assert_eq!(queue.up_next[0].track.title, "Sleigh Ride");
    assert_eq!(
        queue.up_next[0].track.artists.first().map(|a| a.name.as_str()),
        Some("Mariah Carey")
    );
    assert_eq!(queue.continuation, Some(PageToken::new("SCRUBBED_RADIO_CONTINUATION")));
    assert_eq!(client.skipped_renderer_count(), 0, "automix preview is handled, not dropped");

    // The first `next` request only names the video; the recorded response's
    // automixPreviewVideoRenderer names RDAMVM<video>, and the client follows
    // it with a second `next` request exactly like the page does.
    let next_requests: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path() == "/youtubei/v1/next")
        .collect();
    assert_eq!(next_requests.len(), 2, "expected the initial next plus the radio follow-up");
    assert_eq!(next_requests[0].json_body()["videoId"], LIVE_VIDEO_ID);
    assert!(next_requests[0].json_body().get("playlistId").is_none());
    assert_eq!(next_requests[1].json_body()["videoId"], LIVE_VIDEO_ID);
    assert_eq!(next_requests[1].json_body()["playlistId"], "RDAMVMfRyhqobl0sk");
}

#[test]
fn charts_parse_shelves_in_rank_order_with_one_browse_request() {
    let server = TestServer::start(router(|request, _| {
        if request.path() == "/youtubei/v1/browse" {
            Reply::json(&fixture("synthetic", "charts.json"))
        } else {
            Reply::status(404)
        }
    }));
    let client = client_for(&server, None);
    let shelves = block_on(client.charts(&Cancellation::new())).expect("charts");
    assert_eq!(shelves.len(), 2, "shelf without video ids is filtered out");
    assert_eq!(shelves[0].title, "Top songs");
    assert_eq!(shelves[1].title, "Top music videos");
    let ranks: Vec<Vec<&str>> = shelves
        .iter()
        .map(|shelf| {
            shelf
                .items
                .iter()
                .map(|item| item.video_id.as_deref().expect("chart item video id"))
                .collect()
        })
        .collect();
    assert_eq!(
        ranks,
        vec![
            vec!["synth_chart_rank_01", "synth_chart_rank_02", "synth_chart_rank_03"],
            vec!["synth_chart_rank_04", "synth_chart_rank_05"],
        ]
    );

    assert_eq!(server.request_count(), 2, "one bootstrap GET and one charts browse POST");
    let browse: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path() == "/youtubei/v1/browse")
        .collect();
    assert_eq!(browse.len(), 1);
    assert_eq!(browse[0].json_body()["browseId"], "FEmusic_charts");
}

#[test]
fn related_follows_the_related_tab_with_exactly_two_requests() {
    let server = TestServer::start(router(|request, _| match request.path() {
        "/youtubei/v1/next" => Reply::json(&fixture("synthetic", "next_related.json")),
        "/youtubei/v1/browse" => Reply::json(&fixture("synthetic", "related.json")),
        _ => Reply::status(404),
    }));
    let client = client_for(&server, None);
    let items =
        block_on(client.related("synth_seed_video", &Cancellation::new())).expect("related");
    let ids: Vec<&str> =
        items.iter().map(|item| item.video_id.as_deref().expect("related video id")).collect();
    assert_eq!(ids, vec!["synth_related_01", "synth_related_02", "synth_related_03"]);
    assert!(ids.iter().all(|id| *id != "synth_seed_video"));
    assert_eq!(items[0].title, "Synthetic Related One");

    assert_eq!(server.request_count(), 3, "bootstrap GET, next POST and one related browse POST");
    let requests = server.requests();
    let next: Vec<_> =
        requests.iter().filter(|request| request.path() == "/youtubei/v1/next").collect();
    let browse: Vec<_> =
        requests.iter().filter(|request| request.path() == "/youtubei/v1/browse").collect();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].json_body()["videoId"], "synth_seed_video");
    assert_eq!(browse.len(), 1);
    assert_eq!(browse[0].json_body()["browseId"], "MPTRsynth_related_tab");
}

#[test]
fn unknown_chart_and_related_shapes_return_empty_without_parse_errors() {
    let server = TestServer::start(router(|request, _| {
        if request.path() == "/youtubei/v1/browse" { Reply::json("{}") } else { Reply::status(404) }
    }));
    let client = client_for(&server, None);
    let shelves = block_on(client.charts(&Cancellation::new())).expect("unknown charts shape");
    assert!(shelves.is_empty());
    assert_eq!(server.request_count(), 2);

    let server = TestServer::start(router(|request, _| {
        if request.path() == "/youtubei/v1/next" { Reply::json("{}") } else { Reply::status(404) }
    }));
    let client = client_for(&server, None);
    let items = block_on(client.related("synth_seed_video", &Cancellation::new()))
        .expect("unknown next shape");
    assert!(items.is_empty());
    assert_eq!(server.request_count(), 2, "no browse follow-up without a related tab");

    let server = TestServer::start(router(|request, _| match request.path() {
        "/youtubei/v1/next" => Reply::json(&fixture("synthetic", "next_related.json")),
        "/youtubei/v1/browse" => Reply::json("{}"),
        _ => Reply::status(404),
    }));
    let client = client_for(&server, None);
    let items = block_on(client.related("synth_seed_video", &Cancellation::new()))
        .expect("unknown related browse shape");
    assert!(items.is_empty());
    assert_eq!(server.request_count(), 3);
}

#[test]
fn chart_and_related_http_errors_stay_errors() {
    let server = TestServer::start(router(|request, _| {
        if request.path() == "/youtubei/v1/browse" {
            Reply::status(500)
        } else {
            Reply::status(404)
        }
    }));
    let mut config = fast_config(&server);
    config.max_read_attempts = 1;
    let client = InnerTubeClient::with_config(config, None, None);
    let error = block_on(client.charts(&Cancellation::new())).expect_err("charts 500");
    assert!(matches!(error, ApiError::Server { status: 500, .. }), "got {error:?}");
    assert_eq!(server.request_count(), 2, "no retry with max_read_attempts = 1");

    let server = TestServer::start(router(|request, _| {
        if request.path() == "/youtubei/v1/browse" {
            Reply::status(429)
        } else {
            Reply::status(404)
        }
    }));
    let client = client_for(&server, None);
    let error = block_on(client.charts(&Cancellation::new())).expect_err("charts 429");
    assert_eq!(error, ApiError::RateLimited { retry_after_secs: None });
    assert_eq!(server.request_count(), 2);

    let server = TestServer::start(router(|request, _| {
        if request.path() == "/youtubei/v1/next" { Reply::status(429) } else { Reply::status(404) }
    }));
    let client = client_for(&server, None);
    let error = block_on(client.related("synth_seed_video", &Cancellation::new()))
        .expect_err("related 429");
    assert_eq!(error, ApiError::RateLimited { retry_after_secs: None });
    assert_eq!(server.request_count(), 2, "failed next stops before the browse follow-up");

    let server = TestServer::start(router(|request, _| match request.path() {
        "/youtubei/v1/next" => Reply::json(&fixture("synthetic", "next_related.json")),
        "/youtubei/v1/browse" => Reply::status(500),
        _ => Reply::status(404),
    }));
    let mut config = fast_config(&server);
    config.max_read_attempts = 1;
    let client = InnerTubeClient::with_config(config, None, None);
    let error = block_on(client.related("synth_seed_video", &Cancellation::new()))
        .expect_err("related browse 500");
    assert!(matches!(error, ApiError::Server { status: 500, .. }), "got {error:?}");
    assert_eq!(server.request_count(), 3);
}

#[test]
fn a_single_attempt_request_is_not_retried() {
    let server = TestServer::start(router(|request, _| match request.path() {
        "/youtubei/v1/next" => Reply::status(500),
        _ => Reply::json(&fixture("synthetic", "next_related.json")),
    }));
    let client = InnerTubeClient::with_config(fast_config(&server), None, None);
    block_on(client.related("synth_seed_video", &Cancellation::single_attempt()))
        .expect_err("next 500");
    let posts = server.requests().iter().filter(|r| r.method == "POST").count();
    assert_eq!(posts, 1);
}

#[test]
fn a_block_answer_tells_the_stop_listener_and_reset_clears_the_back_off() {
    let server = TestServer::start(router(|request, _| match request.path() {
        "/youtubei/v1/browse" => Reply::status(429),
        _ => Reply::status(404),
    }));
    let client = client_for(&server, None);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = std::sync::Arc::clone(&seen);
    client.on_stop(std::sync::Arc::new(move |kind| listener.lock().unwrap().push(kind)));
    block_on(client.home(None, &Cancellation::new())).expect_err("429");
    assert_eq!(*seen.lock().unwrap(), [ytm_api::PlayStop::Block]);
    let sent = server.request_count();
    block_on(client.home(None, &Cancellation::new())).expect_err("backing off");
    assert_eq!(server.request_count(), sent);
    client.clear_cooldown();
    block_on(client.home(None, &Cancellation::new())).expect_err("429 again");
    assert!(server.request_count() > sent);
}

/// What the stop listener hears when a like (a write) or home (a read) is
/// answered with `status` and `body`.
fn stops_heard(write: bool, status: u16, body: &'static str) -> Vec<ytm_api::PlayStop> {
    let server = TestServer::start(router(move |request, _| {
        if request.method == "POST" {
            let mut reply = Reply::json(body);
            reply.status = status;
            reply
        } else {
            Reply::status(404)
        }
    }));
    let client = client_for(&server, Some(session()));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = std::sync::Arc::clone(&seen);
    client.on_stop(std::sync::Arc::new(move |kind| listener.lock().unwrap().push(kind)));
    let cancel = Cancellation::new();
    if write {
        let like = LikeTarget::track("v1");
        block_on(client.set_like(&like, LikeState::Liked, &cancel)).expect_err("refused");
        let posts = server.requests().iter().filter(|r| r.method == "POST").count();
        assert_eq!(posts, 1, "a write is never retried");
    } else {
        block_on(client.home(None, &cancel)).expect_err("refused");
    }
    seen.lock().unwrap().clone()
}

#[test]
fn a_plain_403_on_a_write_only_fails_that_action() {
    let body = r#"{"error":{"code":403,"message":"You may not edit this playlist."}}"#;
    assert_eq!(stops_heard(true, 403, body), []);
    assert_eq!(stops_heard(false, 403, body), [ytm_api::PlayStop::Block], "reads stay strict");
}

#[test]
fn a_worded_403_or_a_429_on_a_write_stops_everything() {
    use ytm_api::PlayStop::{AccountWarning, Block, BotCheck};
    let bot = r#"{"error":{"message":"Sign in to confirm you're not a bot"}}"#;
    let warning = r#"{"error":{"message":"Your account has been suspended"}}"#;
    let blocked = r#"{"error":{"message":"Request blocked"}}"#;
    assert_eq!(stops_heard(true, 403, bot), [BotCheck]);
    assert_eq!(stops_heard(true, 403, warning), [AccountWarning]);
    assert_eq!(stops_heard(true, 403, blocked), [Block]);
    assert_eq!(stops_heard(true, 429, "{}"), [Block]);
}

#[test]
fn signed_out_request_shape_has_context_visitor_and_no_credentials() {
    let server = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server, None);
    block_on(client.home(None, &Cancellation::new())).expect("home");

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "one bootstrap GET and one browse POST");
    let bootstrap = &requests[0];
    assert_eq!(bootstrap.method, "GET");
    assert_eq!(bootstrap.path(), "/");
    assert!(bootstrap.header("user-agent").is_some());
    assert!(bootstrap.header("cookie").is_none());
    assert!(bootstrap.header("authorization").is_none());

    let post = &requests[1];
    assert_eq!(post.method, "POST");
    assert_eq!(post.path(), "/youtubei/v1/browse");
    assert!(post.target.contains("key=SYNTHETIC_API_KEY_1234567890"));
    assert_eq!(post.header("content-type"), Some("application/json"));
    assert_eq!(post.header("x-youtube-client-name"), Some("67"));
    assert_eq!(post.header("x-youtube-client-version"), Some("1.20260101.00.00"));
    assert_eq!(post.header("x-goog-visitor-id"), Some("SYNTHETIC_VISITOR_DATA"));
    assert_eq!(post.header("origin"), Some(server.base_url().as_str()));
    assert!(post.header("accept-encoding").is_some_and(|v| v.contains("gzip")));
    assert!(post.header("cookie").is_none());
    assert!(post.header("authorization").is_none());
    let body = post.json_body();
    assert_eq!(body["browseId"], "FEmusic_home");
    assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
    assert_eq!(body["context"]["client"]["clientVersion"], "1.20260101.00.00");
    assert_eq!(body["context"]["client"]["visitorData"], "SYNTHETIC_VISITOR_DATA");
}

#[test]
fn signed_in_requests_derive_authorization_and_send_session_headers() {
    let home = logged_in_home_fixture();
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&home)
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    block_on(client.home(None, &Cancellation::new())).expect("home");

    let requests = server.requests();
    let post = requests.iter().find(|r| r.method == "POST").expect("browse post");
    let cookie = post.header("cookie").expect("cookie header");
    assert!(cookie.contains("SAPISID=sapisid-secret-value"));
    assert!(cookie.contains("LOGIN_INFO=login-info-value"));
    let auth = post.header("authorization").expect("authorization header");
    assert!(auth.starts_with("SAPISIDHASH "), "{auth}");
    assert!(auth.contains("SAPISID1PHASH "));
    assert!(auth.contains("SAPISID3PHASH "));
    assert_eq!(post.header("x-goog-authuser"), Some("2"));
    assert_eq!(post.header("x-goog-pageid"), Some("brand-page-id"));
    assert_eq!(post.header("x-goog-visitor-id"), Some("session-visitor-data"));
    assert_eq!(post.header("x-youtube-bootstrap-logged-in"), Some("true"));
    let body = post.json_body();
    assert_eq!(body["context"]["client"]["visitorData"], "session-visitor-data");
    assert!(client.has_session());
}

#[test]
fn cookie_rotation_updates_session_and_offers_it_through_the_callback() {
    let updates: Arc<Mutex<Vec<SessionUpdate>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&updates);
    let callback = Arc::new(move |update: SessionUpdate| {
        recorded.lock().unwrap().push(update);
    });
    let home = logged_in_home_fixture();
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&home)
                .with_header("Set-Cookie: SAPISID=rotated-secret-value; Domain=.youtube.com; Path=/; Secure; HttpOnly")
                .with_header("Set-Cookie: __Secure-1PSIDTS=rotated-psidts-value; Domain=.youtube.com; Path=/; Secure")
                .with_header("Set-Cookie: EVIL=should-not-stick; Domain=.google.com; Path=/")
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client =
        InnerTubeClient::with_config(fast_config(&server), Some(session()), Some(callback));
    block_on(client.home(None, &Cancellation::new())).expect("home");

    let current = client.session().expect("session still attached");
    assert!(current.cookie_header().contains("SAPISID=rotated-secret-value"));
    assert!(current.cookie_header().contains("__Secure-1PSIDTS=rotated-psidts-value"));
    assert!(!current.cookie_header().contains("EVIL="));
    let updates = updates.lock().unwrap();
    assert_eq!(updates.len(), 1);
    match &updates[0] {
        SessionUpdate::Rotated(session) => {
            assert!(session.cookie_header().contains("SAPISID=rotated-secret-value"));
            let debug = format!("{session:?}");
            assert!(!debug.contains("rotated-secret-value"));
            assert!(!debug.contains("rotated-psidts-value"));
        }
        other => panic!("expected Rotated, got {other:?}"),
    }
    drop(updates);

    block_on(client.home(None, &Cancellation::new())).expect("second home");
    let requests = server.requests();
    let posts: Vec<_> = requests.iter().filter(|r| r.method == "POST").collect();
    assert_eq!(posts.len(), 2);
    let second_cookie = posts[1].header("cookie").expect("second cookie");
    assert!(second_cookie.contains("SAPISID=rotated-secret-value"));
    assert!(second_cookie.contains("__Secure-1PSIDTS=rotated-psidts-value"));
}

#[test]
fn cookie_rotation_preserves_invalid_account_context_and_context_headers() {
    let updates: Arc<Mutex<Vec<SessionUpdate>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&updates);
    let callback = Arc::new(move |update: SessionUpdate| {
        recorded.lock().unwrap().push(update);
    });
    let home = logged_in_home_fixture();
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&home).with_header(
                "Set-Cookie: SAPISID=rotated-secret-value; Domain=.youtube.com; Path=/; Secure; HttpOnly",
            )
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let invalid = session().with_account_context_valid(false);
    let client = InnerTubeClient::with_config(fast_config(&server), Some(invalid), Some(callback));
    block_on(client.home(None, &Cancellation::new())).expect("home");
    let current = client.session().expect("session still attached");
    assert!(
        !current.account_context_valid(),
        "cookie rotation must not upgrade an invalid account context"
    );
    assert_eq!(current.auth_user(), 2);
    assert_eq!(current.page_id(), Some("brand-page-id"));
    let updates = updates.lock().unwrap();
    match updates.first() {
        Some(SessionUpdate::Rotated(session)) => {
            assert!(!session.account_context_valid());
            assert_eq!(session.auth_user(), 2);
            assert_eq!(session.page_id(), Some("brand-page-id"));
        }
        other => panic!("expected Rotated, got {other:?}"),
    }
}

#[test]
fn expired_session_maps_to_typed_error_and_clears_the_client_session() {
    let updates: Arc<Mutex<Vec<SessionUpdate>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&updates);
    let callback = Arc::new(move |update: SessionUpdate| {
        recorded.lock().unwrap().push(update);
    });
    let server = TestServer::start(fixture_router(|_, _| None));
    let client =
        InnerTubeClient::with_config(fast_config(&server), Some(session()), Some(callback));
    let cancel = Cancellation::new();

    // The recorded signed-out home says logged_in=0, which an authenticated read
    // must map to SessionExpired rather than showing an anonymous home.
    let error = block_on(client.home(None, &cancel)).expect_err("expired");
    assert_eq!(error, ApiError::SessionExpired);
    assert!(!client.has_session());
    let updates = updates.lock().unwrap();
    assert!(matches!(updates.as_slice(), [SessionUpdate::Expired]));
    drop(updates);

    // Library now reports NotSignedIn without making a request.
    let before = server.request_count();
    assert_eq!(
        block_on(client.library(LibrarySection::Songs, None, &cancel)),
        Err(ApiError::NotSignedIn)
    );
    assert_eq!(server.request_count(), before);

    // Signed-out home is still allowed.
    assert!(block_on(client.home(None, &cancel)).is_ok());

    // A 401 on a write also maps to SessionExpired and clears the session.
    let handler = router(|request, _| {
        if request.path().starts_with("/youtubei/v1/like/") {
            Reply::status(401)
        } else {
            Reply::json(&logged_in_home_fixture())
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    let error = block_on(client.set_like(&LikeTarget::track("v1"), LikeState::Liked, &cancel))
        .expect_err("401");
    assert_eq!(error, ApiError::SessionExpired);
    assert!(!client.has_session());
}

#[test]
fn a_rotated_session_echoed_back_by_the_app_does_not_hide_logged_out_or_401() {
    for status in ["logged_out", "unauthorized"] {
        let updates: Arc<Mutex<Vec<SessionUpdate>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&updates);
        let base = fixture("live", "home.json");
        let handler = router(move |request, _| {
            if request.path().starts_with("/youtubei/v1/browse") {
                let reply =
                    if status == "unauthorized" { Reply::status(401) } else { Reply::json(&base) };
                reply.with_header(
                    "Set-Cookie: SAPISID=rotated-secret; Domain=.youtube.com; Path=/; Secure",
                )
            } else {
                Reply::status(404)
            }
        });
        let server = TestServer::start(handler);
        let config = fast_config(&server);
        let initial = session();
        let client: Arc<InnerTubeClient> =
            Arc::new_cyclic(|weak: &std::sync::Weak<InnerTubeClient>| {
                let weak = weak.clone();
                let recorded = Arc::clone(&recorded);
                let callback = Arc::new(move |update: SessionUpdate| {
                    recorded.lock().unwrap().push(update.clone());
                    // Simulate the app's ClientSink echoing the merged rotated
                    // session back into the client (as it does after a rotation).
                    if let SessionUpdate::Rotated(session) = update
                        && let Some(client) = weak.upgrade()
                    {
                        client.set_session(Some(session));
                    }
                });
                InnerTubeClient::with_config(config, Some(initial), Some(callback))
            });
        let error = block_on(client.home(None, &Cancellation::new())).expect_err("expired");
        assert_eq!(error, ApiError::SessionExpired, "case {status}");
        assert!(!client.has_session(), "case {status}: session must be cleared");
        let updates = updates.lock().unwrap();
        assert!(
            updates.iter().any(|update| matches!(update, SessionUpdate::Expired)),
            "case {status}: expected an Expired update, got {updates:?}"
        );
    }
}

#[test]
fn redirects_never_send_cookies_to_another_origin() {
    let other = TestServer::start(fixture_router(|_, _| None));
    let other_url = format!("{}/steal", other.base_url());
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::status(302).with_header(format!("Location: {other_url}"))
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    let error = block_on(client.home(None, &Cancellation::new())).expect_err("redirect refused");
    assert!(matches!(error, ApiError::Network(_)), "got {error:?}");
    assert_eq!(other.request_count(), 0, "no request may follow a cross-origin redirect");
    // The refused target was not contacted at all; the peer server is also safe.
    assert!(server.requests().iter().any(|r| r.path() == "/youtubei/v1/browse"));

    // A same-origin redirect is followed and keeps the session credentials.
    let home = logged_in_home_fixture();
    let home_for_redirect = home.clone();
    let handler = router(move |request, _| {
        if request.path() == "/youtubei/v1/browse" {
            Reply::status(302).with_header("Location: /youtubei/v1/redirected")
        } else if request.path() == "/youtubei/v1/redirected" {
            Reply::json(&home_for_redirect)
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    assert!(block_on(client.home(None, &Cancellation::new())).is_ok());
    let requests = server.requests();
    let redirected =
        requests.iter().find(|r| r.path() == "/youtubei/v1/redirected").expect("redirect followed");
    assert_eq!(redirected.method, "GET");
    assert!(
        redirected.header("cookie").is_some_and(|c| c.contains("SAPISID=sapisid-secret-value"))
    );
    assert!(redirected.header("authorization").is_some_and(|a| a.starts_with("SAPISIDHASH ")));
}

#[test]
fn retries_idempotent_reads_but_never_retries_writes() {
    let browse_count = Arc::new(AtomicUsize::new(0));
    let browse_counter = Arc::clone(&browse_count);
    let home = logged_in_home_fixture();
    let home_for_browse = home.clone();
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            if browse_counter.fetch_add(1, Ordering::SeqCst) == 0 {
                Reply::status(503)
            } else {
                Reply::json(&home_for_browse)
            }
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, None);
    assert!(block_on(client.home(None, &Cancellation::new())).is_ok());
    assert_eq!(browse_count.load(Ordering::SeqCst), 2);

    let like_count = Arc::new(AtomicUsize::new(0));
    let like_counter = Arc::clone(&like_count);
    let home_for_like = home.clone();
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/like/") {
            like_counter.fetch_add(1, Ordering::SeqCst);
            Reply::status(503)
        } else {
            Reply::json(&home_for_like)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    let error =
        block_on(client.set_like(&LikeTarget::track("v1"), LikeState::Liked, &Cancellation::new()))
            .expect_err("503");
    assert!(matches!(error, ApiError::Server { status: 503, .. }), "got {error:?}");
    assert_eq!(like_count.load(Ordering::SeqCst), 1, "writes are attempted once");
}

#[test]
fn rate_limit_and_bot_check_return_typed_errors_and_back_off() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                Reply::status(429)
            } else {
                Reply::json(&fixture("live", "home.json"))
            }
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let mut config = fast_config(&server);
    config.rate_limit_backoff = Duration::from_millis(40);
    let client = InnerTubeClient::with_config(config, None, None);
    let cancel = Cancellation::new();
    let error = block_on(client.home(None, &cancel)).expect_err("429");
    assert_eq!(error, ApiError::RateLimited { retry_after_secs: None });
    assert_eq!(hits.load(Ordering::SeqCst), 1, "429 is not retried automatically");
    let error = block_on(client.home(None, &cancel)).expect_err("cooling down");
    assert!(matches!(error, ApiError::RateLimited { .. }));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "cooldown blocks the network");
    std::thread::sleep(Duration::from_millis(60));
    assert!(block_on(client.home(None, &cancel)).is_ok());
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Retry-After is surfaced as a typed value.
    let server = TestServer::start(router(|request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::status(429).with_header("Retry-After: 7")
        } else {
            Reply::status(404)
        }
    }));
    let client = client_for(&server, None);
    assert_eq!(
        block_on(client.home(None, &cancel)).expect_err("429"),
        ApiError::RateLimited { retry_after_secs: Some(7) }
    );

    // Bot check: typed 403 and no retry; after the configured back-off expires a
    // second call is attempted again (and succeeds here).
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                Reply {
                    status: 403,
                    body: b"unusual traffic from your network".to_vec(),
                    ..Reply::ok(Vec::new())
                }
            } else {
                Reply::json(&fixture("live", "home.json"))
            }
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let mut config = fast_config(&server);
    config.bot_check_backoff = Duration::from_millis(40);
    let client = InnerTubeClient::with_config(config, None, None);
    let error = block_on(client.home(None, &cancel)).expect_err("bot check");
    assert!(matches!(error, ApiError::Server { status: 403, .. }), "got {error:?}");
    let message = format!("{error}");
    assert!(message.contains("bot check"), "{message}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let error = block_on(client.home(None, &cancel)).expect_err("cooling down");
    assert!(matches!(error, ApiError::Server { status: 403, .. }));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    std::thread::sleep(Duration::from_millis(60));
    assert!(block_on(client.home(None, &cancel)).is_ok());
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[test]
fn timeout_truncation_malformed_and_oversized_inputs_are_typed_errors() {
    let server = TestServer::start(router(|request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&fixture("live", "home.json")).with_delay(Duration::from_millis(500))
        } else {
            Reply::status(404)
        }
    }));
    let mut config = fast_config(&server);
    config.timeout = Duration::from_millis(120);
    config.max_read_attempts = 1;
    let client = InnerTubeClient::with_config(config, None, None);
    let started = Instant::now();
    let error = block_on(client.home(None, &Cancellation::new())).expect_err("timeout");
    assert!(matches!(error, ApiError::Network(_)), "got {error:?}");
    assert!(started.elapsed() < Duration::from_secs(2));

    let server = TestServer::start(router(|request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&fixture("live", "home.json")).truncated(20)
        } else {
            Reply::status(404)
        }
    }));
    let mut config = fast_config(&server);
    config.max_read_attempts = 1;
    let client = InnerTubeClient::with_config(config, None, None);
    let error = block_on(client.home(None, &Cancellation::new())).expect_err("truncated");
    assert!(matches!(error, ApiError::Network(_) | ApiError::Parse(_)), "got {error:?}");

    let server = TestServer::start(router(|request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::ok("{not valid json")
        } else {
            Reply::status(404)
        }
    }));
    let client = client_for(&server, None);
    let error = block_on(client.home(None, &Cancellation::new())).expect_err("malformed");
    assert!(matches!(error, ApiError::Parse(_)), "got {error:?}");

    let server = TestServer::start(router(|request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&fixture("live", "home.json"))
        } else {
            Reply::status(404)
        }
    }));
    let mut config = fast_config(&server);
    config.max_body_bytes = 128;
    let client = InnerTubeClient::with_config(config, None, None);
    let error = block_on(client.home(None, &Cancellation::new())).expect_err("oversized");
    assert!(matches!(error, ApiError::Parse(_)), "got {error:?}");
}

#[test]
fn concurrent_identical_reads_share_one_request() {
    let server = TestServer::start(router(|request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&fixture("live", "home.json")).with_delay(Duration::from_millis(120))
        } else {
            Reply::status(404)
        }
    }));
    let client = Arc::new(client_for(&server, None));
    let mut threads = Vec::new();
    for _ in 0..2 {
        let client = Arc::clone(&client);
        threads.push(std::thread::spawn(move || {
            block_on(client.home(None, &Cancellation::new())).expect("home")
        }));
    }
    let first = threads.remove(0).join().unwrap();
    let second = threads.remove(0).join().unwrap();
    assert_eq!(first, second);
    let requests = server.requests();
    let posts: Vec<_> = requests.iter().filter(|r| r.method == "POST").collect();
    assert_eq!(posts.len(), 1, "two concurrent identical reads must share one POST");
    let gets = requests.iter().filter(|r| r.method == "GET").count();
    assert_eq!(gets, 1, "concurrent bootstrap is shared too");
}

#[test]
fn cancellation_drops_the_inflight_request_and_returns_promptly() {
    let server = TestServer::start(router(|request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&fixture("live", "home.json")).with_delay(Duration::from_secs(2))
        } else {
            Reply::status(404)
        }
    }));
    let client = client_for(&server, None);
    let cancel = Cancellation::new();
    let trigger = cancel.clone();
    // Cancel once the POST is really in flight. A fixed delay could fire during
    // the bootstrap GET on a loaded machine, and then no POST is ever sent.
    let (error, returned_after) = std::thread::scope(|scope| {
        let canceller = scope.spawn(|| {
            let in_flight = server.wait_for_requests(2, Duration::from_secs(30));
            let cancelled_at = Instant::now();
            trigger.cancel();
            assert!(in_flight, "the POST never reached the server");
            cancelled_at
        });
        let error = block_on(client.home(None, &cancel)).expect_err("cancelled");
        let returned = Instant::now();
        let cancelled_at = canceller.join().unwrap();
        (error, returned.saturating_duration_since(cancelled_at))
    });
    assert_eq!(error, ApiError::Cancelled);
    // Far below the server's 2 s delay: the reply was not waited for.
    assert!(returned_after < Duration::from_millis(700), "returned after {returned_after:?}");
    assert!(
        server.wait_for_disconnect(1, Duration::from_secs(2)),
        "server should see the socket close"
    );

    // A token cancelled before the request starts touches no network at all.
    let server3 = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server3, None);
    let cancel = Cancellation::new();
    cancel.cancel();
    assert_eq!(block_on(client.home(None, &cancel)), Err(ApiError::Cancelled));
    assert_eq!(server3.request_count(), 0);
}

#[test]
fn unknown_renderer_is_skipped_and_counted_without_losing_the_page() {
    let shelf = json!({
        "musicShelfRenderer": {
            "title": {"simpleText": "Songs"},
            "contents": [{
                "musicResponsiveListItemRenderer": {
                    "flexColumns": [
                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Known Track"}]}}},
                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Song"}, {"text": " • "}, {"text": "Known Artist"}]}}}
                    ],
                    "playlistItemData": {"videoId": "known1"}
                }
            }]
        }
    });
    let response = json!({
        "responseContext": {"serviceTrackingParams": [{"service": "GFEEDBACK", "params": [{"key": "logged_in", "value": "0"}]}]},
        "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
            {"newMysteryRenderer": {"whatever": true}},
            shelf
        ]}}}}]}}
    });
    let body = response.to_string();
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&body)
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, None);
    let home = block_on(client.home(None, &Cancellation::new())).expect("home");
    assert_eq!(home.shelves.len(), 1);
    assert_eq!(home.shelves[0].items[0].title, "Known Track");
    assert_eq!(client.skipped_renderer_count(), 1);
}

#[test]
fn continuations_send_tokens_and_parse_second_pages() {
    let handler = fixture_router(|request, body| {
        if request.path().starts_with("/youtubei/v1/browse")
            && body.get("continuation") == Some(&json!("SYNTH_HOME_CONT"))
        {
            Some(Reply::json(&fixture("synthetic", "home_continuation.json")))
        } else {
            None
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, None);
    let cancel = Cancellation::new();

    // Home continuation.
    let home =
        block_on(client.home(Some(PageToken::new("SYNTH_HOME_CONT")), &cancel)).expect("home page");
    assert_eq!(home.shelves.first().map(|s| s.title.as_str()), Some("More shelves"));
    assert_eq!(home.shelves[0].items[0].title, "More Album");

    // Search continuation.
    let search = block_on(client.search(
        "mariah",
        SearchFilter::Songs,
        Some(PageToken::new("SYNTH_SEARCH_CONT")),
        &cancel,
    ))
    .expect("search page");
    assert_eq!(search.query, "mariah");
    assert_eq!(search.filter, SearchFilter::Songs);
    assert!(
        search.shelves.iter().flat_map(|s| &s.items).any(|item| item.title == "Continuation Song")
    );

    // Playlist continuation.
    let playlist = block_on(client.playlist(
        LIVE_PLAYLIST_ID,
        Some(PageToken::new("SYNTH_PLAYLIST_CONT")),
        &cancel,
    ))
    .expect("playlist page");
    assert_eq!(playlist.tracks.len(), 2);
    assert_eq!(playlist.tracks[0].title, "Playlist Continuation One");
    assert_eq!(playlist.continuation, Some(PageToken::new("SYNTH_PLAYLIST_CONT_2")));

    // Queue continuation.
    let queue =
        block_on(client.queue(None, None, Some(PageToken::new("SYNTH_QUEUE_CONT")), &cancel))
            .expect("queue page");
    assert_eq!(queue.up_next.len(), 2);
    assert_eq!(queue.up_next[0].track.title, "Queue Continuation One");
    assert_eq!(queue.continuation, Some(PageToken::new("SYNTH_QUEUE_CONT_2")));

    // Library continuation needs a signed-in session.
    client.set_session(Some(session()));
    let library = block_on(client.library(
        LibrarySection::Songs,
        Some(PageToken::new("SYNTH_LIBRARY_CONTINUATION")),
        &cancel,
    ))
    .expect("library page");
    assert_eq!(library.tracks.len(), 2);

    let requests = server.requests();
    let browse_continuations: Vec<_> = requests
        .iter()
        .filter(|r| r.path() == "/youtubei/v1/browse")
        .filter_map(|r| {
            r.json_body().get("continuation").and_then(Value::as_str).map(str::to_owned)
        })
        .collect();
    assert!(browse_continuations.contains(&"SYNTH_HOME_CONT".to_owned()));
    assert!(browse_continuations.contains(&"SYNTH_PLAYLIST_CONT".to_owned()));
    assert!(browse_continuations.contains(&"SYNTH_LIBRARY_CONTINUATION".to_owned()));
    let search_cont = requests
        .iter()
        .find(|r| r.path() == "/youtubei/v1/search" && r.json_body().get("continuation").is_some())
        .expect("search continuation request");
    assert_eq!(search_cont.json_body()["continuation"], "SYNTH_SEARCH_CONT");
    let queue_cont = requests
        .iter()
        .find(|r| r.path() == "/youtubei/v1/next" && r.json_body().get("continuation").is_some())
        .expect("queue continuation request");
    assert_eq!(queue_cont.json_body()["continuation"], "SYNTH_QUEUE_CONT");
}

#[test]
fn signed_in_reads_and_account_parse_synthetic_shapes() {
    let server = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server, Some(session()));
    let cancel = Cancellation::new();

    let account = block_on(client.account(&cancel)).expect("account");
    match account {
        AccountState::SignedIn(profile) => {
            assert_eq!(profile.name, "Synthetic Listener");
            assert_eq!(profile.handle.as_deref(), Some("@synthetic"));
            assert_eq!(profile.channel_id.as_deref(), Some("UCsyntheticchannel"));
            assert!(profile.avatar.is_some());
            assert!(profile.is_premium);
        }
        other => panic!("expected signed in, got {other:?}"),
    }

    let songs =
        block_on(client.library(LibrarySection::Songs, None, &cancel)).expect("library songs");
    assert_eq!(songs.section, LibrarySection::Songs);
    assert_eq!(songs.tracks.len(), 2);
    assert_eq!(songs.tracks[0].video_id, "vid_lib_1");
    assert_eq!(songs.tracks[0].like, LikeState::Liked);
    assert!(songs.tracks[0].in_library);
    assert_eq!(songs.continuation, Some(PageToken::new("SYNTH_LIBRARY_CONTINUATION")));

    let albums =
        block_on(client.library(LibrarySection::Albums, None, &cancel)).expect("library albums");
    assert_eq!(albums.items.len(), 2);
    assert_eq!(albums.items[0].title, "Synthetic Album");
    assert_eq!(albums.items[0].browse_id.as_deref(), Some("MPREbsynthalbum"));

    let history = block_on(client.history(None, &cancel)).expect("history");
    assert_eq!(history.groups.len(), 2);
    assert_eq!(history.groups[0].title, "Today");
    assert_eq!(history.groups[1].title, "Yesterday");
    assert_eq!(history.groups[0].tracks[0].title, "History Song One");
    assert_eq!(history.continuation, Some(PageToken::new("SYNTH_HISTORY_CONTINUATION")));

    let requests = server.requests();
    assert!(
        requests
            .iter()
            .any(|r| r.json_body().get("browseId") == Some(&json!("FEmusic_liked_albums")))
    );
    assert!(
        requests.iter().any(|r| r.json_body().get("browseId") == Some(&json!("FEmusic_history")))
    );
}

#[test]
fn writes_send_expected_requests_and_parse_synthetic_replies() {
    let signed_in_album = fixture("live", "album.json")
        .replace(r#"{"key":"logged_in","value":"0"}"#, r#"{"key":"logged_in","value":"1"}"#);
    let server = TestServer::start(fixture_router(move |request, body| {
        if request.path().starts_with("/youtubei/v1/browse")
            && body.get("browseId") == Some(&json!(LIVE_ALBUM_ID))
        {
            Some(Reply::json(&signed_in_album))
        } else if request.path().starts_with("/youtubei/v1/next")
            && body.get("videoId") == Some(&json!("vid_track_lib"))
        {
            Some(Reply::json(&fixture("synthetic", "next_library_toggle.json")))
        } else {
            None
        }
    }));
    let client = client_for(&server, Some(session()));
    let cancel = Cancellation::new();

    // Likes: track/album/playlist and all three states.
    block_on(client.set_like(&LikeTarget::track("v-track"), LikeState::Liked, &cancel))
        .expect("like track");
    block_on(client.set_like(&LikeTarget::track("v-track"), LikeState::Disliked, &cancel))
        .expect("dislike track");
    block_on(client.set_like(&LikeTarget::track("v-track"), LikeState::Indifferent, &cancel))
        .expect("unlike track");
    block_on(client.set_like(&LikeTarget::playlist("PLplaylist"), LikeState::Liked, &cancel))
        .expect("like playlist");
    block_on(client.set_like(&LikeTarget::album(LIVE_ALBUM_ID), LikeState::Liked, &cancel))
        .expect("like album");

    let requests = server.requests();
    let like_calls: Vec<_> =
        requests.iter().filter(|r| r.path().starts_with("/youtubei/v1/like/")).collect();
    assert_eq!(like_calls.len(), 5);
    assert_eq!(like_calls[0].path(), "/youtubei/v1/like/like");
    assert_eq!(like_calls[0].json_body()["target"]["videoId"], "v-track");
    assert_eq!(like_calls[1].path(), "/youtubei/v1/like/dislike");
    assert_eq!(like_calls[2].path(), "/youtubei/v1/like/removelike");
    assert_eq!(like_calls[3].json_body()["target"]["playlistId"], "PLplaylist");
    // Album like first resolves the album's OLAK playlist id.
    let album_like = like_calls
        .iter()
        .find(|r| r.json_body()["target"]["playlistId"] == LIVE_ALBUM_PLAYLIST_ID)
        .expect("album like uses OLAK playlist id");
    assert_eq!(album_like.path(), "/youtubei/v1/like/like");

    // Add to playlist.
    block_on(client.add_to_playlist("PLplaylist", "v-track", &cancel)).expect("add to playlist");
    // Edit playlist variants.
    block_on(client.edit_playlist(
        "PLplaylist",
        PlaylistEdit::AddVideo { video_id: "v1".into(), dedupe: true },
        &cancel,
    ))
    .expect("add video");
    block_on(client.edit_playlist(
        "PLplaylist",
        PlaylistEdit::RemoveVideo { video_id: "v2".into(), set_video_id: Some("SET-v2".into()) },
        &cancel,
    ))
    .expect("remove video");
    block_on(client.edit_playlist(
        "PLplaylist",
        PlaylistEdit::MoveVideo {
            video_id: "v3".into(),
            before_video_id: Some("v4".into()),
            set_video_id: Some("SET-v3".into()),
            before_set_video_id: Some("SET-v4".into()),
        },
        &cancel,
    ))
    .expect("move video");
    block_on(client.edit_playlist(
        "PLplaylist",
        PlaylistEdit::UpdateDetails {
            title: Some("  New Title ".into()),
            description: Some("New description".into()),
            privacy: Some(PlaylistPrivacy::Unlisted),
        },
        &cancel,
    ))
    .expect("update details");
    // Validation happens before any network call.
    assert_eq!(
        block_on(client.edit_playlist(
            "PLplaylist",
            PlaylistEdit::UpdateDetails {
                title: Some("  ".into()),
                description: None,
                privacy: None
            },
            &cancel,
        )),
        Err(ApiError::InvalidArgument("playlist title is empty".to_owned()))
    );
    assert_eq!(
        block_on(client.edit_playlist(
            "PLplaylist",
            PlaylistEdit::MoveVideo {
                video_id: "v3".into(),
                before_video_id: Some("v3".into()),
                set_video_id: Some("SET-v3".into()),
                before_set_video_id: Some("SET-v3".into()),
            },
            &cancel,
        )),
        Err(ApiError::InvalidArgument("cannot move a track before itself".to_owned()))
    );

    // Delete playlist (shape only; unverified against the real service).
    block_on(client.delete_playlist(
        DeletePlaylistRequest::new("VLPLplaylist", ConfirmDelete::CONFIRM),
        &cancel,
    ))
    .expect("delete playlist");
    block_on(client.delete_playlist(
        DeletePlaylistRequest::new("PLplaylist", ConfirmDelete::CONFIRM),
        &cancel,
    ))
    .expect("delete playlist with VL prefix stripped");
    assert_eq!(
        block_on(
            client.delete_playlist(
                DeletePlaylistRequest::new("   ", ConfirmDelete::CONFIRM),
                &cancel
            )
        ),
        Err(ApiError::InvalidArgument("playlist id is empty".to_owned()))
    );

    // Create playlist.
    let mut request = CreatePlaylistRequest::new("  Road Trip  ");
    request.description = "Drive".into();
    request.privacy = PlaylistPrivacy::Public;
    request.video_ids = vec!["v1".into(), "v2".into()];
    let summary = block_on(client.create_playlist(request, &cancel)).expect("create playlist");
    assert_eq!(summary.id, "PLsynth_created");
    assert_eq!(summary.title, "Road Trip");
    assert_eq!(summary.privacy, PlaylistPrivacy::Public);
    assert_eq!(summary.track_count, 2);
    assert_eq!(
        block_on(client.create_playlist(CreatePlaylistRequest::new("   "), &cancel)),
        Err(ApiError::InvalidArgument("playlist title is empty".to_owned()))
    );

    // Library writes.
    block_on(client.set_library(
        &LibraryTarget::Artist { channel_id: "UCchannel".into() },
        true,
        &cancel,
    ))
    .expect("subscribe");
    block_on(client.set_library(
        &LibraryTarget::Artist { channel_id: "UCchannel".into() },
        false,
        &cancel,
    ))
    .expect("unsubscribe");
    block_on(client.set_library(
        &LibraryTarget::Track { video_id: "vid_track_lib".into() },
        true,
        &cancel,
    ))
    .expect("save track");
    block_on(client.set_library(
        &LibraryTarget::Album { browse_id: LIVE_ALBUM_ID.into() },
        true,
        &cancel,
    ))
    .expect("save album");
    block_on(client.set_library(
        &LibraryTarget::Playlist { playlist_id: "PLplaylist".into() },
        false,
        &cancel,
    ))
    .expect("remove playlist");

    let requests = server.requests();
    let delete_calls: Vec<_> =
        requests.iter().filter(|r| r.path() == "/youtubei/v1/playlist/delete").collect();
    assert_eq!(delete_calls.len(), 2, "two valid deletes; invalid id sent nothing");
    assert_eq!(delete_calls[0].json_body()["playlistId"], "PLplaylist");
    assert_eq!(delete_calls[1].json_body()["playlistId"], "PLplaylist");
    let edit_calls: Vec<_> =
        requests.iter().filter(|r| r.path() == "/youtubei/v1/browse/edit_playlist").collect();
    assert_eq!(edit_calls.len(), 5, "add_to_playlist + four edits");
    assert_eq!(edit_calls[0].json_body()["actions"][0]["action"], "ACTION_ADD_VIDEO");
    assert_eq!(edit_calls[0].json_body()["actions"][0]["addedVideoId"], "v-track");
    assert_eq!(
        edit_calls[1].json_body()["actions"][0]["dedupeOption"],
        "DEDUPE_OPTION_DROP_DUPLICATE"
    );
    assert_eq!(
        edit_calls[2].json_body()["actions"],
        json!([{
            "action": "ACTION_REMOVE_VIDEO",
            "setVideoId": "SET-v2",
            "removedVideoId": "v2"
        }])
    );
    assert_eq!(
        edit_calls[3].json_body()["actions"],
        json!([{
            "action": "ACTION_MOVE_VIDEO_BEFORE",
            "setVideoId": "SET-v3",
            "movedSetVideoIdSuccessor": "SET-v4"
        }])
    );
    let details = edit_calls[4].json_body();
    assert_eq!(details["actions"].as_array().unwrap().len(), 3);
    assert_eq!(details["actions"][0]["playlistName"], "New Title");
    assert_eq!(details["actions"][1]["playlistDescription"], "New description");
    assert_eq!(details["actions"][2]["playlistPrivacy"], "UNLISTED");

    let create_call =
        requests.iter().find(|r| r.path() == "/youtubei/v1/playlist/create").expect("create");
    assert_eq!(create_call.json_body()["title"], "Road Trip");
    assert_eq!(create_call.json_body()["privacyStatus"], "PUBLIC");
    assert_eq!(create_call.json_body()["videoIds"], json!(["v1", "v2"]));

    let subscribe = requests
        .iter()
        .find(|r| r.path() == "/youtubei/v1/subscription/subscribe")
        .expect("subscribe");
    assert_eq!(subscribe.json_body()["channelIds"], json!(["UCchannel"]));
    assert!(requests.iter().any(|r| r.path() == "/youtubei/v1/subscription/unsubscribe"));

    let feedback = requests.iter().find(|r| r.path() == "/youtubei/v1/feedback").expect("feedback");
    assert_eq!(feedback.json_body()["feedbackTokens"], json!(["SYNTH_TRACK_ADD_TOKEN"]));
    let album_save = requests
        .iter()
        .filter(|r| r.path() == "/youtubei/v1/like/like")
        .any(|r| r.json_body()["target"]["playlistId"] == LIVE_ALBUM_PLAYLIST_ID);
    assert!(album_save);
    assert!(requests.iter().any(|r| r.path() == "/youtubei/v1/like/removelike"
        && r.json_body()["target"]["playlistId"] == "PLplaylist"));
}

#[test]
fn library_track_remove_uses_the_remove_token_from_a_saved_menu() {
    let saved_toggle = fixture("synthetic", "next_library_toggle.json")
        .replace(r#""isToggled": false"#, r#""isToggled": true"#);
    let handler = router(move |request, _| {
        if request.path().starts_with("/youtubei/v1/next") {
            Reply::json(&saved_toggle)
        } else if request.path() == "/youtubei/v1/feedback" {
            Reply::json(&fixture("synthetic", "feedback_ok.json"))
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    block_on(client.set_library(
        &LibraryTarget::Track { video_id: "vid_track_lib".into() },
        false,
        &Cancellation::new(),
    ))
    .expect("remove track");
    let requests = server.requests();
    let feedback = requests.iter().find(|r| r.path() == "/youtubei/v1/feedback").expect("feedback");
    assert_eq!(feedback.json_body()["feedbackTokens"], json!(["SYNTH_TRACK_REMOVE_TOKEN"]));
}

#[test]
fn missing_session_prevents_account_only_reads_and_writes_without_network() {
    let server = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server, None);
    let cancel = Cancellation::new();
    assert_eq!(block_on(client.account(&cancel)).expect("account"), AccountState::SignedOut);
    for result in [
        block_on(client.library(LibrarySection::Songs, None, &cancel)).map(|_| ()),
        block_on(client.history(None, &cancel)).map(|_| ()),
        block_on(client.set_like(&LikeTarget::track("v1"), LikeState::Liked, &cancel)),
        block_on(client.add_to_playlist("PLx", "v1", &cancel)),
        block_on(client.edit_playlist(
            "PLx",
            PlaylistEdit::RemoveVideo {
                video_id: "v1".into(),
                set_video_id: Some("SET-v1".into()),
            },
            &cancel,
        )),
        block_on(client.set_library(
            &LibraryTarget::Playlist { playlist_id: "PLx".into() },
            true,
            &cancel,
        )),
    ] {
        assert_eq!(result, Err(ApiError::NotSignedIn));
    }
    assert_eq!(
        block_on(client.create_playlist(CreatePlaylistRequest::new("x"), &cancel)),
        Err(ApiError::NotSignedIn)
    );
    assert_eq!(
        block_on(
            client.delete_playlist(
                DeletePlaylistRequest::new("PLx", ConfirmDelete::CONFIRM),
                &cancel
            )
        ),
        Err(ApiError::NotSignedIn)
    );
    assert_eq!(server.request_count(), 0);
}

#[test]
fn client_construction_is_lazy_uses_gzip_and_reuses_the_pooled_connection() {
    let bootstrap = fixture("synthetic", "bootstrap.html");
    let handler: support::Handler = Arc::new(move |request: &support::RecordedRequest| {
        if request.method == "GET" && request.path() == "/" {
            return Reply::html(&bootstrap).keep_alive();
        }
        if request.path().starts_with("/youtubei/v1/browse") {
            Reply {
                status: 200,
                headers: vec![
                    "Content-Type: application/json".to_owned(),
                    "Content-Encoding: gzip".to_owned(),
                ],
                body: support::fixture_bytes("live", "home.json.gz"),
                delay: Duration::ZERO,
                truncate_after: None,
                keep_alive: true,
            }
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    // Construction must not contact the server or spawn a request.
    let client = client_for(&server, None);
    assert_eq!(server.request_count(), 0);
    let cancel = Cancellation::new();
    let home = block_on(client.home(None, &cancel)).expect("gzip home");
    assert!(!home.shelves.is_empty());
    let request = &server.requests()[1];
    assert!(request.header("accept-encoding").is_some_and(|v| v.contains("gzip")));
    // Second request should reuse the pooled connection (one TCP connection for
    // the bootstrap GET and both browse POSTs).
    block_on(client.home(None, &cancel)).expect("second home");
    assert_eq!(server.request_count(), 3);
    assert_eq!(server.connection_count(), 1, "one pooled client reuses its connection");
}

#[test]
fn a_stale_401_from_a_replaced_session_does_not_expire_the_new_session() {
    let updates: Arc<Mutex<Vec<SessionUpdate>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&updates);
    let callback = Arc::new(move |update: SessionUpdate| {
        recorded.lock().unwrap().push(update);
    });
    let handler = router(|request, _| {
        if request.method == "GET" && request.path() == "/" {
            Reply::html(&fixture("synthetic", "bootstrap.html"))
        } else if request.path().starts_with("/youtubei/v1/browse") {
            Reply::status(401).with_delay(Duration::from_millis(250))
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = Arc::new(InnerTubeClient::with_config(
        fast_config(&server),
        Some(Session::from_cookie_header("SAPISID=account-a")),
        Some(callback),
    ));
    let worker = {
        let client = Arc::clone(&client);
        std::thread::spawn(move || block_on(client.home(None, &Cancellation::new())))
    };
    assert!(server.wait_for_requests(2, Duration::from_secs(2)), "request did not start");
    client.set_session(Some(Session::from_cookie_header("SAPISID=account-b")));
    let result = worker.join().unwrap();
    assert_eq!(result, Err(ApiError::Cancelled), "stale 401 must not expire account B");
    assert!(client.has_session());
    assert_eq!(client.session().unwrap().cookie_header(), "SAPISID=account-b");
    assert!(updates.lock().unwrap().is_empty(), "no Expired update for the new session");
}

#[test]
fn a_stale_set_cookie_from_a_replaced_session_is_not_merged_into_the_new_session() {
    let updates: Arc<Mutex<Vec<SessionUpdate>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&updates);
    let callback = Arc::new(move |update: SessionUpdate| {
        recorded.lock().unwrap().push(update);
    });
    let home = logged_in_home_fixture();
    let handler = router(move |request, _| {
        if request.method == "GET" && request.path() == "/" {
            Reply::html(&fixture("synthetic", "bootstrap.html"))
        } else if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&home)
                .with_header(
                    "Set-Cookie: SAPISID=account-a-rotated; Domain=.youtube.com; Path=/; Secure",
                )
                .with_header(
                    "Set-Cookie: __Secure-1PSIDTS=a-only; Domain=.youtube.com; Path=/; Secure",
                )
                .with_delay(Duration::from_millis(250))
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = Arc::new(InnerTubeClient::with_config(
        fast_config(&server),
        Some(Session::from_cookie_header("SAPISID=account-a")),
        Some(callback),
    ));
    let worker = {
        let client = Arc::clone(&client);
        std::thread::spawn(move || block_on(client.home(None, &Cancellation::new())))
    };
    assert!(server.wait_for_requests(2, Duration::from_secs(2)), "request did not start");
    client.set_session(Some(Session::from_cookie_header("SAPISID=account-b")));
    let result = worker.join().unwrap();
    assert!(result.is_ok(), "the response itself parsed: {result:?}");
    let current = client.session().expect("session B still attached");
    assert_eq!(current.cookie_header(), "SAPISID=account-b");
    assert!(!current.cookie_header().contains("account-a"));
    assert!(!current.cookie_header().contains("a-only"));
    assert!(updates.lock().unwrap().is_empty(), "no Rotated update for account B");
}

#[test]
fn a_signed_out_response_in_flight_cannot_rotate_a_newly_signed_in_session() {
    let updates: Arc<Mutex<Vec<SessionUpdate>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&updates);
    let callback = Arc::new(move |update: SessionUpdate| {
        recorded.lock().unwrap().push(update);
    });
    let home = fixture("live", "home.json");
    let handler = router(move |request, _| {
        if request.method == "GET" && request.path() == "/" {
            Reply::html(&fixture("synthetic", "bootstrap.html"))
        } else if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&home)
                .with_header(
                    "Set-Cookie: VISITOR_INFO1_LIVE=old-visitor; Domain=.youtube.com; Path=/",
                )
                .with_delay(Duration::from_millis(250))
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = Arc::new(InnerTubeClient::with_config(fast_config(&server), None, Some(callback)));
    let worker = {
        let client = Arc::clone(&client);
        std::thread::spawn(move || block_on(client.home(None, &Cancellation::new())))
    };
    assert!(server.wait_for_requests(2, Duration::from_secs(2)), "request did not start");
    client.set_session(Some(Session::from_cookie_header("SAPISID=account-b")));
    let result = worker.join().unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(client.session().unwrap().cookie_header(), "SAPISID=account-b");
    assert!(updates.lock().unwrap().is_empty());
}

#[test]
fn changing_or_clearing_the_session_drops_the_cached_bootstrap_visitor_data() {
    let gets = Arc::new(AtomicUsize::new(0));
    let gets_for_handler = Arc::clone(&gets);
    let home = logged_in_home_fixture();
    let handler: support::Handler = Arc::new(move |request: &support::RecordedRequest| {
        if request.method == "GET" && request.path() == "/" {
            let n = gets_for_handler.fetch_add(1, Ordering::SeqCst);
            let visitor = if n == 0 { "ACCOUNT_A_VISITOR" } else { "ANON_VISITOR" };
            Reply::html(&format!(
                "<html><script>ytcfg.set({{\"INNERTUBE_API_KEY\":\"SYNTHETIC_API_KEY_1234567890\",\"INNERTUBE_CLIENT_VERSION\":\"1.20260101.00.00\",\"VISITOR_DATA\":\"{visitor}\"}});</script></html>"
            ))
        } else if request.path().starts_with("/youtubei/v1/browse") {
            Reply::json(&home)
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(Session::from_cookie_header("SAPISID=account-a")));
    let cancel = Cancellation::new();
    block_on(client.home(None, &cancel)).expect("first home");
    let first_post = server.requests().into_iter().find(|r| r.method == "POST").unwrap();
    assert_eq!(first_post.json_body()["context"]["client"]["visitorData"], "ACCOUNT_A_VISITOR");
    assert_eq!(first_post.header("x-goog-visitor-id"), Some("ACCOUNT_A_VISITOR"));

    client.clear_session();
    block_on(client.home(None, &cancel)).expect("signed-out home");
    let requests = server.requests();
    let posts: Vec<_> = requests.iter().filter(|r| r.method == "POST").collect();
    assert_eq!(posts.len(), 2);
    assert_eq!(
        posts[1].json_body()["context"]["client"]["visitorData"],
        "ANON_VISITOR",
        "the signed-in visitorData must not survive sign-out"
    );
    assert_eq!(posts[1].header("x-goog-visitor-id"), Some("ANON_VISITOR"));
    assert_eq!(
        requests.iter().filter(|r| r.method == "GET" && r.path() == "/").count(),
        2,
        "sign-out must invalidate the cached shell bootstrap"
    );
}

#[test]
fn report_play_asks_player_with_session_then_calls_tracking_url_once_with_fresh_cpn() {
    let handler = router(|request, body| {
        if request.method == "POST" && request.path() == "/youtubei/v1/player" {
            assert_eq!(body["videoId"], json!("vid_report_1"));
            let host = request.header("host").expect("host");
            Reply::json(
                &json!({
                    "responseContext": {
                        "serviceTrackingParams": [{"params": [{"key": "logged_in", "value": "1"}]}]
                    },
                    "playbackTracking": {
                        "videostatsPlaybackUrl": {
                            "baseUrl": format!(
                                "http://{host}/api/stats/playback?docid=vid_report_1&ver=1&c=OLD&cpn=oldcpn&other=keep"
                            )
                        }
                    }
                })
                .to_string(),
            )
        } else if request.method == "GET" && request.path() == "/api/stats/playback" {
            Reply::ok("")
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    let cancel = Cancellation::new();
    assert_eq!(block_on(client.report_play("vid_report_1", &cancel)), PlayReport::Reported);
    assert_eq!(block_on(client.report_play("vid_report_1", &cancel)), PlayReport::Reported);

    let requests = server.requests();
    let players: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path() == "/youtubei/v1/player")
        .collect();
    assert_eq!(players.len(), 2);
    assert_eq!(players[0].json_body()["videoId"], "vid_report_1");
    assert_eq!(players[0].header("x-youtube-client-name"), Some("67"));
    assert!(players[0].header("x-youtube-client-version").is_some());
    assert!(players[0].header("origin").is_some_and(|v| v.contains("127.0.0.1")));
    assert!(
        players[0].header("cookie").is_some_and(|c| c.contains("SAPISID=sapisid-secret-value"))
    );
    assert!(players[0].header("authorization").is_some_and(|a| a.starts_with("SAPISIDHASH ")));

    let stats: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "GET" && r.path() == "/api/stats/playback")
        .collect();
    assert_eq!(stats.len(), 2);
    let query =
        |target: &str| target.split_once('?').map(|(_, q)| q.to_owned()).unwrap_or_default();
    let first = query(&stats[0].target);
    let second = query(&stats[1].target);
    for q in [&first, &second] {
        assert!(q.contains("docid=vid_report_1"), "{q}");
        assert!(q.contains("other=keep"), "{q}");
        assert!(q.contains("ver=2"), "{q}");
        assert!(q.contains("c=WEB_REMIX"), "{q}");
        assert!(!q.contains("ver=1"), "{q}");
        assert!(!q.contains("c=OLD"), "{q}");
        assert!(!q.contains("oldcpn"), "{q}");
    }
    let cpn_of = |q: &str| {
        q.split('&').find_map(|pair| pair.strip_prefix("cpn=")).unwrap_or_default().to_owned()
    };
    let cpn1 = cpn_of(&first);
    let cpn2 = cpn_of(&second);
    assert_eq!(cpn1.len(), 16);
    assert_eq!(cpn2.len(), 16);
    assert_ne!(cpn1, cpn2, "each report must use a fresh cpn");
    assert!(cpn1.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'), "{cpn1}");
    assert_eq!(stats[0].header("cookie"), players[0].header("cookie"));
    assert!(stats[0].header("authorization").is_some_and(|a| a.starts_with("SAPISIDHASH ")));
    assert_eq!(stats[0].header("x-youtube-client-name"), Some("67"));
}

#[test]
fn report_play_rejects_a_tracking_url_on_another_host_without_contacting_it() {
    let other = TestServer::start(fixture_router(|_, _| None));
    let other_base = other.base_url();
    let handler = router(move |request, _| {
        if request.method == "POST" && request.path() == "/youtubei/v1/player" {
            Reply::json(
                &json!({
                    "responseContext": {
                        "serviceTrackingParams": [{"params": [{"key": "logged_in", "value": "1"}]}]
                    },
                    "playbackTracking": {
                        "videostatsPlaybackUrl": {
                            "baseUrl": format!("{other_base}/steal?docid=x")
                        }
                    }
                })
                .to_string(),
            )
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    assert_eq!(block_on(client.report_play("vid", &Cancellation::new())), PlayReport::Failed);
    assert_eq!(other.request_count(), 0, "no request may go to another origin");
    assert!(server.requests().iter().all(|r| r.path() != "/steal"));
}

#[test]
fn report_play_missing_tracking_url_is_not_offered_and_signed_out_makes_no_request() {
    let server = TestServer::start(router(|request, _| {
        if request.method == "POST" && request.path() == "/youtubei/v1/player" {
            Reply::json(
                r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"1"}]}]},"playbackTracking":{}}"#,
            )
        } else {
            Reply::status(404)
        }
    }));
    let client = client_for(&server, Some(session()));
    assert_eq!(block_on(client.report_play("vid", &Cancellation::new())), PlayReport::NotOffered);
    assert!(
        server.requests().iter().all(|r| !(r.method == "GET" && r.path() != "/")),
        "no tracking request may be sent when no URL was offered"
    );

    let signed_out_server = TestServer::start(fixture_router(|_, _| None));
    let signed_out = client_for(&signed_out_server, None);
    assert_eq!(
        block_on(signed_out.report_play("vid", &Cancellation::new())),
        PlayReport::SignedOut
    );
    assert_eq!(signed_out_server.request_count(), 0);
}

fn report_case(
    player_status: u16,
    player_body: &str,
    stats_status: u16,
    stats_body: &str,
) -> (PlayReport, Vec<support::RecordedRequest>, bool) {
    let player_body = player_body.to_owned();
    let stats_body = stats_body.to_owned();
    let handler = router(move |request, _| {
        if request.method == "POST" && request.path() == "/youtubei/v1/player" {
            let host = request.header("host").unwrap_or_default();
            let body = player_body
                .replace("{BASE}", &format!("http://{host}/api/stats/playback?docid=vid"));
            let mut reply = Reply::ok(body);
            reply.status = player_status;
            reply
        } else if request.method == "GET" && request.path() == "/api/stats/playback" {
            let mut reply = Reply::ok(stats_body.clone());
            reply.status = stats_status;
            reply
        } else {
            Reply::status(404)
        }
    });
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    let result = block_on(client.report_play("vid", &Cancellation::new()));
    let has_session = client.has_session();
    (result, server.requests(), has_session)
}

#[test]
fn report_play_maps_each_stop_answer_and_failure() {
    let ok_player = r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"1"}]}]},"playbackTracking":{"videostatsPlaybackUrl":{"baseUrl":"{BASE}"}}}"#;
    let cases: &[(&str, u16, &str, u16, &str, PlayReport, usize)] = &[
        (
            "player bot check",
            403,
            "Sign in to confirm you're not a bot",
            200,
            "",
            PlayReport::Stopped(PlayStop::BotCheck),
            0,
        ),
        (
            "player account warning",
            200,
            r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"1"}]}]},"alerts":[{"text":"Your account has a warning"}],"playbackTracking":{"videostatsPlaybackUrl":{"baseUrl":"{BASE}"}}}"#,
            200,
            "",
            PlayReport::Stopped(PlayStop::AccountWarning),
            0,
        ),
        (
            "player playability bot check",
            200,
            r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"1"}]}]},"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you're not a bot"}}"#,
            200,
            "",
            PlayReport::Stopped(PlayStop::BotCheck),
            0,
        ),
        (
            "player signed out",
            200,
            r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"0"}]}]}}"#,
            200,
            "",
            PlayReport::SignedOut,
            0,
        ),
        (
            "stats bot check",
            200,
            ok_player,
            403,
            "unusual traffic from your network",
            PlayReport::Stopped(PlayStop::BotCheck),
            1,
        ),
        (
            "stats account warning",
            200,
            ok_player,
            403,
            "Your account is suspended",
            PlayReport::Stopped(PlayStop::AccountWarning),
            1,
        ),
        ("stats block", 200, ok_player, 403, "forbidden", PlayReport::Stopped(PlayStop::Block), 1),
        ("stats rate limit", 200, ok_player, 429, "", PlayReport::Stopped(PlayStop::Block), 1),
        ("stats unauthorized", 200, ok_player, 401, "", PlayReport::SignedOut, 1),
        ("stats failure", 200, ok_player, 500, "", PlayReport::Failed, 1),
        ("player failure", 500, "", 200, "", PlayReport::Failed, 0),
        (
            "player missing tracking",
            200,
            r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"1"}]}]},"playbackTracking":{}}"#,
            200,
            "",
            PlayReport::NotOffered,
            0,
        ),
    ];
    for (name, player_status, player_body, stats_status, stats_body, expected, stats_calls) in cases
    {
        let (result, requests, has_session) =
            report_case(*player_status, player_body, *stats_status, stats_body);
        assert_eq!(result, *expected, "case {name}");
        let stats = requests
            .iter()
            .filter(|r| r.method == "GET" && r.path() == "/api/stats/playback")
            .count();
        assert_eq!(stats, *stats_calls, "case {name}");
        if *name == "player signed out" || *name == "stats unauthorized" {
            assert!(!has_session, "case {name}: a rejected session must be cleared");
        }
    }
    let debug = format!("{:?}", PlayReport::Failed);
    assert!(!debug.contains("http"));
    assert!(!debug.contains("SAPISID"));
}

#[test]
fn a_stopped_client_sends_nothing_until_resumed() {
    let server = TestServer::start(router(|_, _| Reply::json("{}")));
    let client = client_for(&server, Some(session()));
    let cancel = Cancellation::new();
    client.stop_requests();
    let like = LikeTarget::track("v1");

    let send_all = || {
        let read = block_on(client.home(None, &cancel)).expect_err("read");
        assert!(read.is_stopped(), "{read}");
        let write = block_on(client.set_like(&like, LikeState::Liked, &cancel)).expect_err("write");
        assert!(write.is_stopped(), "{write}");
        let _ = block_on(client.report_play("v1", &cancel));
        let probe = block_on(client.verify_session(&session(), &cancel)).expect_err("probe");
        assert!(probe.is_stopped(), "{probe}");
    };
    send_all();
    // A back-off ending (or forgotten) and a new sign-in lift nothing.
    client.clear_cooldown();
    client.set_session(Some(session()));
    send_all();
    assert_eq!(server.request_count(), 0, "not even the setup page");

    client.resume_requests();
    let _ = block_on(client.home(None, &cancel));
    assert!(server.request_count() > 0);
}

#[test]
fn playlist_rows_keep_their_set_video_ids_on_pages_and_continuations() {
    let server = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server, None);
    let cancel = Cancellation::new();

    let page = block_on(client.playlist(LIVE_PLAYLIST_ID, None, &cancel)).expect("playlist");
    assert_eq!(page.tracks.len(), 5);
    assert_eq!(page.tracks[0].set_video_id.as_deref(), Some("56B44F6D10557CC6"));
    assert_eq!(page.tracks[1].set_video_id.as_deref(), Some("289F4A46DF0A30D2"));
    assert!(!page.editable, "a mix / public playlist must not be editable");

    let next = block_on(client.playlist(
        LIVE_PLAYLIST_ID,
        Some(PageToken::new("SYNTH_PLAYLIST_CONT")),
        &cancel,
    ))
    .expect("playlist continuation");
    assert_eq!(next.tracks.len(), 2);
    assert_eq!(next.tracks[0].set_video_id.as_deref(), Some("SET_PL_CONT_1"));
    assert_eq!(next.tracks[1].set_video_id.as_deref(), Some("SET_PL_CONT_2"));
}

#[test]
fn remove_playlist_video_uses_action_remove_video_with_the_chosen_set_video_id() {
    let server = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server, Some(session()));
    let cancel = Cancellation::new();

    block_on(client.edit_playlist(
        "VLPLplaylist",
        PlaylistEdit::RemoveVideo {
            video_id: "same-song".into(),
            set_video_id: Some("SET-SECOND-COPY".into()),
        },
        &cancel,
    ))
    .expect("remove duplicate entry");

    let calls: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path() == "/youtubei/v1/browse/edit_playlist")
        .collect();
    assert_eq!(calls.len(), 1, "one edit request per user action");
    let body = calls[0].json_body();
    assert_eq!(body["playlistId"], "PLplaylist");
    assert_eq!(
        body["actions"],
        json!([{
            "action": "ACTION_REMOVE_VIDEO",
            "setVideoId": "SET-SECOND-COPY",
            "removedVideoId": "same-song"
        }])
    );
}

#[test]
fn playlist_edit_requires_a_set_video_id_before_any_network_call() {
    let server = TestServer::start(fixture_router(|_, _| None));
    let client = client_for(&server, Some(session()));
    let cancel = Cancellation::new();

    for edit in [
        PlaylistEdit::RemoveVideo { video_id: "v1".into(), set_video_id: None },
        PlaylistEdit::RemoveVideo { video_id: "v1".into(), set_video_id: Some("   ".into()) },
        PlaylistEdit::MoveVideo {
            video_id: "v1".into(),
            before_video_id: None,
            set_video_id: None,
            before_set_video_id: None,
        },
        PlaylistEdit::MoveVideo {
            video_id: "v1".into(),
            before_video_id: Some("v2".into()),
            set_video_id: Some("SET-v1".into()),
            before_set_video_id: None,
        },
    ] {
        let error = block_on(client.edit_playlist("PLplaylist", edit, &cancel)).unwrap_err();
        assert!(matches!(error, ApiError::InvalidArgument(_)), "{error:?}");
    }
    assert_eq!(server.request_count(), 0, "no request without a set id");
}

#[test]
fn playlist_edit_status_other_than_status_succeeded_is_a_failure() {
    let replies = Arc::new(Mutex::new(std::collections::VecDeque::from([
        r#"{"status":"STATUS_FAILED"}"#,
        r#"{"status":"STATUS_PARTIAL_SUCCEEDED"}"#,
        "{}",
    ])));
    let handler = {
        let replies = Arc::clone(&replies);
        router(move |request, _| {
            if request.path() == "/youtubei/v1/browse/edit_playlist" {
                let body = replies.lock().unwrap().pop_front().unwrap_or("{}");
                Reply::json(body)
            } else {
                Reply::status(404)
            }
        })
    };
    let server = TestServer::start(handler);
    let client = client_for(&server, Some(session()));
    let cancel = Cancellation::new();
    for index in 0..3 {
        let error = block_on(client.edit_playlist(
            "PLplaylist",
            PlaylistEdit::RemoveVideo {
                video_id: format!("v{index}"),
                set_video_id: Some(format!("SET-{index}")),
            },
            &cancel,
        ))
        .unwrap_err();
        assert!(
            matches!(error, ApiError::Server { status: 400, .. }),
            "reply {index} must fail, got {error:?}"
        );
    }
    let edit_requests = server
        .requests()
        .into_iter()
        .filter(|request| request.path() == "/youtubei/v1/browse/edit_playlist")
        .count();
    assert_eq!(edit_requests, 3, "each user action sends one edit request, no retry");
}
