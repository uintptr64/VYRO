//! A real Engine.IO v4 / Socket.IO v5 client (`transports: ["websocket"]`, as
//! `socket.io-client@4` speaks it) against `/api/v1/realtime`: handshake auth, the
//! default namespace disconnect, event delivery and token revocation
//! (spec §13.5, F240, F264–F267).

mod support;

use std::time::Duration;

use serde_json::json;
use support::{SioClient, fixture};
use ytm_core::Integration;

#[tokio::test]
async fn polling_handshakes_are_rejected_like_the_original() {
    let (_fixture, addr) = fixture("socket-polling").start();
    let response = support::get_metric(addr, "/socket.io/?EIO=4&transport=polling").await;
    assert_eq!(response.status, 400);
    // Engine.IO 4 uses string error codes (the original's Fastify stack answered
    // {"code":0,...} from the older engine.io build).
    assert_eq!(response.body, r#"{"code":"3","message":"Bad request"}"#);
    assert_eq!(response.header("access-control-allow-origin"), Some("*"));
}

#[tokio::test]
async fn the_default_namespace_is_disconnected_immediately() {
    let (_fixture, addr) = fixture("socket-default").start();
    let mut client = SioClient::connect(addr).await;
    assert_eq!(client.open["sid"].as_str().map(|sid| !sid.is_empty()), Some(true));
    let connected = client.connect_default().await;
    assert_eq!(connected.packet_type, '0', "expected a default-namespace connect: {connected:?}");
    let disconnect = client.recv_packet().await;
    assert_eq!(
        disconnect.packet_type, '1',
        "server must disconnect the default namespace: {disconnect:?}"
    );
}

#[tokio::test]
async fn realtime_rejects_missing_and_invalid_tokens() {
    let (_fixture, addr) = fixture("socket-auth").start();
    for auth in [None, Some(json!({"token": "not-a-token"})), Some(json!({}))] {
        let mut client = SioClient::connect(addr).await;
        let packet = client.connect_namespace("api/v1/realtime", auth.as_ref()).await;
        assert_eq!(packet.packet_type, '4', "expected connect_error: {packet:?}");
        assert_eq!(packet.namespace.as_deref(), Some("api/v1/realtime"));
        assert_eq!(
            connect_error_message(&packet.data),
            "Missing or invalid authentication credentials"
        );
    }
}

#[tokio::test]
async fn an_unknown_namespace_reports_invalid_namespace() {
    let (_fixture, addr) = fixture("socket-namespace").start();
    let mut client = SioClient::connect(addr).await;
    let packet = client.connect_namespace("other", None).await;
    assert_eq!(packet.packet_type, '4');
    assert_eq!(connect_error_message(&packet.data), "Invalid namespace");
}

/// Extracts the error message from a Socket.IO `CONNECT_ERROR` payload (either a
/// JSON string or `{"message": "..."}`).
fn connect_error_message(data: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(data).unwrap_or(serde_json::Value::Null);
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.get("message").and_then(|m| m.as_str()).map(str::to_string))
        .unwrap_or_else(|| data.to_string())
}

#[tokio::test]
async fn valid_clients_receive_state_and_playlist_events() {
    let (fixture, addr) = fixture("socket-events").start();
    let token = fixture.seed_token("app_realtime", "Realtime App");
    let mut client = SioClient::connect(addr).await;
    let connected =
        client.connect_namespace("api/v1/realtime", Some(&json!({ "token": token }))).await;
    assert_eq!(connected.packet_type, '0', "expected namespace connect: {connected:?}");

    // No initial state push on the websocket (unlike the framed IPC socket).
    fixture.set_state(support::sample_state());
    let state = client.recv_event("state-update").await.expect("state-update event");
    let golden: serde_json::Value =
        serde_json::from_str(include_str!("golden/state-full.json")).unwrap();
    assert_eq!(state, golden);

    fixture.backend.publish(ytm_core::Event::PlaylistCreated {
        title: "My Playlist".into(),
        id: "PL_new".into(),
    });
    let created = client.recv_event("playlist-created").await.expect("playlist-created event");
    assert_eq!(created, json!({ "title": "My Playlist", "id": "PL_new" }));

    fixture.backend.publish(ytm_core::Event::PlaylistDeleted { playlist_id: "PL_new".into() });
    let deleted = client.recv_event("playlist-deleted").await.expect("playlist-deleted event");
    assert_eq!(deleted, json!("PL_new"));

    // Inbound commands are not handled (F267) and do not break the connection.
    client.send_text(r#"42/api/v1/realtime,["command",{"command":"playPause"}]"#).await;
    fixture.set_state(ytm_core::PlayerState::default());
    assert!(client.recv_event("state-update").await.is_some());
    assert!(support::executed(&fixture.backend).is_empty());
}

#[tokio::test]
async fn replacing_a_token_disconnects_its_socket() {
    let (fixture, addr) = fixture("socket-revoke").start();
    fixture.server.set_auth_window_enabled(true);
    let token = fixture.authorize("app_revoke", "Revoke App").await;
    let mut client = SioClient::connect(addr).await;
    let connected =
        client.connect_namespace("api/v1/realtime", Some(&json!({ "token": token }))).await;
    assert_eq!(connected.packet_type, '0');

    // Approving the same appId again replaces the token and sweeps sockets (F261).
    let replacement = fixture.authorize("app_revoke", "Revoke App").await;
    assert_ne!(replacement, token);
    let disconnect =
        client.recv_until(Duration::from_secs(5), |packet| packet.packet_type == '1').await;
    assert!(disconnect.is_some(), "the revoked socket must be disconnected");
}

#[tokio::test]
async fn disabling_the_server_closes_realtime_sockets() {
    let (fixture, addr) = fixture("socket-disable").start();
    let token = fixture.seed_token("app_socket_disable", "App");
    let mut client = SioClient::connect(addr).await;
    let connected =
        client.connect_namespace("api/v1/realtime", Some(&json!({ "token": token }))).await;
    assert_eq!(connected.packet_type, '0');
    fixture.server.disable().unwrap();
    assert!(client.wait_closed(Duration::from_secs(5)).await);
}

#[tokio::test]
async fn tokens_changed_disconnects_sockets_with_removed_tokens() {
    let (fixture, addr) = fixture("socket-tokens-changed").start();
    let token = fixture.seed_token("app_manual", "Manual App");
    let mut client = SioClient::connect(addr).await;
    let connected =
        client.connect_namespace("api/v1/realtime", Some(&json!({ "token": token }))).await;
    assert_eq!(connected.packet_type, '0');
    // Removing the companion in the settings window writes an empty token list and
    // the app reports the change.
    fixture.store.secrets().set("integrations.companionServerAuthTokens", Some("[]")).unwrap();
    fixture.server.tokens_changed();
    let disconnect =
        client.recv_until(Duration::from_secs(5), |packet| packet.packet_type == '1').await;
    assert!(disconnect.is_some(), "socket with a removed token must be disconnected");
}

#[tokio::test]
async fn socketio_without_origin_and_browser_origin_with_wildcard_cors_connect() {
    let (fixture, addr) = fixture("socket-origins").start();
    let token = fixture.seed_token("app_origin", "Origin App");

    // Native client: no Origin header.
    let mut native = SioClient::connect(addr).await;
    let connected =
        native.connect_namespace("api/v1/realtime", Some(&json!({ "token": token }))).await;
    assert_eq!(
        connected.packet_type, '0',
        "native client without Origin must connect: {connected:?}"
    );

    // Browser companion app from another origin with the original's CORS wildcard on.
    let mut browser = SioClient::connect_with_origin(addr, Some("https://companion.example")).await;
    let connected =
        browser.connect_namespace("api/v1/realtime", Some(&json!({ "token": token }))).await;
    assert_eq!(
        connected.packet_type, '0',
        "browser origin allowed by CORS wildcard must connect: {connected:?}"
    );
    fixture.set_state(support::sample_state());
    assert!(browser.recv_event("state-update").await.is_some());

    // Strict CORS mode refuses a cross-origin Socket.IO handshake before upgrade.
    fixture.set_cors_wildcard(false);
    let refused = support::http(
        addr,
        "GET",
        "/socket.io/?EIO=4&transport=websocket",
        &[("origin", "https://evil.example")],
        None,
    )
    .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert_eq!(refused.json()["error"], json!("FORBIDDEN_ORIGIN"));
}

#[tokio::test]
async fn f261_revoking_a_token_sweeps_the_websocket_and_http_access() {
    let (fixture, addr) = fixture("token-sweep").start();
    let token = fixture.seed_token("app_sweep", "Sweep App");
    assert_eq!(support::get(addr, "/api/v1/state", Some(&token)).await.status, 200);
    let mut client = SioClient::connect(addr).await;
    let connected =
        client.connect_namespace("api/v1/realtime", Some(&json!({ "token": token }))).await;
    assert_eq!(connected.packet_type, '0');

    fixture.store.secrets().set("integrations.companionServerAuthTokens", Some("[]")).unwrap();
    fixture.server.tokens_changed();
    let disconnect =
        client.recv_until(Duration::from_secs(5), |packet| packet.packet_type == '1').await;
    assert!(disconnect.is_some(), "the revoked websocket must be disconnected");
    assert_eq!(
        support::get(addr, "/api/v1/state", Some(&token)).await.status,
        401,
        "HTTP access with the revoked token must be refused"
    );
}

#[tokio::test]
async fn f265_state_update_is_pushed_for_each_backend_state_change() {
    let (fixture, addr) = fixture("state-update-f265").start();
    let token = fixture.seed_token("app_state_f265", "State F265");
    let mut client = SioClient::connect(addr).await;
    let connected =
        client.connect_namespace("api/v1/realtime", Some(&json!({ "token": token }))).await;
    assert_eq!(connected.packet_type, '0');

    let mut first = support::sample_state();
    first.volume = 41;
    fixture.set_state(first);
    let event = client.recv_event("state-update").await.expect("first state-update");
    assert_eq!(event["player"]["volume"], 41);
    assert_eq!(event["video"]["title"], "Never Gonna Give You Up");

    let mut second = support::sample_state();
    second.track.as_mut().expect("track").title = "Second Song".into();
    second.volume = 17;
    fixture.set_state(second);
    let event = client.recv_event("state-update").await.expect("second state-update");
    assert_eq!(event["player"]["volume"], 17);
    assert_eq!(event["video"]["title"], "Second Song");
}

/// Disabling right after clients vanish must return. engine.io cancels a dropped
/// client's writer before socketioxide forgets the socket; `io.close()` then waits
/// for a channel nobody will close.
#[test]
fn disabling_while_clients_are_dropping_returns() {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<usize>();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (fixture, _) = fixture("drop-then-disable").start();
        let token = fixture.seed_token("app_drop", "Drop App");
        for round in 0..300 {
            let addr = fixture.enable_and_wait();
            runtime.block_on(async {
                let mut clients = Vec::new();
                for _ in 0..8 {
                    let mut client = SioClient::connect(addr).await;
                    let auth = json!({ "token": token });
                    client.connect_namespace("api/v1/realtime", Some(&auth)).await;
                    clients.push(client);
                }
                drop(clients);
            });
            // Vary how far the server has got with the closed connections.
            std::thread::sleep(Duration::from_micros((round % 30) as u64 * 20));
            fixture.server.disable().unwrap();
            done_tx.send(round).unwrap();
        }
    });
    for round in 0..300 {
        let finished = done_rx.recv_timeout(Duration::from_secs(20));
        assert_eq!(finished, Ok(round), "disable hung in round {round}");
    }
}
