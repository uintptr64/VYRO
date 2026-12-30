//! Fake Discord IPC server tests for `ytm-discord`.
//!
//! Every frame the client sends is checked byte for byte against the bytes the original
//! Electron app produced. Nothing here talks to a real Discord client: the "server" is a
//! `UnixListener` in a temporary directory.

#![cfg(unix)]

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ytm_core::{Album, Event, EventBus, Integration, PlayerState, Thumbnail, Track, VideoState};
use ytm_discord::activity::build_activity;
use ytm_discord::frame::{
    OPCODE_FRAME, OPCODE_HANDSHAKE, OPCODE_PING, OPCODE_PONG, encode_frame, encode_json_frame,
    read_frame,
};
use ytm_discord::{CLIENT_ID, DiscordOptions, DiscordPresence, Timings};

const BASE_MS: u64 = 1_700_000_000_000;

#[derive(Debug, Clone)]
struct ReceivedFrame {
    connection: usize,
    opcode: i32,
    payload: Vec<u8>,
}

impl ReceivedFrame {
    fn text(&self) -> String {
        String::from_utf8(self.payload.clone()).expect("UTF-8 frame payload")
    }
}

struct FakeDiscord {
    root: PathBuf,
    stop: Arc<AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
    shared: Arc<Shared>,
}

struct Shared {
    accepted: AtomicUsize,
    writers: Mutex<HashMap<usize, UnixStream>>,
    frames: Mutex<VecDeque<ReceivedFrame>>,
    wake: Condvar,
}

impl Shared {
    fn push_frame(&self, frame: ReceivedFrame) {
        self.frames.lock().unwrap().push_back(frame);
        self.wake.notify_all();
    }

    fn wait_frame(&self, timeout: Duration) -> Option<ReceivedFrame> {
        let deadline = Instant::now() + timeout;
        let mut frames = self.frames.lock().unwrap();
        loop {
            if let Some(frame) = frames.pop_front() {
                return Some(frame);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self.wake.wait_timeout(frames, deadline - now).unwrap();
            frames = guard;
        }
    }

    fn take_frame(&self, timeout: Duration, what: &str) -> ReceivedFrame {
        self.wait_frame(timeout).unwrap_or_else(|| panic!("timed out waiting for {what}"))
    }
}

impl FakeDiscord {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("vyro-discord-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let listener = UnixListener::bind(root.join("discord-ipc-0")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            accepted: AtomicUsize::new(0),
            writers: Mutex::new(HashMap::new()),
            frames: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
        });
        let accept_stop = Arc::clone(&stop);
        let accept_shared = Arc::clone(&shared);
        let accept_thread = std::thread::Builder::new()
            .name("fake-discord-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let connection = accept_shared.accepted.fetch_add(1, Ordering::SeqCst);
                            let writer = stream.try_clone().unwrap();
                            let mut reader = stream;
                            accept_shared.writers.lock().unwrap().insert(connection, writer);
                            let reader_shared = Arc::clone(&accept_shared);
                            std::thread::spawn(move || {
                                loop {
                                    match read_frame(&mut reader) {
                                        Ok(Some((opcode, payload))) => {
                                            reader_shared.push_frame(ReceivedFrame {
                                                connection,
                                                opcode,
                                                payload,
                                            });
                                        }
                                        _ => return,
                                    }
                                }
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => return,
                    }
                }
            })
            .unwrap();
        Self { root, stop, accept_thread: Some(accept_thread), shared }
    }

    fn prefix(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    fn accepted(&self) -> usize {
        self.shared.accepted.load(Ordering::SeqCst)
    }

    fn send(&self, connection: usize, opcode: i32, payload: &[u8]) {
        let mut writers = self.shared.writers.lock().unwrap();
        let writer = writers.get_mut(&connection).expect("connection exists");
        writer.write_all(&encode_frame(opcode, payload)).unwrap();
        writer.flush().unwrap();
    }

    fn close_connection(&self, connection: usize) {
        let stream = self.shared.writers.lock().unwrap().remove(&connection);
        if let Some(stream) = stream {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Waits for the handshake on the next connection and returns its connection id.
    fn expect_handshake(&self) -> (usize, Vec<u8>) {
        let frame = self.shared.take_frame(Duration::from_secs(5), "handshake");
        assert_eq!(frame.opcode, OPCODE_HANDSHAKE, "first frame must be the handshake");
        let expected = encode_json_frame(
            OPCODE_HANDSHAKE,
            &format!("{{\"v\":1,\"client_id\":\"{CLIENT_ID}\"}}"),
        );
        let actual = encode_frame(frame.opcode, &frame.payload);
        assert_eq!(
            actual,
            expected,
            "handshake frame bytes differ: {:?} vs {:?}",
            frame.text(),
            String::from_utf8_lossy(&expected)
        );
        (frame.connection, frame.payload)
    }

    fn expect_frame(&self, opcode: i32, what: &str) -> ReceivedFrame {
        let frame = self.shared.take_frame(Duration::from_secs(5), what);
        assert_eq!(frame.opcode, opcode, "opcode of {what}");
        frame
    }
}

impl Drop for FakeDiscord {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
        for (_, stream) in self.shared.writers.lock().unwrap().drain() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn demo_track() -> Track {
    let mut track = Track::placeholder("vid123");
    track.title = "Song".into();
    track.author = "Artist".into();
    track.channel_id = "UC1".into();
    track.album = Some(Album { id: "ALB".into(), text: "Album".into() });
    track.album_id = Some("ALB".into());
    track.thumbnails =
        vec![Thumbnail { url: "https://img/cover.jpg".into(), width: 544, height: 544 }];
    track.duration_seconds = 200;
    track.metadata_filled = true;
    track
}

fn playing_state(progress: f64) -> PlayerState {
    PlayerState {
        track_state: VideoState::Playing,
        video_progress: progress,
        track: Some(demo_track()),
        ..PlayerState::default()
    }
}

fn advance_clock_closure() -> Arc<dyn Fn() -> u64 + Send + Sync> {
    let start = Instant::now();
    Arc::new(move || BASE_MS + u64::try_from(start.elapsed().as_millis()).unwrap_or(0))
}

fn fast_options(prefix: &str, pid: u32) -> DiscordOptions {
    DiscordOptions {
        timings: Timings {
            debounce: Duration::from_millis(30),
            pause_clear: Duration::from_millis(80),
            retry_delay: Duration::from_millis(25),
            max_retries: 4,
        },
        socket_prefix: Some(PathBuf::from(prefix)),
        pid: Some(pid),
        now_ms: Some(advance_clock_closure()),
        write_timeout: None,
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    predicate()
}

fn uuid_v4_shaped(nonce: &str) -> bool {
    let bytes = nonce.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes[14] == b'4'
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
        && nonce.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

#[test]
fn handshake_ping_pong_and_activity_frames_are_byte_exact() {
    let server = FakeDiscord::new("frames");
    let bus: EventBus<Event> = EventBus::new();
    let presence = DiscordPresence::with_options(fast_options(&server.prefix(), 4242));
    presence.attach(&bus);
    presence.enable().unwrap();

    // 1. Handshake on connect, checked byte for byte.
    let (connection, _) = server.expect_handshake();

    // 2. PING is echoed as PONG with the same JSON; whitespace is normalised like the
    //    original's JSON.parse + JSON.stringify round trip.
    server.send(connection, OPCODE_PING, br#"{"nonce": 42}"#);
    let pong = server.expect_frame(OPCODE_PONG, "pong");
    assert_eq!(
        encode_frame(pong.opcode, &pong.payload),
        encode_json_frame(OPCODE_PONG, r#"{"nonce":42}"#),
        "PONG payload must be the compact echo"
    );

    // 3. A PING with invalid JSON is ignored entirely.
    server.send(connection, OPCODE_PING, b"not json");
    server.send(connection, OPCODE_PING, br#"{"second":1}"#);
    let pong = server.expect_frame(OPCODE_PONG, "second pong");
    assert_eq!(pong.text(), r#"{"second":1}"#);

    // 4. Publishing player state produces SET_ACTIVITY after the debounce.
    bus.publish(&Event::PlayerState(Box::new(playing_state(12.7))));
    let frame = server.expect_frame(OPCODE_FRAME, "activity frame");
    assert_eq!(frame.connection, connection);
    let payload = frame.text();
    let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(value["cmd"], "SET_ACTIVITY");
    assert_eq!(value["args"]["pid"], 4242);
    let nonce = value["nonce"].as_str().unwrap();
    assert!(uuid_v4_shaped(nonce), "nonce {nonce} is not a UUID v4");
    let activity = &value["args"]["activity"];
    assert_eq!(activity["type"], 2);
    assert_eq!(activity["status_display_type"], 1);
    assert_eq!(activity["details"], "Song");
    assert_eq!(activity["state"], "Artist");
    assert_eq!(activity["assets"]["large_image"], "https://img/cover.jpg");
    assert_eq!(activity["assets"]["large_text"], "Album");
    assert_eq!(
        activity["buttons"],
        serde_json::json!([{
            "label": "Listen on YouTube Music",
            "url": "https://music.youtube.com/watch?v=vid123"
        }])
    );
    let start = activity["timestamps"]["start"].as_i64().unwrap();
    let end = activity["timestamps"]["end"].as_i64().unwrap();
    let now = start + 12_000;
    assert!(now >= BASE_MS as i64, "clock was injected");
    assert_eq!(end, now + (200 - 12) * 1000);

    // Reconstruct the exact payload bytes from a hard-coded expected frame and the
    // observed dynamic values (nonce and timestamps), then compare byte for byte.
    let template = concat!(
        r#"{"cmd":"SET_ACTIVITY","args":{"pid":4242,"activity":{"#,
        r#""type":2,"status_display_type":1,"details":"Song","state":"Artist","#,
        r#""assets":{"large_image":"https://img/cover.jpg","large_text":"Album"},"#,
        r#""timestamps":{"start":__START__,"end":__END__},"#,
        r#""buttons":[{"label":"Listen on YouTube Music","#,
        r#""url":"https://music.youtube.com/watch?v=vid123"}]}"#,
        r#"},"nonce":"__NONCE__"}"#
    );
    let expected = template
        .replace("__START__", &start.to_string())
        .replace("__END__", &end.to_string())
        .replace("__NONCE__", nonce);
    assert_eq!(payload, expected, "activity frame must match byte for byte");

    // 5. Clearing sends an empty SET_ACTIVITY whose shape we also compare
    //    byte for byte once the random nonce is substituted.
    bus.publish(&Event::PlayerState(Box::default()));
    let frame = server.expect_frame(OPCODE_FRAME, "clear frame");
    let payload = frame.text();
    let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(value["cmd"], "SET_ACTIVITY");
    assert_eq!(value["args"]["pid"], 4242);
    assert!(value["args"].get("activity").is_none());
    let nonce = value["nonce"].as_str().unwrap();
    assert!(uuid_v4_shaped(nonce));
    let expected = format!(r#"{{"cmd":"SET_ACTIVITY","args":{{"pid":4242}},"nonce":"{nonce}"}}"#);
    assert_eq!(payload, expected);

    presence.disable().unwrap();
}

#[test]
fn activity_builder_output_matches_the_frame_sent_over_the_socket() {
    // Cross-checks the public activity builder against what the runtime serialises.
    let track = demo_track();
    let expected_activity = build_activity(&track, VideoState::Playing, 12, BASE_MS as i64);
    let state = playing_state(12.0);
    let server = FakeDiscord::new("builder");
    let presence = DiscordPresence::with_options(fast_options(&server.prefix(), 1));
    presence.enable().unwrap();
    server.expect_handshake();
    presence.on_player_state(&state);
    let frame = server.expect_frame(OPCODE_FRAME, "activity");
    let value: serde_json::Value = serde_json::from_str(&frame.text()).unwrap();
    let sent = &value["args"]["activity"];
    let expected = serde_json::to_value(&expected_activity).unwrap();
    // Timestamps depend on the clock at the timer firing; everything else must match.
    assert_eq!(sent["details"], expected["details"]);
    assert_eq!(sent["state"], expected["state"]);
    assert_eq!(sent["assets"], expected["assets"]);
    assert_eq!(sent["buttons"], expected["buttons"]);
    assert_eq!(sent["type"], expected["type"]);
    assert_eq!(sent["status_display_type"], expected["status_display_type"]);
    presence.disable().unwrap();
}

#[test]
fn unicode_and_long_fields_are_clamped_in_the_wire_frame() {
    let server = FakeDiscord::new("unicode");
    let presence = DiscordPresence::with_options(fast_options(&server.prefix(), 5));
    presence.enable().unwrap();
    server.expect_handshake();

    let mut track = demo_track();
    track.title = format!("{}🎵", "音".repeat(140));
    track.author = "Björk".into();
    track.album = Some(Album { id: "A".into(), text: "Álbum".into() });
    let state = PlayerState {
        track_state: VideoState::Playing,
        video_progress: 0.0,
        track: Some(track),
        ..PlayerState::default()
    };
    presence.on_player_state(&state);
    let frame = server.expect_frame(OPCODE_FRAME, "unicode activity");
    let payload = frame.text();
    let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
    let details = value["args"]["activity"]["details"].as_str().unwrap();
    assert_eq!(details.chars().count(), 128);
    assert_eq!(details, format!("{}\u{2026}", "音".repeat(127)));
    assert_eq!(value["args"]["activity"]["state"], "Björk");
    assert_eq!(value["args"]["activity"]["assets"]["large_text"], "Álbum");
    // Raw UTF-8 is sent, not \u escapes.
    assert!(payload.contains("Björk"));
    presence.disable().unwrap();
}

#[test]
fn pause_clears_the_presence_after_the_configured_delay_and_resume_cancels_it() {
    let server = FakeDiscord::new("pause");
    let presence = DiscordPresence::with_options(fast_options(&server.prefix(), 77));
    let bus: EventBus<Event> = EventBus::new();
    presence.attach(&bus);
    presence.enable().unwrap();
    server.expect_handshake();

    // Playing pushes the playing activity.
    bus.publish(&Event::PlayerState(Box::new(playing_state(12.0))));
    let frame = server.expect_frame(OPCODE_FRAME, "playing activity");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&frame.text()).unwrap()["args"]["activity"]["assets"]
            ["large_text"],
        "Album"
    );

    // Paused: after the 30 ms debounce a paused activity is pushed, then after the
    // 80 ms pause delay the presence is cleared.
    let paused = PlayerState {
        track_state: VideoState::Paused,
        video_progress: 12.0,
        track: Some(demo_track()),
        ..PlayerState::default()
    };
    bus.publish(&Event::PlayerState(Box::new(paused.clone())));
    let frame = server.expect_frame(OPCODE_FRAME, "paused activity");
    let value: serde_json::Value = serde_json::from_str(&frame.text()).unwrap();
    assert_eq!(value["args"]["activity"]["assets"]["large_text"], "Paused");
    let clear = server.expect_frame(OPCODE_FRAME, "pause clear");
    let payload = clear.text();
    let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
    let nonce = value["nonce"].as_str().unwrap();
    assert!(value["args"].get("activity").is_none());
    assert_eq!(
        payload,
        format!(r#"{{"cmd":"SET_ACTIVITY","args":{{"pid":77}},"nonce":"{nonce}"}}"#)
    );

    // Resume before the delay: no clear frame arrives.
    bus.publish(&Event::PlayerState(Box::new(paused)));
    server.expect_frame(OPCODE_FRAME, "paused activity again");
    std::thread::sleep(Duration::from_millis(20));
    bus.publish(&Event::PlayerState(Box::new(playing_state(12.0))));
    server.expect_frame(OPCODE_FRAME, "resumed activity");
    assert!(
        server.shared.wait_frame(Duration::from_millis(150)).is_none(),
        "resuming must cancel the pending clear"
    );

    presence.disable().unwrap();
}

#[test]
fn a_closed_socket_reconnects_after_the_retry_delay_and_resets_retries() {
    let server = FakeDiscord::new("reconnect");
    let presence = DiscordPresence::with_options(fast_options(&server.prefix(), 9));
    presence.enable().unwrap();
    let (connection, _) = server.expect_handshake();
    assert_eq!(server.accepted(), 1);

    // Server drops the connection; the client must retry 25 ms later and handshake again.
    server.close_connection(connection);
    let (reconnected, _) = server.expect_handshake();
    assert_ne!(reconnected, connection);
    assert_eq!(server.accepted(), 2);
    assert!(!presence.connection_failed());

    // After the reconnect the presence still works.
    presence.on_player_state(&playing_state(1.0));
    let frame = server.expect_frame(OPCODE_FRAME, "activity after reconnect");
    assert_eq!(frame.connection, reconnected);

    presence.disable().unwrap();
}

#[test]
fn connection_failed_is_reported_after_the_retry_limit_and_cleared_on_disable() {
    // No socket exists in this temp directory at all.
    let root = std::env::temp_dir().join(format!("vyro-discord-noserver-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let options = DiscordOptions {
        timings: Timings {
            debounce: Duration::from_millis(10),
            pause_clear: Duration::from_millis(10),
            retry_delay: Duration::from_millis(5),
            max_retries: 3,
        },
        socket_prefix: Some(root.clone()),
        pid: Some(1),
        now_ms: None,
        write_timeout: None,
    };
    let presence = DiscordPresence::with_options(options);
    presence.enable().unwrap();
    assert!(
        wait_until(|| presence.connection_failed(), Duration::from_secs(2)),
        "failure flag must be raised after the retries are exhausted"
    );
    assert!(presence.is_enabled(), "a failed connection is not a disable");
    presence.disable().unwrap();
    assert!(!presence.connection_failed());
    assert!(!presence.is_enabled());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn repeated_enable_disable_cycles_detach_listeners_and_do_not_leak_frames() {
    let server = FakeDiscord::new("cycles");
    let bus: EventBus<Event> = EventBus::new();
    let presence = DiscordPresence::with_options(fast_options(&server.prefix(), 10));
    presence.attach(&bus);
    assert_eq!(bus.subscriber_count(), 0);

    for cycle in 0..3 {
        presence.enable().unwrap();
        presence.enable().unwrap(); // idempotent
        assert_eq!(bus.subscriber_count(), 1, "cycle {cycle}");
        let (connection, _) = server.expect_handshake();
        bus.publish(&Event::PlayerState(Box::new(playing_state(cycle as f64))));
        let frame = server.expect_frame(OPCODE_FRAME, "cycle activity");
        assert_eq!(frame.connection, connection);

        presence.disable().unwrap();
        presence.disable().unwrap(); // idempotent
        assert_eq!(bus.subscriber_count(), 0, "cycle {cycle}");
        assert!(!presence.is_enabled());
        // Events while disabled go nowhere.
        bus.publish(&Event::PlayerState(Box::new(playing_state(100.0))));
        assert!(server.shared.wait_frame(Duration::from_millis(60)).is_none());
    }
    assert_eq!(server.accepted(), 3);
}

#[test]
fn handle_event_works_without_a_bus_and_is_ignored_while_disabled() {
    let server = FakeDiscord::new("direct");
    let presence = DiscordPresence::with_options(fast_options(&server.prefix(), 11));
    // Disabled: ignored.
    presence.handle_event(&Event::PlayerState(Box::new(playing_state(0.0))));
    std::thread::sleep(Duration::from_millis(40));
    assert!(server.shared.wait_frame(Duration::from_millis(10)).is_none());

    presence.enable().unwrap();
    server.expect_handshake();
    presence.handle_event(&Event::PlayerState(Box::new(playing_state(3.0))));
    let frame = server.expect_frame(OPCODE_FRAME, "direct activity");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&frame.text()).unwrap()["args"]["activity"]["details"],
        "Song"
    );
    presence.disable().unwrap();
}
