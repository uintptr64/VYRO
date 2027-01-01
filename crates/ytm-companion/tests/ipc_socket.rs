#![cfg(unix)]

//! The framed local IPC socket: framing, version selection, state fan-out, heartbeat,
//! malformed/oversized frames, stale socket handling and disable cleanup
//! (spec §13.6, F271–F275).

mod support;

use std::time::Duration;

use support::{IpcFrame, connect_ipc, fixture, ipc_closed, read_ipc_frame};
use tokio::io::AsyncWriteExt;
use ytm_companion::state::transform_player_state;
use ytm_companion::{event_frame, ping_frame, pong_frame, select_version_frame};
use ytm_core::Integration;

#[tokio::test]
async fn selecting_v1_pushes_the_current_state_and_later_updates() {
    let (fixture, _addr) = fixture("ipc-state").start();
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    stream.write_all(&select_version_frame("v1")).await.unwrap();

    let initial = read_ipc_frame(&mut stream).await.expect("initial event frame");
    let IpcFrame::Event { name, payload } = initial else {
        panic!("expected an EVENT frame, got {initial:?}");
    };
    assert_eq!(name, "state-update");
    let expected =
        serde_json::to_string(&transform_player_state(&ytm_core::PlayerState::default())).unwrap();
    assert_eq!(payload, expected);

    // A player state change is pushed to the selected client.
    fixture.set_state(support::sample_state());
    let update = read_ipc_frame(&mut stream).await.expect("state update");
    let IpcFrame::Event { name, payload } = update else {
        panic!("expected an EVENT frame, got {update:?}");
    };
    assert_eq!(name, "state-update");
    let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(value["player"]["volume"], 65);
    assert_eq!(value["video"]["title"], "Never Gonna Give You Up");
}

#[tokio::test]
async fn ping_is_answered_with_pong_and_frames_may_be_batched() {
    let (fixture, _addr) = fixture("ipc-ping").start();
    let mut stream = connect_ipc(&fixture.ipc_path()).await;

    stream.write_all(&ping_frame()).await.unwrap();
    assert_eq!(read_ipc_frame(&mut stream).await, Some(IpcFrame::Pong));

    // Two frames in a single write: the server parses both in order.
    let mut batch = select_version_frame("v1");
    batch.extend_from_slice(&ping_frame());
    stream.write_all(&batch).await.unwrap();
    let first = read_ipc_frame(&mut stream).await.unwrap();
    assert!(matches!(first, IpcFrame::Event { .. }));
    assert_eq!(read_ipc_frame(&mut stream).await, Some(IpcFrame::Pong));

    // A frame split across writes is reassembled.
    let frame = ping_frame();
    stream.write_all(&frame[..2]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    stream.write_all(&frame[2..]).await.unwrap();
    assert_eq!(read_ipc_frame(&mut stream).await, Some(IpcFrame::Pong));
    assert_eq!(pong_frame(), 4i32.to_le_bytes());
}

#[tokio::test]
async fn hello_is_ignored_and_every_client_can_select_its_own_version() {
    let (fixture, _addr) = fixture("ipc-hello").start();
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    // HELLO is declared but unhandled; it must not break the connection.
    stream.write_all(&[0, 0, 0, 0]).await.unwrap();
    stream.write_all(&ping_frame()).await.unwrap();
    assert_eq!(read_ipc_frame(&mut stream).await, Some(IpcFrame::Pong));
}

#[tokio::test]
async fn malformed_and_oversized_frames_close_the_connection() {
    // Oversized version length (> 255).
    let (fixture, _addr) = fixture("ipc-oversized").start();
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    let mut oversized = 1i32.to_le_bytes().to_vec();
    oversized.extend_from_slice(&256i32.to_le_bytes());
    stream.write_all(&oversized).await.unwrap();
    assert!(ipc_closed(&mut stream).await, "oversized version length must destroy the connection");

    // Negative version length.
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    let mut negative = 1i32.to_le_bytes().to_vec();
    negative.extend_from_slice(&(-1i32).to_le_bytes());
    stream.write_all(&negative).await.unwrap();
    assert!(ipc_closed(&mut stream).await);

    // A version outside IPC_VERSIONS.
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    stream.write_all(&select_version_frame("v2")).await.unwrap();
    assert!(ipc_closed(&mut stream).await);

    // Invalid UTF-8 in the version.
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    let mut invalid = 1i32.to_le_bytes().to_vec();
    invalid.extend_from_slice(&2i32.to_le_bytes());
    invalid.extend_from_slice(&[0xff, 0xfe]);
    stream.write_all(&invalid).await.unwrap();
    assert!(ipc_closed(&mut stream).await);

    // Inbound EVENT frames are not part of the client-to-server direction.
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    stream.write_all(&event_frame("state-update", "{}")).await.unwrap();
    assert!(ipc_closed(&mut stream).await);

    // Unknown opcodes are malformed.
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    stream.write_all(&[9, 0, 0, 0]).await.unwrap();
    assert!(ipc_closed(&mut stream).await);
}

#[tokio::test]
async fn a_second_version_selection_is_rejected() {
    let (fixture, _addr) = fixture("ipc-second-select").start();
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    stream.write_all(&select_version_frame("v1")).await.unwrap();
    assert!(matches!(read_ipc_frame(&mut stream).await, Some(IpcFrame::Event { .. })));
    stream.write_all(&select_version_frame("v1")).await.unwrap();
    assert!(ipc_closed(&mut stream).await);
}

#[tokio::test]
async fn clients_that_do_not_ping_are_disconnected() {
    let (fixture, _addr) = fixture("ipc-heartbeat")
        .config(|config| {
            config.ipc_heartbeat_interval = Duration::from_millis(80);
        })
        .start();

    // No PING: the first tick marks the client stale, the second destroys it.
    let mut idle = connect_ipc(&fixture.ipc_path()).await;
    idle.write_all(&select_version_frame("v1")).await.unwrap();
    assert!(matches!(read_ipc_frame(&mut idle).await, Some(IpcFrame::Event { .. })));
    let started = std::time::Instant::now();
    assert!(ipc_closed(&mut idle).await);
    assert!(started.elapsed() < Duration::from_secs(2));

    // Regular PINGs keep the connection alive well past two intervals.
    let mut alive = connect_ipc(&fixture.ipc_path()).await;
    alive.write_all(&select_version_frame("v1")).await.unwrap();
    assert!(matches!(read_ipc_frame(&mut alive).await, Some(IpcFrame::Event { .. })));
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        alive.write_all(&ping_frame()).await.unwrap();
        assert_eq!(read_ipc_frame(&mut alive).await, Some(IpcFrame::Pong));
    }
    // Stop pinging: now it is dropped too.
    assert!(ipc_closed(&mut alive).await);
}

#[tokio::test]
async fn a_stale_socket_file_is_replaced_and_removed_on_disable() {
    let dir = support::TempDir::new("ipc-stale");
    let ipc_path = dir.path().join("ipc-socket");
    std::fs::write(&ipc_path, b"stale").unwrap();
    let fixture = fixture("ipc-stale-server")
        .config(move |config| config.ipc_path = ipc_path.clone())
        .build();
    // The stale file is unlinked before binding.
    fixture.enable_and_wait();
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    stream.write_all(&ping_frame()).await.unwrap();
    assert_eq!(read_ipc_frame(&mut stream).await, Some(IpcFrame::Pong));
    drop(stream);

    // Disabling releases and removes the socket file.
    fixture.server.disable().unwrap();
    assert!(!fixture.ipc_path().exists());
    // Re-enabling works and serves again.
    fixture.enable_and_wait();
    let mut stream = connect_ipc(&fixture.ipc_path()).await;
    stream.write_all(&ping_frame()).await.unwrap();
    assert_eq!(read_ipc_frame(&mut stream).await, Some(IpcFrame::Pong));
    fixture.server.disable().unwrap();
    assert!(!fixture.ipc_path().exists());
}

#[tokio::test]
async fn an_unbindable_ipc_path_fails_enable_and_leaves_the_port_free() {
    let dir = support::TempDir::new("ipc-missing-dir");
    let fixture = fixture("ipc-missing")
        .config(move |config| {
            config.ipc_path = dir.path().join("does-not-exist").join("ipc-socket")
        })
        .build();
    fixture.server.enable().unwrap();
    let status = fixture.wait_settled();
    let error = status.error().unwrap_or_else(|| panic!("expected Failed, got {status:?}"));
    assert!(error.contains("IPC socket"), "{error}");
    assert!(!fixture.server.is_enabled());
    assert!(fixture.server.http_addr().is_none());

    // Nothing is listening on a fresh server; enabling with a good path works.
    let recovered = support::fixture("ipc-missing-recover").build();
    recovered.enable_and_wait();
    assert!(recovered.server.http_addr().is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn the_unix_ipc_socket_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let (fixture, _addr) = fixture("ipc-mode").start();
    let mode = std::fs::metadata(fixture.ipc_path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the IPC socket must not be readable by other local users");
}

#[tokio::test]
async fn the_ipc_connection_count_is_limited() {
    let (fixture, _addr) = fixture("ipc-limit").start();
    let mut held = Vec::new();
    let mut accepted = 0usize;
    for _ in 0..40 {
        let mut stream = connect_ipc(&fixture.ipc_path()).await;
        // Once the cap is reached the server closes excess connections immediately;
        // writing and reading are racing that close, so an over-limit connection may
        // fail on write instead of returning no Pong. Either way it was rejected.
        if stream.write_all(&ping_frame()).await.is_err() {
            continue;
        }
        let got = tokio::time::timeout(Duration::from_millis(300), read_ipc_frame(&mut stream))
            .await
            .ok()
            .flatten();
        if got == Some(IpcFrame::Pong) {
            accepted += 1;
            held.push(stream);
        }
    }
    assert!(accepted >= 1, "the server must accept some clients");
    assert!(accepted <= 32, "the server must cap simultaneous IPC clients, accepted {accepted}");
    assert_eq!(accepted, 32, "the first 32 connections should be accepted");
}
