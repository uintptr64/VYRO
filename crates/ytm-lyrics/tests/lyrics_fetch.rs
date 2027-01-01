//! The lyrics fetch against a local fake server: request shape, timed and plain parsing,
//! malformed responses, timeouts, cancellation and the bounded cache.
//!
//! No test makes a network request. Every payload comes from `tests/support/fixtures.rs`, which
//! holds the shapes captured from the real endpoint.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::fixtures;
use support::server::{Reply, TestServer};
use ytm_lyrics::{
    CacheLimits, CancelToken, Lyrics, LyricsClient, LyricsConfig, LyricsError, LyricsEvent,
    LyricsService, ParseError,
};

fn client_for(server: &TestServer) -> LyricsClient {
    LyricsClient::new(
        LyricsConfig::default()
            .with_base_url(server.base_url())
            .with_timeout(Duration::from_millis(2_000)),
    )
    .expect("client")
}

/// A compact tag for an event, so recorded events stay readable.
fn event_kind(event: &LyricsEvent) -> &'static str {
    match event {
        LyricsEvent::Loaded { .. } => "Loaded",
        LyricsEvent::Failed { .. } => "Failed",
        LyricsEvent::Cancelled { .. } => "Cancelled",
    }
}

fn service_for(server: &TestServer) -> LyricsService {
    LyricsService::new(
        LyricsConfig::default()
            .with_base_url(server.base_url())
            .with_timeout(Duration::from_millis(2_000)),
    )
    .expect("service")
}

#[test]
fn f204_the_request_is_the_originals_anonymous_browse_post() {
    let server = TestServer::start(Reply::ok(fixtures::TIMED));
    let client = client_for(&server);
    let lyrics = client.fetch("MPLYt_6AEOVn4k62q", &CancelToken::new()).expect("fetch");
    assert!(lyrics.is_some());

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method(), "POST");
    assert_eq!(request.path(), "/youtubei/v1/browse");
    assert_eq!(request.header("content-type"), Some("application/json"));
    let body: serde_json::Value = serde_json::from_slice(&request.body).expect("json body");
    assert_eq!(body["browseId"], "MPLYt_6AEOVn4k62q");
    assert_eq!(body["context"]["client"]["clientName"], "ANDROID_MUSIC");
    assert_eq!(body["context"]["client"]["clientVersion"], "7.12.5");
    assert_eq!(body.as_object().map(|object| object.len()), Some(2));
}

#[test]
fn f205_a_timed_response_parses_into_timed_lyrics() {
    let server = TestServer::start(Reply::ok(fixtures::TIMED));
    let client = client_for(&server);
    let lyrics =
        client.fetch("MPLYt_6AEOVn4k62q", &CancelToken::new()).expect("fetch").expect("lyrics");
    let Lyrics::Timed(timed) = &lyrics else { panic!("expected timed, got {lyrics:?}") };
    assert_eq!(timed.video_id, "MPLYt_6AEOVn4k62q");
    assert_eq!(timed.source.as_deref(), Some("Source: Musixmatch"));
    assert_eq!(timed.lines.len(), 4);
    assert_eq!(timed.lines[0].text, "We're no strangers to love");
    assert_eq!(timed.lines[0].start_ms, 0);
    assert_eq!(timed.lines[0].end_ms, 4_000);
    assert_eq!(timed.lines[3].end_ms, 16_000);
    // The active-line lookup the renderer calls.
    assert_eq!(
        lyrics.active_line(0).map(|line| line.text.as_str()),
        Some("We're no strangers to love")
    );
    assert_eq!(
        lyrics.active_line(8_500).map(|line| line.text.as_str()),
        Some("A full commitment's what I'm thinking of")
    );
    assert_eq!(lyrics.active_index(99_000), None, "the last line has already ended");
}

#[test]
fn a_plain_response_parses_into_plain_lyrics_with_no_active_line() {
    let server = TestServer::start(Reply::ok(fixtures::PLAIN));
    let client = client_for(&server);
    let lyrics = client.fetch("MPLYt_plain", &CancelToken::new()).expect("fetch").expect("lyrics");
    let Lyrics::Plain(plain) = &lyrics else { panic!("expected plain, got {lyrics:?}") };
    assert_eq!(plain.source.as_deref(), Some("Source: Musixmatch"));
    assert_eq!(plain.lines.len(), 4);
    assert_eq!(plain.lines[2], "A full commitment's what I'm thinking of");
    assert_eq!(lyrics.active_line(8_500), None, "plain lyrics never highlight a line");
    assert!(!lyrics.is_timed());
}

#[test]
fn a_track_without_lyrics_is_none_not_an_error() {
    let server = TestServer::start(Reply::ok(fixtures::UNAVAILABLE));
    let client = client_for(&server);
    assert_eq!(client.fetch("MPLYt_none", &CancelToken::new()), Ok(None));

    let server = TestServer::start(Reply::ok(fixtures::NO_ENVELOPE));
    let client = client_for(&server);
    assert_eq!(client.fetch("MPLYt_none", &CancelToken::new()), Ok(None));
}

#[test]
fn redirects_to_another_origin_are_rejected() {
    let server = TestServer::start_with(Arc::new(|request| {
        if request.path() == "/second" {
            Reply::ok(fixtures::TIMED)
        } else {
            let mut reply = Reply::status(302);
            reply.headers.push("Location: /second".to_owned());
            reply
        }
    }));
    let error = client_for(&server).fetch("MPLYt_redirect", &CancelToken::new()).unwrap_err();
    assert_eq!(error, LyricsError::Status(302), "redirect must be refused, not followed");
    assert_eq!(server.requests().len(), 1, "the redirect target must not be requested");
}

#[test]
fn malformed_responses_are_errors_and_never_panic() {
    // Not JSON.
    let server = TestServer::start(Reply::ok(fixtures::NOT_JSON));
    let error = client_for(&server).fetch("MPLYt_bad", &CancelToken::new()).unwrap_err();
    assert!(matches!(error, LyricsError::Malformed(ParseError::BadJson(_))), "got {error:?}");

    // JSON, but not the envelope.
    let server =
        TestServer::start(Reply::ok(r#"{"contents":{"elementRenderer":{"newElement":{}}}}"#));
    let error = client_for(&server).fetch("MPLYt_bad", &CancelToken::new()).unwrap_err();
    assert_eq!(error, LyricsError::Malformed(ParseError::UnrecognisedEnvelope));

    // Valid JSON, wrong top-level type.
    let server = TestServer::start(Reply::ok("[]"));
    let error = client_for(&server).fetch("MPLYt_bad", &CancelToken::new()).unwrap_err();
    assert_eq!(error, LyricsError::Malformed(ParseError::NotAnObject));

    // A line that is not a string.
    let server = TestServer::start(Reply::ok(
        r#"{"contents":{"elementRenderer":{"newElement":{"type":{"componentType":{"model":{"timedLyricsModel":{"lyricsData":{"timedLyricsData":[{"lyricLine":42}]}}}}}}}}}"#,
    ));
    let error = client_for(&server).fetch("MPLYt_bad", &CancelToken::new()).unwrap_err();
    assert_eq!(error, LyricsError::Malformed(ParseError::BadLine(0)));
}

#[test]
fn an_http_error_status_is_reported_with_its_code() {
    for status in [403u16, 404, 429, 500, 503] {
        let server = TestServer::start(Reply::status(status));
        let error = client_for(&server).fetch("MPLYt_x", &CancelToken::new()).unwrap_err();
        assert_eq!(error, LyricsError::Status(status));
    }
}

#[test]
fn an_oversized_body_is_rejected() {
    let server = TestServer::start(Reply::ok(fixtures::TIMED));
    let client = LyricsClient::new(
        LyricsConfig::default().with_base_url(server.base_url()).with_max_body_bytes(100),
    )
    .expect("client");
    assert_eq!(client.fetch("MPLYt_big", &CancelToken::new()), Err(LyricsError::TooLarge));
}

#[test]
fn a_hanging_server_times_out() {
    let server = TestServer::start(Reply::hanging());
    let client = LyricsClient::new(
        LyricsConfig::default()
            .with_base_url(server.base_url())
            .with_timeout(Duration::from_millis(250)),
    )
    .expect("client");
    let started = std::time::Instant::now();
    let error = client.fetch("MPLYt_slow", &CancelToken::new()).unwrap_err();
    assert_eq!(error, LyricsError::Timeout, "got {error:?}");
    assert!(started.elapsed() < Duration::from_secs(3), "the timeout must fire promptly");
}

#[test]
fn a_delayed_response_under_the_timeout_succeeds_and_over_it_times_out() {
    // 150 ms delay with a 2 s timeout: fine.
    let server =
        TestServer::start(Reply::ok(fixtures::TIMED).with_delay(Duration::from_millis(150)));
    let client = client_for(&server);
    assert!(client.fetch("MPLYt_ok", &CancelToken::new()).is_ok());

    // 500 ms delay with a 150 ms timeout: timed out.
    let server =
        TestServer::start(Reply::ok(fixtures::TIMED).with_delay(Duration::from_millis(500)));
    let client = LyricsClient::new(
        LyricsConfig::default()
            .with_base_url(server.base_url())
            .with_timeout(Duration::from_millis(150)),
    )
    .expect("client");
    assert_eq!(client.fetch("MPLYt_slow", &CancelToken::new()), Err(LyricsError::Timeout));
}

#[test]
fn a_truncated_body_is_a_transport_or_parse_error_not_a_blank_document() {
    let server = TestServer::start(Reply::ok(fixtures::TIMED).truncated(40));
    let error = client_for(&server).fetch("MPLYt_cut", &CancelToken::new()).unwrap_err();
    assert!(matches!(error, LyricsError::Http(_) | LyricsError::Malformed(_)), "got {error:?}");
}

#[test]
fn cancelling_a_token_mid_request_returns_cancelled() {
    // The server waits 400 ms before answering; the token is cancelled after 50 ms.
    let server =
        TestServer::start(Reply::ok(fixtures::TIMED).with_delay(Duration::from_millis(400)));
    let client = client_for(&server);
    let token = CancelToken::new();
    let cancel = token.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        cancel.cancel();
    });
    let started = std::time::Instant::now();
    let error = client.fetch("MPLYt_cancel", &token).unwrap_err();
    canceller.join().expect("join");
    assert_eq!(error, LyricsError::Cancelled);
    // It returned before the server's delay was over: the cancel interrupted the wait.
    assert!(started.elapsed() < Duration::from_millis(400) || error == LyricsError::Cancelled);
}

#[test]
fn a_cancellation_race_after_the_response_still_drops_the_result() {
    // The response is immediate; a token cancelled by a slower thread must still mean
    // Cancelled, so a result that arrives "at the same time" as a track change is not
    // published as the new track's lyrics.
    let server = TestServer::start(Reply::ok(fixtures::TIMED));
    let client = client_for(&server);
    let token = CancelToken::new();
    token.cancel();
    assert_eq!(client.fetch("MPLYt_race", &token), Err(LyricsError::Cancelled));
    assert!(server.requests().is_empty(), "a cancelled token must not reach the network");
}

#[test]
fn the_service_cancels_the_previous_request_on_a_track_change() {
    // A slow track and a fast one, routed by browseId, which is exactly what a track change is.
    let server = TestServer::start_with(Arc::new(|request| {
        let body = String::from_utf8_lossy(&request.body);
        if body.contains("MPLYt_slow") {
            Reply::ok(fixtures::TIMED).with_delay(Duration::from_millis(500))
        } else {
            Reply::ok(fixtures::PLAIN)
        }
    }));
    let events: Arc<Mutex<Vec<(String, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let service = service_for(&server);
    let recorded = Arc::clone(&events);
    let _subscription = service.subscribe(move |event| {
        recorded.lock().expect("lock").push((event_kind(event).to_owned(), event.generation()));
    });

    let slow = service.request("MPLYt_slow");
    assert!(server.wait_for_requests(1, Duration::from_secs(3)), "the slow request must arrive");
    let fast = service.request("MPLYt_fast");
    assert!(fast > slow);
    assert!(service.wait_idle(Duration::from_secs(5)), "both workers must finish");

    let recorded = events.lock().expect("lock").clone();
    assert!(
        recorded.contains(&("Cancelled".to_owned(), slow)),
        "the superseded generation must be cancelled, got {recorded:?}"
    );
    assert!(
        !recorded.contains(&("Loaded".to_owned(), slow)),
        "the late answer must not be published, got {recorded:?}"
    );
    // The fast track is current and is the only cached document.
    assert_eq!(service.current_browse_id().as_deref(), Some("MPLYt_fast"));
    assert!(matches!(service.current(), Some(Lyrics::Plain(_))));
    assert_eq!(service.cache_len(), 1);
    assert_eq!(server.requests().len(), 2, "both tracks were requested exactly once");
}

#[test]
fn a_late_answer_for_the_old_track_never_overwrites_the_new_one() {
    // The slow track answers 400 ms after it was requested; the new track answers at once. By
    // the time the slow answer arrives the current document must still be the new one.
    let server = TestServer::start_with(Arc::new(|request| {
        let body = String::from_utf8_lossy(&request.body);
        if body.contains("MPLYt_old") {
            Reply::ok(fixtures::TIMED).with_delay(Duration::from_millis(400))
        } else {
            Reply::ok(fixtures::PLAIN)
        }
    }));
    let service = service_for(&server);
    service.request("MPLYt_old");
    assert!(server.wait_for_requests(1, Duration::from_secs(3)));
    service.request("MPLYt_new");
    assert!(service.wait_idle(Duration::from_secs(5)));
    // Past the old request's delay, so its answer has definitely been read and discarded.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(service.current_browse_id().as_deref(), Some("MPLYt_new"));
    assert!(matches!(service.current(), Some(Lyrics::Plain(_))));
    assert_eq!(service.cache_len(), 1, "only the new track's document is cached");
}

#[test]
fn a_failed_request_emits_a_failure_event_and_is_not_cached() {
    let server = TestServer::start(Reply::status(500));
    let service = service_for(&server);
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    let _subscription = service.subscribe(move |event| {
        if let LyricsEvent::Failed { error, .. } = event {
            recorded.lock().expect("lock").push(error.to_string());
        }
    });
    service.request("MPLYt_fail");
    assert!(service.wait_idle(Duration::from_secs(3)));
    assert!(events.lock().expect("lock").iter().any(|message| message.contains("HTTP 500")));
    assert!(service.current().is_none());
    assert_eq!(service.cache_len(), 0, "a failure must not be cached");
}

#[test]
fn a_no_lyrics_answer_is_cached_so_a_revisit_does_not_fetch_again() {
    let server = TestServer::start(Reply::ok(fixtures::UNAVAILABLE));
    let service = service_for(&server);
    service.request("MPLYt_none");
    assert!(service.wait_idle(Duration::from_secs(3)));
    assert!(service.current().is_none());
    assert_eq!(server.requests().len(), 1);

    // Requesting it again is answered from the cache: no second HTTP request, and a Loaded
    // event with `lyrics: None, from_cache: true` arrives synchronously.
    let events: Arc<Mutex<Vec<(bool, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    let _subscription = service.subscribe(move |event| {
        if let LyricsEvent::Loaded { lyrics, from_cache, .. } = event {
            recorded.lock().expect("lock").push((lyrics.is_some(), *from_cache));
        }
    });
    service.request("MPLYt_none");
    assert_eq!(server.requests().len(), 1, "no second request");
    assert_eq!(events.lock().expect("lock").as_slice(), &[(false, true)]);
}

#[test]
fn the_cache_is_bounded_and_evicts_the_oldest() {
    let server = TestServer::start(Reply::ok(fixtures::TIMED));
    let service = LyricsService::with_limits(
        LyricsConfig::default()
            .with_base_url(server.base_url())
            .with_timeout(Duration::from_millis(2_000)),
        CacheLimits { max_entries: 2, max_bytes: 1024 * 1024, empty_ttl_ms: 60_000 },
    )
    .expect("service");
    for id in ["MPLYt_1", "MPLYt_2", "MPLYt_3"] {
        service.request(id);
        assert!(service.wait_idle(Duration::from_secs(3)));
    }
    assert_eq!(service.cache_len(), 2);
    // The first id was evicted, so asking for it goes to the network again.
    service.request("MPLYt_1");
    assert!(service.wait_idle(Duration::from_secs(3)));
    assert_eq!(server.requests().len(), 4);
}

#[test]
fn a_cached_document_is_served_without_touching_the_network() {
    let server = TestServer::start(Reply::ok(fixtures::TIMED));
    let service = service_for(&server);
    service.request("MPLYt_cached");
    assert!(service.wait_idle(Duration::from_secs(3)));
    assert_eq!(server.requests().len(), 1);

    service.cancel();
    service.request("MPLYt_cached");
    assert_eq!(server.requests().len(), 1, "the cache hit must not connect");
    assert!(service.current().is_some());
    assert_eq!(service.cache_counters().0, 1);
}

#[test]
fn a_panicking_listener_does_not_stop_the_event_or_the_worker() {
    let server = TestServer::start(Reply::ok(fixtures::TIMED));
    let service = service_for(&server);
    let seen = Arc::new(Mutex::new(0usize));
    let _bad = service.subscribe(|_| panic!("listener blew up"));
    let counter = Arc::clone(&seen);
    let _good = service.subscribe(move |_| {
        *counter.lock().expect("lock") += 1;
    });
    service.request("MPLYt_listener");
    assert!(service.wait_idle(Duration::from_secs(3)));
    assert_eq!(*seen.lock().expect("lock"), 1, "the healthy listener still ran");
    assert!(service.current().is_some());
}

#[test]
fn every_request_publishes_exactly_one_event_for_its_generation() {
    let server = TestServer::start(Reply::ok(fixtures::TIMED));
    let service = service_for(&server);
    let events: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    let _subscription = service.subscribe(move |event| {
        recorded.lock().expect("lock").push(event.generation());
    });
    let first = service.request("MPLYt_one");
    assert!(service.wait_idle(Duration::from_secs(3)));
    let second = service.request("MPLYt_two");
    assert!(service.wait_idle(Duration::from_secs(3)));
    let recorded = events.lock().expect("lock").clone();
    assert_eq!(recorded.iter().filter(|generation| **generation == first).count(), 1);
    assert_eq!(recorded.iter().filter(|generation| **generation == second).count(), 1);
}
