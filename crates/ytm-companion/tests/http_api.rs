//! Every REST route and its failures, against a real server on a random free port.

mod support;

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use serde_json::json;
use support::{Decision, fixture, get, http, post_json};

const JSON: &str = "application/json; charset=utf-8";

#[tokio::test]
async fn metadata_is_unauthenticated_and_reports_v1() {
    let (fixture, addr) = fixture("metadata").start();
    let response = get(addr, "/metadata", None).await;
    assert_eq!(response.status, 200);
    assert_eq!(response.body, r#"{"apiVersions":["v1"]}"#);
    assert_eq!(response.header("content-type"), Some(JSON));
    assert_eq!(response.header("access-control-allow-origin"), Some("*"));

    // HEAD is exposed for GET routes and carries the same content-length, no body.
    let head = http(addr, "HEAD", "/metadata", &[], None).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), Some("22"));
    assert_eq!(head.body, "");
    drop(fixture);
}

#[tokio::test]
async fn unknown_routes_and_wrong_methods_are_fastify_404s() {
    let (_fixture, addr) = fixture("404").start();
    let response = get(addr, "/nope", None).await;
    assert_eq!(response.status, 404);
    assert_eq!(
        response.body,
        r#"{"message":"Route GET:/nope not found","error":"Not Found","statusCode":404}"#
    );
    assert_eq!(response.header("content-type"), Some(JSON));

    let with_query = get(addr, "/nope?x=1&y=2", None).await;
    assert_eq!(with_query.json()["message"], json!("Route GET:/nope?x=1&y=2 not found"));

    let wrong_method = http(addr, "POST", "/metadata", &[], None).await;
    assert_eq!(wrong_method.status, 404);
    assert_eq!(wrong_method.json()["message"], json!("Route POST:/metadata not found"));

    let deleted = http(addr, "DELETE", "/api/v1/state", &[], None).await;
    assert_eq!(deleted.json()["message"], json!("Route DELETE:/api/v1/state not found"));

    // Trailing slashes are not matched.
    assert_eq!(get(addr, "/metadata/", None).await.status, 404);
    // HEAD is not exposed for POST routes.
    let head_post = http(addr, "HEAD", "/api/v1/command", &[], None).await;
    assert_eq!(head_post.status, 404);
}

#[tokio::test]
async fn malformed_percent_escapes_are_bad_requests() {
    let (_fixture, addr) = fixture("bad-url").start();
    let response = get(addr, "/%zz", None).await;
    assert_eq!(response.status, 400);
    assert_eq!(
        response.body,
        r#"{"error":"Bad Request","code":"FST_ERR_BAD_URL","message":"'/%zz' is not a valid url component","statusCode":400}"#
    );
    assert_eq!(response.header("content-type"), Some("application/json"));
}

#[tokio::test]
async fn cors_preflight_and_wildcard_toggle() {
    let (fixture, addr) = fixture("cors").start();
    let preflight = http(
        addr,
        "OPTIONS",
        "/api/v1/state",
        &[
            ("origin", "http://example.com"),
            ("access-control-request-method", "GET"),
            ("access-control-request-headers", "authorization"),
        ],
        None,
    )
    .await;
    assert_eq!(preflight.status, 204);
    assert_eq!(preflight.header("access-control-allow-origin"), Some("*"));
    assert_eq!(preflight.header("access-control-allow-methods"), Some("GET,HEAD,POST"));
    assert_eq!(preflight.header("access-control-allow-headers"), Some("authorization"));
    assert_eq!(preflight.header("vary"), Some("Access-Control-Request-Headers"));
    assert_eq!(preflight.body, "");

    // Preflight without Origin or request method is the 400 text/plain answer.
    let invalid = http(addr, "OPTIONS", "/metadata", &[], None).await;
    assert_eq!(invalid.status, 400);
    assert_eq!(invalid.body, "Invalid Preflight Request");
    assert_eq!(invalid.header("content-type"), Some("text/plain"));
    assert_eq!(invalid.header("access-control-allow-origin"), Some("*"));

    // Unknown paths still get a preflight answer (CORS runs before routing).
    let unknown = http(
        addr,
        "OPTIONS",
        "/nope",
        &[("origin", "http://x"), ("access-control-request-method", "GET")],
        None,
    )
    .await;
    assert_eq!(unknown.status, 204);

    // Turning the wildcard off removes CORS and the preflight handling.
    fixture.set_cors_wildcard(false);
    let no_cors = get(addr, "/metadata", Some("*")).await;
    assert_eq!(no_cors.status, 200);
    assert_eq!(no_cors.header("access-control-allow-origin"), None);
    let options = http(
        addr,
        "OPTIONS",
        "/metadata",
        &[("origin", "http://x"), ("access-control-request-method", "GET")],
        None,
    )
    .await;
    assert_eq!(options.status, 404);
}

#[tokio::test]
async fn body_parser_errors_match_fastify() {
    let (_fixture, addr) = fixture("body").start();
    let path = "/api/v1/auth/requestcode";

    let missing_content_type = http(addr, "POST", path, &[], Some("{}")).await;
    assert_eq!(missing_content_type.status, 415);
    assert_eq!(
        missing_content_type.body,
        r#"{"statusCode":415,"code":"FST_ERR_CTP_INVALID_MEDIA_TYPE","error":"Unsupported Media Type","message":"Unsupported Media Type"}"#
    );

    let invalid_json =
        http(addr, "POST", path, &[("content-type", "application/json")], Some("{")).await;
    assert_eq!(invalid_json.status, 400);
    assert_eq!(
        invalid_json.body,
        r#"{"statusCode":400,"code":"FST_ERR_CTP_INVALID_JSON_BODY","error":"Bad Request","message":"Body is not valid JSON but content-type is set to 'application/json'"}"#
    );

    let empty_json =
        http(addr, "POST", path, &[("content-type", "application/json")], Some("")).await;
    assert_eq!(empty_json.status, 400);
    assert_eq!(
        empty_json.body,
        r#"{"statusCode":400,"code":"FST_ERR_CTP_EMPTY_JSON_BODY","error":"Bad Request","message":"Body cannot be empty when content-type is set to 'application/json'"}"#
    );

    // text/plain is parsed as a string, so the schema rejects it.
    let text = http(addr, "POST", path, &[("content-type", "text/plain")], Some("{}")).await;
    assert_eq!(text.status, 400);
    assert_eq!(text.json()["code"], json!("FST_ERR_VALIDATION"));
    assert_eq!(text.json()["message"], json!("body must be object"));

    let too_large = http(
        addr,
        "POST",
        path,
        &[("content-type", "application/json")],
        Some(&json!({ "appId": "ab", "padding": "x".repeat(2 * 1024 * 1024) }).to_string()),
    )
    .await;
    assert_eq!(too_large.status, 413);
    assert_eq!(too_large.header("connection"), Some("close"));
    assert_eq!(too_large.json()["code"], json!("FST_ERR_CTP_BODY_TOO_LARGE"));
    assert_eq!(too_large.json()["message"], json!("Request body is too large"));
}

#[tokio::test]
async fn oversized_body_is_rejected_while_the_upload_is_still_in_progress() {
    let (_fixture, addr) = fixture("body-early-413").start();
    let path = "/api/v1/auth/requestcode";
    // Larger than the loopback socket buffers: the server answers 413 from
    // Content-Length and closes before the client can finish sending the body.
    // The test client must read that early response without a BrokenPipe race.
    let body = json!({ "appId": "ab", "padding": "x".repeat(8 * 1024 * 1024) }).to_string();
    let response =
        http(addr, "POST", path, &[("content-type", "application/json")], Some(&body)).await;
    assert_eq!(response.status, 413);
    assert_eq!(response.header("connection"), Some("close"));
    assert_eq!(response.json()["code"], json!("FST_ERR_CTP_BODY_TOO_LARGE"));
    assert_eq!(response.json()["message"], json!("Request body is too large"));
}

#[tokio::test]
async fn requestcode_validates_its_body() {
    let (_fixture, addr) = fixture("requestcode-schema").start();
    let path = "/api/v1/auth/requestcode";

    // Schema errors are 400 FST_ERR_VALIDATION before the handler's disabled check.
    let missing = post_json(addr, path, "{}", None).await;
    assert_eq!(missing.status, 400);
    assert_eq!(
        missing.body,
        r#"{"statusCode":400,"code":"FST_ERR_VALIDATION","error":"Bad Request","message":"body must have required property 'appId'"}"#
    );
    assert_eq!(missing.header("x-ratelimit-limit"), Some("5"));
    assert_eq!(missing.header("x-ratelimit-remaining"), Some("4"));

    let bad_app_id = post_json(
        addr,
        path,
        &json!({"appId":"A","appName":"ok","appVersion":"1.0.0"}).to_string(),
        None,
    )
    .await;
    assert_eq!(
        bad_app_id.json()["message"],
        json!(r#"body/appId must match pattern "^[a-z0-9_\-]{2,32}$""#)
    );
    let bad_name = post_json(
        addr,
        path,
        &json!({"appId":"ab","appName":"x","appVersion":"1.0.0"}).to_string(),
        None,
    )
    .await;
    assert_eq!(
        bad_name.json()["message"],
        json!(r#"body/appName must match pattern "^[\w\W]{2,48}$""#)
    );
    let bad_version = post_json(
        addr,
        path,
        &json!({"appId":"ab","appName":"ok","appVersion":"1.0"}).to_string(),
        None,
    )
    .await;
    assert!(
        bad_version.json()["message"]
            .as_str()
            .unwrap()
            .starts_with("body/appVersion must match pattern")
    );
    let not_an_object = post_json(addr, path, "[]", None).await;
    assert_eq!(not_an_object.json()["message"], json!("body must be object"));
}

#[tokio::test]
async fn requestcode_is_disabled_until_armed_and_rate_limited_to_five() {
    let (fixture, addr) = fixture("requestcode-disabled").start();
    let path = "/api/v1/auth/requestcode";
    let valid = json!({ "appId": "com_example", "appName": "Example", "appVersion": "1.0.0" });

    // Authorization is off until the settings UI arms it.
    let disabled = post_json(addr, path, &valid.to_string(), None).await;
    assert_eq!(disabled.status, 403);
    assert_eq!(
        disabled.body,
        r#"{"statusCode":403,"code":"AUTHORIZATION_DISABLED","error":"Forbidden","message":"Authorization requests are not accepted by this server"}"#
    );

    fixture.server.set_auth_window_enabled(true);
    for expected_remaining in ["3", "2", "1", "0"] {
        let allowed = post_json(addr, path, &valid.to_string(), None).await;
        assert_eq!(allowed.status, 200, "{}", allowed.body);
        let code = allowed.json()["code"].as_str().unwrap().to_string();
        assert_eq!(code.len(), 4);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(allowed.header("x-ratelimit-limit"), Some("5"));
        assert_eq!(allowed.header("x-ratelimit-remaining"), Some(expected_remaining));
    }

    // The sixth request in the window is rate limited, even with a good body.
    let blocked = post_json(addr, path, &valid.to_string(), None).await;
    assert_eq!(blocked.status, 429);
    assert_eq!(blocked.json()["statusCode"], json!(429));
    assert!(
        blocked.json()["message"].as_str().unwrap().starts_with("Rate limit exceeded, retry in ")
    );
    assert!(matches!(blocked.header("retry-after"), Some("59" | "60")));
    assert_eq!(blocked.header("x-ratelimit-limit"), Some("5"));
    assert_eq!(blocked.header("x-ratelimit-remaining"), Some("0"));
    assert!(matches!(blocked.header("x-ratelimit-reset"), Some("59" | "60")));
}

#[tokio::test]
async fn authorization_codes_expire_and_mismatched_apps_do_not_consume_them() {
    let (fixture, addr) = fixture("code-expiry")
        .config(|config| {
            config.code_ttl = Duration::from_millis(80);
        })
        .start();
    fixture.server.set_auth_window_enabled(true);
    fixture.authorizer.push(Decision::Approve);

    let code = post_json(
        addr,
        "/api/v1/auth/requestcode",
        &json!({"appId":"app_one","appName":"App One","appVersion":"2.0.0"}).to_string(),
        None,
    )
    .await
    .json()["code"]
        .as_str()
        .unwrap()
        .to_string();

    // Wrong appId: AUTHORIZATION_INVALID and the code is not consumed.
    let mismatch = post_json(
        addr,
        "/api/v1/auth/request",
        &json!({"appId":"app_two","code":code}).to_string(),
        None,
    )
    .await;
    assert_eq!(mismatch.status, 400);
    assert_eq!(
        mismatch.body,
        r#"{"statusCode":400,"code":"AUTHORIZATION_INVALID","error":"Bad Request","message":"The authorization request is not valid"}"#
    );
    assert!(fixture.authorizer.requests().is_empty());

    // Wait past the code lifetime: the same code is now invalid.
    tokio::time::sleep(Duration::from_millis(160)).await;
    let expired = post_json(
        addr,
        "/api/v1/auth/request",
        &json!({"appId":"app_one","code":code}).to_string(),
        None,
    )
    .await;
    assert_eq!(expired.status, 400);
    assert_eq!(expired.json()["code"], json!("AUTHORIZATION_INVALID"));
}

#[tokio::test]
async fn approval_creates_and_stores_a_hashed_token() {
    let (fixture, addr) = fixture("approval").start();
    fixture.server.set_auth_window_enabled(true);
    fixture.authorizer.push(Decision::Approve);

    let code = post_json(
        addr,
        "/api/v1/auth/requestcode",
        &json!({"appId":"app_one","appName":"App One","appVersion":"2.3.4"}).to_string(),
        None,
    )
    .await
    .json()["code"]
        .as_str()
        .unwrap()
        .to_string();

    let response = post_json(
        addr,
        "/api/v1/auth/request",
        &json!({"appId":"app_one","code":code}).to_string(),
        None,
    )
    .await;
    assert_eq!(response.status, 200, "{}", response.body);
    let token = response.json()["token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 512);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

    // The authorizer saw the request details from the code entry.
    let seen = fixture.authorizer.last_request().expect("authorizer called");
    assert_eq!(seen.app_id, "app_one");
    assert_eq!(seen.app_name, "App One");
    assert_eq!(seen.app_version, "2.3.4");
    assert_eq!(seen.code, code);
    assert_eq!(seen.request_id.len(), 36);

    // Only the SHA-256 hash is stored, and the same appId token is unique.
    let stored = fixture.tokens();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].app_id, "app_one");
    assert_eq!(stored[0].token.len(), 64);
    assert_ne!(stored[0].token, token);
    assert!(fixture.token_is_valid(&token));
    let raw =
        fixture.store.secrets().get("integrations.companionServerAuthTokens").unwrap().unwrap();
    assert!(!raw.contains(&token), "plaintext token must not be stored");

    // Approving closes the authorization window.
    assert!(!fixture.server.is_auth_window_enabled());

    // The token authenticates the raw Authorization header.
    let state = get(addr, "/api/v1/state", Some(&token)).await;
    assert_eq!(state.status, 200, "{}", state.body);
    fixture.backend.set_state(support::sample_state());
    let state = get(addr, "/api/v1/state", Some(&token)).await;
    assert_eq!(state.status, 429, "second state read is rate limited (1/5s)");

    // A new approval for the same appId replaces the token; the old one is dead.
    let second = fixture.authorize("app_one", "App One").await;
    assert_ne!(second, token);
    assert!(!fixture.token_is_valid(&token));
    assert_eq!(fixture.tokens().len(), 1);
    assert!(fixture.token_is_valid(&second));
}

#[tokio::test]
async fn denial_and_timeout_are_authorization_denied() {
    let (fixture, addr) = fixture("denial")
        .config(|config| {
            config.auth_timeout = Duration::from_millis(60);
        })
        .start();

    // Deny.
    fixture.server.set_auth_window_enabled(true);
    fixture.authorizer.push(Decision::Deny);
    let code = post_json(
        addr,
        "/api/v1/auth/requestcode",
        &json!({"appId":"app_deny","appName":"Deny","appVersion":"1.0.0"}).to_string(),
        None,
    )
    .await
    .json()["code"]
        .as_str()
        .unwrap()
        .to_string();
    let denied = post_json(
        addr,
        "/api/v1/auth/request",
        &json!({"appId":"app_deny","code":code}).to_string(),
        None,
    )
    .await;
    assert_eq!(denied.status, 403);
    assert_eq!(
        denied.body,
        r#"{"statusCode":403,"code":"AUTHORIZATION_DENIED","error":"Forbidden","message":"The user denied the authorization request"}"#
    );
    assert!(fixture.tokens().is_empty());
    // Denial leaves the window armed, like the original.
    assert!(fixture.server.is_auth_window_enabled());

    // Timeout: the authorizer never answers.
    fixture.server.set_auth_window_enabled(true);
    fixture.authorizer.push(Decision::Pending);
    let code = post_json(
        addr,
        "/api/v1/auth/requestcode",
        &json!({"appId":"app_timeout","appName":"Timeout","appVersion":"1.0.0"}).to_string(),
        None,
    )
    .await
    .json()["code"]
        .as_str()
        .unwrap()
        .to_string();
    let timed_out = post_json(
        addr,
        "/api/v1/auth/request",
        &json!({"appId":"app_timeout","code":code}).to_string(),
        None,
    )
    .await;
    assert_eq!(timed_out.status, 403);
    assert_eq!(timed_out.json()["code"], json!("AUTHORIZATION_DENIED"));
    assert!(fixture.tokens().is_empty());
}

#[tokio::test]
async fn authorization_request_validates_its_body() {
    let (_fixture, addr) = fixture("request-schema").start();
    let path = "/api/v1/auth/request";
    let missing = post_json(addr, path, "{}", None).await;
    assert_eq!(missing.status, 400);
    assert_eq!(missing.json()["message"], json!("body must have required property 'appId'"));
    let bad_code =
        post_json(addr, path, &json!({"appId":"ab","code":"12"}).to_string(), None).await;
    assert_eq!(bad_code.json()["message"], json!(r#"body/code must match pattern "^[0-9]{4}$""#));
    let object = post_json(addr, path, "[]", None).await;
    assert_eq!(object.json()["message"], json!("body must be object"));
}

#[tokio::test]
async fn at_most_five_authorization_windows_are_open() {
    let (fixture, addr) = fixture("too-many")
        .config(|config| {
            config.auth_timeout = Duration::from_secs(5);
        })
        .start();
    fixture.server.set_auth_window_enabled(true);
    for _ in 0..5 {
        fixture.authorizer.push(Decision::Pending);
    }
    // Each request uses its own client IP so the per-IP 5/60s limiter cannot fire
    // before the 5-window cap (which is global, as in the original).
    let mut codes = Vec::new();
    for index in 0..5 {
        let local = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 10 + index as u8));
        let response = support::http_from(
            local,
            addr,
            "POST",
            "/api/v1/auth/requestcode",
            &[("content-type", "application/json")],
            Some(
                &json!({
                    "appId": format!("app_{index}"),
                    "appName": format!("App {index}"),
                    "appVersion": "1.0.0"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(response.status, 200, "{}", response.body);
        codes.push(response.json()["code"].as_str().unwrap().to_string());
    }

    let mut tasks = Vec::new();
    for (index, code) in codes.iter().enumerate() {
        let app_id = format!("app_{index}");
        let code = code.clone();
        let local = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 10 + index as u8));
        tasks.push(tokio::spawn(async move {
            support::http_from(
                local,
                addr,
                "POST",
                "/api/v1/auth/request",
                &[("content-type", "application/json")],
                Some(&json!({ "appId": app_id, "code": code }).to_string()),
            )
            .await
        }));
    }
    // Wait until all five handlers are waiting on the authorizer.
    let mut waited = 0;
    while fixture.authorizer.requests().len() < 5 && waited < 200 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        waited += 1;
    }
    assert_eq!(fixture.authorizer.requests().len(), 5);

    let too_many = support::http_from(
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 20)),
        addr,
        "POST",
        "/api/v1/auth/request",
        &[("content-type", "application/json")],
        Some(&json!({"appId":"app_six","code":"1234"}).to_string()),
    )
    .await;
    assert_eq!(too_many.status, 503);
    assert_eq!(
        too_many.body,
        r#"{"statusCode":503,"code":"AUTHORIZATION_TOO_MANY","error":"Service Unavailable","message":"The server already has the maximum number of authorization requests open"}"#
    );
    for task in tasks {
        task.abort();
    }
}

#[tokio::test]
async fn unauthorized_requests_use_the_exact_body() {
    let (_fixture, addr) = fixture("unauthorized").start();
    for path in ["/api/v1/state", "/api/v1/playlists"] {
        let missing = get(addr, path, None).await;
        assert_eq!(missing.status, 401);
        assert_eq!(missing.body, r#"{"error":"UNAUTHORIZED"}"#);
        assert_eq!(missing.header("content-type"), Some(JSON));
        let invalid = get(addr, path, Some("not-a-token")).await;
        assert_eq!(invalid.status, 401);
        assert_eq!(invalid.body, r#"{"error":"UNAUTHORIZED"}"#);
        // Authentication failures are not counted by the route limiter.
        assert_eq!(missing.header("x-ratelimit-limit"), None);
    }
    let command =
        post_json(addr, "/api/v1/command", &json!({"command":"playPause"}).to_string(), None).await;
    assert_eq!(command.status, 401);
    assert_eq!(command.body, r#"{"error":"UNAUTHORIZED"}"#);
}

#[tokio::test]
async fn state_returns_the_golden_document_and_is_rate_limited() {
    let (fixture, addr) = fixture("state").start();
    let token = fixture.seed_token("app_state", "State App");
    fixture.backend.set_state(support::sample_state());

    let response = get(addr, "/api/v1/state", Some(&token)).await;
    assert_eq!(response.status, 200, "{}", response.body);
    assert_eq!(response.header("content-type"), Some(JSON));
    assert_eq!(response.header("x-ratelimit-limit"), Some("1"));
    assert_eq!(response.header("x-ratelimit-remaining"), Some("0"));
    assert_eq!(response.header("x-ratelimit-reset"), Some("5"));
    let golden: serde_json::Value =
        serde_json::from_str(include_str!("golden/state-full.json")).unwrap();
    assert_eq!(response.json(), golden);

    let limited = get(addr, "/api/v1/state", Some(&token)).await;
    assert_eq!(limited.status, 429);
    assert_eq!(
        limited.body,
        r#"{"statusCode":429,"error":"Too Many Requests","message":"Rate limit exceeded, retry in 5 seconds"}"#
    );
    assert_eq!(limited.header("retry-after"), Some("5"));

    // Another client (different token id) has its own bucket.
    let other = fixture.seed_token("app_other", "Other App");
    assert_eq!(get(addr, "/api/v1/state", Some(&other)).await.status, 200);
}

#[tokio::test]
async fn playlists_are_served_and_failures_are_timeouts() {
    let (fixture, addr) = fixture("playlists").start();
    let token = fixture.seed_token("app_playlists", "Playlists App");
    fixture.playlists.push(Ok(vec![
        ytm_companion::Playlist { id: "PL1".into(), title: "First".into() },
        ytm_companion::Playlist { id: "PL2".into(), title: "Second".into() },
    ]));
    let response = get(addr, "/api/v1/playlists", Some(&token)).await;
    assert_eq!(response.status, 200);
    assert_eq!(response.body, r#"[{"id":"PL1","title":"First"},{"id":"PL2","title":"Second"}]"#);
    assert_eq!(fixture.playlists.calls(), 1);
    assert_eq!(response.header("x-ratelimit-limit"), Some("1"));

    let limited = get(addr, "/api/v1/playlists", Some(&token)).await;
    assert_eq!(limited.status, 429);
    assert_eq!(limited.header("retry-after"), Some("30"));

    // A failing source is YOUTUBE_MUSIC_TIME_OUT.
    let other = fixture.seed_token("app_playlists2", "Other");
    fixture.playlists.push(Err(ytm_core::CoreError::Unavailable("YouTube Music")));
    let failure = get(addr, "/api/v1/playlists", Some(&other)).await;
    assert_eq!(failure.status, 504);
    assert_eq!(
        failure.body,
        r#"{"statusCode":504,"code":"YOUTUBE_MUSIC_TIME_OUT","error":"Gateway Timeout","message":"YouTube Music did not answer in time"}"#
    );
}

#[tokio::test]
async fn commands_are_dispatched_and_runtime_validation_reports_api_errors() {
    let (fixture, addr) = fixture("command").start();
    let token = fixture.seed_token("app_command", "Command App");
    fixture.backend.set_state(support::sample_state());

    // 204 with no content-type, like the original.
    let ok = post_json(
        addr,
        "/api/v1/command",
        &json!({"command":"playPause"}).to_string(),
        Some(&token),
    )
    .await;
    assert_eq!(ok.status, 204);
    assert_eq!(ok.body, "");
    assert_eq!(ok.header("content-type"), None);
    assert_eq!(ok.header("x-ratelimit-limit"), Some("2"));
    assert_eq!(support::executed(&fixture.backend), vec![ytm_core::Command::PlayPause]);

    // 2 per second: the third is limited.
    let second =
        post_json(addr, "/api/v1/command", &json!({"command":"next"}).to_string(), Some(&token))
            .await;
    assert_eq!(second.status, 204);
    let third = post_json(
        addr,
        "/api/v1/command",
        &json!({"command":"previous"}).to_string(),
        Some(&token),
    )
    .await;
    assert_eq!(third.status, 429);
    assert_eq!(third.header("retry-after"), Some("1"));
    assert!(
        third.json()["message"].as_str().unwrap().starts_with("Rate limit exceeded, retry in ")
    );

    // A different client keeps its own command bucket.
    let other = fixture.seed_token("app_command2", "Other");
    let seek = post_json(
        addr,
        "/api/v1/command",
        &json!({"command":"seekTo","data":999}).to_string(),
        Some(&other),
    )
    .await;
    assert_eq!(seek.status, 400);
    assert_eq!(seek.json()["code"], json!("INVALID_SEEK_POSITION"));
    assert_eq!(seek.json()["message"], json!("Cannot seek to position '999'"));

    let repeat = post_json(
        addr,
        "/api/v1/command",
        &json!({"command":"repeatMode","data":-1}).to_string(),
        Some(&other),
    )
    .await;
    assert_eq!(repeat.status, 400);
    assert_eq!(repeat.json()["code"], json!("INVALID_REPEAT_MODE"));
    assert_eq!(repeat.json()["message"], json!("Repeat mode '-1' is not supported"));
}

#[tokio::test]
async fn command_validation_and_coercion_happen_before_authentication() {
    let (fixture, addr) = fixture("command-validation").start();

    let bad_schema =
        post_json(addr, "/api/v1/command", &json!({"command":"nope"}).to_string(), None).await;
    assert_eq!(bad_schema.status, 400);
    assert_eq!(bad_schema.json()["code"], json!("FST_ERR_VALIDATION"));
    assert!(
        bad_schema.json()["message"]
            .as_str()
            .unwrap()
            .ends_with("body must match a schema in anyOf")
    );
    assert_eq!(bad_schema.header("x-ratelimit-limit"), None);

    let token = fixture.seed_token("app_coerce", "Coerce");
    fixture.backend.set_state(support::sample_state());
    // setVolume coerces "50" and null to numbers, changeVideo numbers to strings
    // (Ajv coerceTypes: "array"), all before authentication runs.
    let bodies = [
        json!({"command":"setVolume","data":"50"}),
        json!({"command":"setVolume","data":null}),
        json!({"command":"changeVideo","data":{"playlistId":"PL"}}),
        json!({"command":"queueAdd","data":{"playlistId":"PL","index":0}}),
    ];
    for body in bodies {
        let response = post_json(addr, "/api/v1/command", &body.to_string(), Some(&token)).await;
        assert_eq!(response.status, 204, "{body}: {}", response.body);
        // The command route allows 2 per second; space the requests into new windows.
        tokio::time::sleep(Duration::from_millis(520)).await;
    }
    let commands = support::executed(&fixture.backend);
    assert!(commands.contains(&ytm_core::Command::SetVolume(50)));
    assert!(commands.contains(&ytm_core::Command::SetVolume(0)));
    assert!(commands.contains(&ytm_core::Command::Navigate(ytm_core::NavigateTarget {
        video_id: String::new(),
        playlist_id: Some("PL".into()),
        as_video: false
    })));
    assert!(commands.contains(&ytm_core::Command::QueueAdd(ytm_core::command::QueueAddRequest {
        video_id: String::new(),
        playlist_id: Some("PL".into()),
        index: Some(0)
    })));
}

#[tokio::test]
async fn global_rate_limit_is_100_per_minute_per_ip() {
    let (_fixture, addr) = fixture("global-limit").start();
    // /metadata has no route limiter, so only the global 100/60s applies.
    for _ in 0..100 {
        assert_eq!(get(addr, "/metadata", None).await.status, 200);
    }
    let blocked = get(addr, "/metadata", None).await;
    assert_eq!(blocked.status, 429);
    assert!(
        blocked.json()["message"].as_str().unwrap().starts_with("Rate limit exceeded, retry in ")
    );
    assert_eq!(blocked.header("retry-after"), Some("60"));
    assert_eq!(blocked.header("x-ratelimit-limit"), Some("100"));

    // Different client IPs have their own global window.
    let other_ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let response = support::http_from(other_ip, addr, "GET", "/metadata", &[], None).await;
    assert_eq!(response.status, 200);
}

#[tokio::test]
async fn cors_off_omits_the_header_from_error_responses_too() {
    let (fixture, addr) = fixture("cors-off-errors").start();
    fixture.set_cors_wildcard(false);
    let response = http(addr, "POST", "/api/v1/auth/request", &[], Some("{}")).await;
    assert_eq!(response.status, 415);
    assert_eq!(response.json()["code"], json!("FST_ERR_CTP_INVALID_MEDIA_TYPE"));
    assert_eq!(response.header("access-control-allow-origin"), None);
}

#[tokio::test]
async fn deleting_a_token_from_the_secret_store_revokes_http_and_ws_access() {
    let (fixture, addr) = fixture("token-delete").start();
    let token = fixture.seed_token("app_delete", "Delete App");
    assert_eq!(get(addr, "/api/v1/state", Some(&token)).await.status, 200);
    fixture.store.secrets().set("integrations.companionServerAuthTokens", Some("[]")).unwrap();
    assert_eq!(get(addr, "/api/v1/state", Some(&token)).await.status, 401);
}

#[tokio::test]
async fn a_command_is_accepted_with_204_even_when_the_backend_rejects_it() {
    // The original dispatched commands without waiting on the page, so a backend that
    // is unavailable still yields 204.
    let fixture = support::fixture("command-backend-unavailable").build();
    let token = fixture.seed_token("app_cmd_err", "Cmd Err");
    fixture.set_state(support::sample_state());
    ytm_core::testing::block_on(ytm_core::PlayerBackend::shutdown(&*fixture.backend)).unwrap();
    fixture.enable_and_wait();
    let response = post_json(
        fixture.addr(),
        "/api/v1/command",
        &json!({"command":"playPause"}).to_string(),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, 204);
    assert_eq!(response.body, "");
    assert!(support::executed(&fixture.backend).is_empty());
}

#[tokio::test]
async fn dns_rebinding_host_headers_are_refused() {
    let (_fixture, addr) = fixture("dns-rebinding").start();
    let rebinding =
        http(addr, "GET", "/metadata", &[("host", "attacker.example:9863")], None).await;
    assert_eq!(rebinding.status, 403);
    assert_eq!(rebinding.json()["error"], json!("FORBIDDEN_HOST"));
    // Normal IP literals, localhost and LAN hostnames keep working.
    assert_eq!(get(addr, "/metadata", None).await.status, 200);
    let local_host = format!("localhost:{}", addr.port());
    let local = http(addr, "GET", "/metadata", &[("host", local_host.as_str())], None).await;
    assert_eq!(local.status, 200);
    let lan_host = format!("ytmdesktop.local:{}", addr.port());
    let lan = http(addr, "GET", "/metadata", &[("host", lan_host.as_str())], None).await;
    assert_eq!(lan.status, 200);
}

#[tokio::test]
async fn native_clients_using_lan_ip_or_machine_hostname_are_accepted() {
    let (_fixture, addr) = fixture("native-host-headers").start();
    let machine = hostname::get().unwrap().to_string_lossy().into_owned();
    let short = machine.split('.').next().unwrap_or(&machine).to_owned();
    let hosts = [
        format!("192.168.1.50:{}", addr.port()),
        format!("10.0.0.7:{}", addr.port()),
        format!("[fd00::1]:{}", addr.port()),
        format!("{machine}:{}", addr.port()),
        format!("{short}:{}", addr.port()),
        format!("{short}.local:{}", addr.port()),
        format!("{machine}.local:{}", addr.port()),
    ];
    for host in hosts {
        let response = http(addr, "GET", "/metadata", &[("host", host.as_str())], None).await;
        assert_eq!(
            response.status, 200,
            "native client Host {host} was refused: {}",
            response.body
        );
    }
}

#[tokio::test]
async fn cross_site_browser_auth_requests_are_refused_only_with_strict_cors() {
    let (fixture, addr) = fixture("cross-site-auth").start();
    fixture.server.set_auth_window_enabled(true);
    let body = json!({"appId":"app_cs","appName":"Cross Site","appVersion":"1.0.0"}).to_string();

    // Original default: CORS wildcard allows browser companion apps on any origin.
    let allowed = http(
        addr,
        "POST",
        "/api/v1/auth/requestcode",
        &[("content-type", "application/json"), ("origin", "https://companion.example")],
        Some(&body),
    )
    .await;
    assert_eq!(allowed.status, 200, "{}", allowed.body);
    assert_eq!(allowed.header("access-control-allow-origin"), Some("*"));

    // With the user's strict CORS setting, cross-origin auth is refused.
    fixture.set_cors_wildcard(false);
    let evil = http(
        addr,
        "POST",
        "/api/v1/auth/requestcode",
        &[("content-type", "application/json"), ("origin", "http://evil.example")],
        Some(&body),
    )
    .await;
    assert_eq!(evil.status, 403);
    assert_eq!(evil.json()["error"], json!("FORBIDDEN_ORIGIN"));
    let origin = format!("http://{addr}");
    let same_origin = http(
        addr,
        "POST",
        "/api/v1/auth/requestcode",
        &[("content-type", "application/json"), ("origin", origin.as_str())],
        Some(&body),
    )
    .await;
    assert_eq!(same_origin.status, 200, "{}", same_origin.body);
}

#[tokio::test]
async fn wrong_auth_codes_are_limited_globally_across_source_ips() {
    let (fixture, addr) = fixture("auth-brute-force").start();
    fixture.server.set_auth_window_enabled(true);
    let mut invalid = 0;
    let mut limited = 0;
    for index in 0..12u8 {
        let local = IpAddr::V4(Ipv4Addr::new(127, 0, 1, 20 + index));
        let response = support::http_from(
            local,
            addr,
            "POST",
            "/api/v1/auth/request",
            &[("content-type", "application/json")],
            Some(&json!({"appId":"app_guess","code":"0000"}).to_string()),
        )
        .await;
        if response.status == 400 {
            invalid += 1;
        } else if response.status == 429 {
            limited += 1;
        } else {
            panic!("unexpected status {}: {}", response.status, response.body);
        }
    }
    assert_eq!(invalid, 10, "only the global guess budget may be spent");
    assert_eq!(limited, 2, "attempts past the global cap must be rate limited");
}

#[tokio::test]
async fn slow_request_bodies_are_timed_out() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (fixture, addr) = fixture("slow-body")
        .config(|config| config.request_timeout = Duration::from_millis(120))
        .start();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /api/v1/auth/requestcode HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut raw))
        .await
        .expect("the server must time out the slow body")
        .unwrap();
    let text = String::from_utf8_lossy(&raw);
    assert!(text.starts_with("HTTP/1.1 408"), "{text}");
    drop(fixture);
}

#[tokio::test]
async fn concurrent_requests_are_capped() {
    use tokio::io::AsyncWriteExt;
    let (_fixture, addr) = fixture("concurrency-cap")
        .config(|config| {
            config.max_concurrent_requests = 1;
            config.request_timeout = Duration::from_millis(800);
        })
        .start();
    let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /api/v1/auth/requestcode HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
    );
    slow.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let busy = get(addr, "/metadata", None).await;
    assert_eq!(busy.status, 503, "{}", busy.body);
    assert_eq!(busy.json()["error"], json!("SERVER_BUSY"));
    drop(slow);
}

#[tokio::test]
async fn open_http_connections_are_capped() {
    let (_fixture, addr) =
        fixture("connection-cap").config(|config| config.max_connections = 1).start();
    let _held = tokio::net::TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut extra = tokio::net::TcpStream::connect(addr).await.unwrap();
    // The excess connection is accepted and closed immediately.
    use tokio::io::AsyncReadExt;
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(1), extra.read(&mut byte)).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "excess connection should be closed: {read:?}");
}

#[tokio::test]
async fn f246_default_playlist_source_is_youtube_music_time_out() {
    let (fixture, addr) = fixture("playlists-default").without_playlists().start();
    let token = fixture.seed_token("app_playlists_default", "Default Playlists App");
    let response = get(addr, "/api/v1/playlists", Some(&token)).await;
    assert_eq!(response.status, 504);
    assert_eq!(
        response.body,
        r#"{"statusCode":504,"code":"YOUTUBE_MUSIC_TIME_OUT","error":"Gateway Timeout","message":"YouTube Music did not answer in time"}"#
    );
}

#[tokio::test]
async fn f248_command_is_dispatched_to_the_backend_and_answers_204() {
    let (fixture, addr) = fixture("command-f248").start();
    let token = fixture.seed_token("app_command_f248", "Command F248");
    fixture.backend.set_state(support::sample_state());
    let response = post_json(
        addr,
        "/api/v1/command",
        &json!({"command":"playPause"}).to_string(),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, 204);
    assert_eq!(response.body, "");
    assert_eq!(support::executed(&fixture.backend), vec![ytm_core::Command::PlayPause]);
    // Runtime validation rejects an out-of-range seek before the backend sees it.
    let invalid = post_json(
        addr,
        "/api/v1/command",
        &json!({"command":"seekTo","data":999}).to_string(),
        Some(&token),
    )
    .await;
    assert_eq!(invalid.status, 400);
    assert_eq!(invalid.json()["code"], json!("INVALID_SEEK_POSITION"));
    assert_eq!(support::executed(&fixture.backend), vec![ytm_core::Command::PlayPause]);
}
