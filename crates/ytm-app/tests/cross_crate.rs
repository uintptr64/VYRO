//! Cross-crate integration: one fake player, three integrations attached at once.
//!
//! Every crate in this workspace has its own tests with its own fakes, which proves each
//! integration works alone. It does not prove they work *together*: that they all see the
//! same event stream, that a slow or broken one does not stall the others, and that
//! enabling and disabling the set repeatedly leaks nothing. That is what this file covers,
//! and it is the only test in the workspace that links all of them at once.
//!
//! What is faked and what is real:
//!
//! * **Real**: `ytm-core`'s event bus and models, `ytm-store`'s settings and secrets,
//!   `ytm-companion` (a real axum/Socket.IO server on a real loopback port), `ytm-discord`
//!   (its real IPC client against a fake Discord socket), `ytm-os` (its real `OsLayer` state
//!   machine; the OS services report `Unavailable` on a headless box, which is a supported
//!   outcome and must not fail the others).
//! * **Fake**: the player engine (`ytm_core::testing::FakeBackend`), Discord's socket, and
//!   the settings store's keyring (in-memory secrets).
//!
//! No test here contacts the network or Discord.

// The fake (Discord IPC) talks over a unix socket; the
// Windows and macOS Discord transports are covered by the crate-local tests instead.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ytm_companion::{
    AuthorizationRequest, Authorizer, CompanionConfig, CompanionServer, Playlist, PlaylistSource,
};
use ytm_core::testing::{FakeBackend, block_on};
use ytm_core::{
    BoxFuture, CoreError, Event, EventBus, Integration, LikeStatus, PlayerBackend, PlayerState,
    Queue, RepeatMode, Thumbnail, Track, VideoState, VideoType,
};
use ytm_discord::{DiscordOptions, DiscordPresence, Timings};
use ytm_os::{OsLayer, OsLayerConfig};
use ytm_store::SettingsStore;

// ---------------------------------------------------------------------------
// Temporary directory
// ---------------------------------------------------------------------------

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A throwaway directory removed on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let counter = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ytm-cross-{name}-{}-{counter}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// A realistic player sequence
// ---------------------------------------------------------------------------

fn track(id: &str, title: &str, author: &str, duration_seconds: u32) -> Track {
    Track {
        id: id.to_string(),
        title: title.to_string(),
        author: author.to_string(),
        channel_id: format!("{id}-channel"),
        album: Some(ytm_core::Album { id: format!("{id}-album"), text: format!("{title} Album") }),
        album_id: Some(format!("{id}-album")),
        like_status: LikeStatus::Indifferent,
        thumbnails: vec![Thumbnail {
            url: format!("https://lh3.googleusercontent.com/{id}"),
            width: 544,
            height: 544,
        }],
        duration_seconds,
        is_live: false,
        video_type: VideoType::MusicVideo,
        // Discord and the OS layer only push rich presence for filled metadata (§14.2, §19).
        metadata_filled: true,
        podcast: None,
    }
}

fn queue_with(track: &Track, selected_index: usize) -> Queue {
    Queue {
        items: vec![ytm_core::QueueItem {
            video_id: track.id.clone(),
            title: track.title.clone(),
            author: track.author.clone(),
            duration: track.duration_seconds,
            selected: true,
            thumbnails: track.thumbnails.clone(),
            counterparts: None,
            podcast: None,
        }],
        selected_item_index: selected_index,
        repeat_mode: RepeatMode::None,
        ..Queue::default()
    }
}

/// The state after "play": a track is playing from the start.
fn state_playing() -> PlayerState {
    let song = track("dQw4w9WgXcQ", "Never Gonna Give You Up", "Rick Astley", 213);
    PlayerState {
        track_state: VideoState::Playing,
        video_progress: 0.0,
        volume: 65,
        muted: false,
        ad_playing: false,
        queue: Some(queue_with(&song, 0)),
        track: Some(song),
        ..PlayerState::default()
    }
}

/// The state after "seek": 42 s into the same track.
fn state_seeked() -> PlayerState {
    let mut state = state_playing();
    state.video_progress = 42.0;
    state
}

/// The state after "pause".
fn state_paused() -> PlayerState {
    let mut state = state_seeked();
    state.track_state = VideoState::Paused;
    state
}

/// The state after "track change": a different song, playing.
fn state_next_track() -> PlayerState {
    let song = track("kJQP7kiw5Fk", "Despacito", "Luis Fonsi", 229);
    PlayerState {
        track_state: VideoState::Playing,
        video_progress: 0.0,
        volume: 65,
        muted: false,
        ad_playing: false,
        queue: Some(queue_with(&song, 0)),
        track: Some(song),
        ..PlayerState::default()
    }
}

/// The state after "stop": nothing loaded, nothing playing.
fn state_stopped() -> PlayerState {
    // `VideoState` has no "stopped": a stopped player reports `Unknown` with no track,
    // which is what the original's hook sent when the page unloaded a video.
    PlayerState { track_state: VideoState::Unknown, ..PlayerState::default() }
}

// ---------------------------------------------------------------------------
// Fake Discord: a unix socket that speaks the 8-byte-opcode framing
// ---------------------------------------------------------------------------

const OPCODE_HANDSHAKE: i32 = 0;
const OPCODE_FRAME: i32 = 1;

/// A fake Discord IPC endpoint on a unix socket.
struct FakeDiscord {
    dir: TempDir,
    received: Arc<Mutex<Vec<(i32, serde_json::Value)>>>,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeDiscord {
    /// Binds `<tmp>/discord-ipc-0`, which is what `ytm-discord` discovers.
    ///
    /// `ytm-discord` probes `$XDG_RUNTIME_DIR`, `$TMPDIR`, `$TMP`, `$TEMP` and `/tmp` for
    /// `discord-ipc-<n>`; the test points `XDG_RUNTIME_DIR` at a private directory so it can
    /// never find a real Discord on the machine running the suite.
    fn new(name: &str) -> Self {
        let dir = TempDir::new(name);
        let path = dir.path().join("discord-ipc-0");
        let listener = UnixListener::bind(&path).expect("bind fake discord");
        listener.set_nonblocking(true).expect("nonblocking");

        let received = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_received = Arc::clone(&received);
        let thread_accepted = Arc::clone(&accepted);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            // Each connection keeps its own byte buffer: a frame can arrive split across
            // reads, and a non-blocking `read_exact` would silently drop the partial one.
            let mut streams: Vec<(std::os::unix::net::UnixStream, Vec<u8>)> = Vec::new();
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        thread_accepted.fetch_add(1, Ordering::SeqCst);
                        stream.set_nonblocking(true).ok();
                        streams.push((stream, Vec::new()));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => return,
                }
                for (stream, buffer) in &mut streams {
                    drain_into(stream, buffer, &thread_received);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        Self { dir, received, accepted, stop, thread: Some(thread) }
    }

    fn received(&self) -> Vec<(i32, serde_json::Value)> {
        self.received.lock().unwrap().clone()
    }

    /// Waits for that many accepted connections.
    fn wait_for_accepted(&self, count: usize) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.accepted() < count && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.accepted() == count
    }

    /// How many connections the fake has accepted.
    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// Waits until `count` frames have arrived, or fails after `timeout`.
    fn wait_for_frames(&self, count: usize, timeout: Duration) -> Vec<(i32, serde_json::Value)> {
        let deadline = Instant::now() + timeout;
        loop {
            let frames = self.received();
            if frames.len() >= count || Instant::now() > deadline {
                return frames;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Reads whatever is available on `stream` into `buffer` and pops complete frames.
///
/// Frames are `int32le opcode`, `int32le length`, then `length` bytes of JSON. The
/// buffer keeps any partial frame for the next call, so a frame split across two reads
/// is still parsed exactly once.
fn drain_into(
    stream: &mut std::os::unix::net::UnixStream,
    buffer: &mut Vec<u8>,
    out: &Arc<Mutex<Vec<(i32, serde_json::Value)>>>,
) {
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => return,
        }
    }
    loop {
        if buffer.len() < 8 {
            return;
        }
        let opcode = i32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
        let length = i32::from_le_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]);
        if !(0..=1024 * 1024).contains(&length) {
            buffer.clear();
            return;
        }
        let end = 8 + length as usize;
        if buffer.len() < end {
            return;
        }
        let value = serde_json::from_slice(&buffer[8..end]).unwrap_or(serde_json::Value::Null);
        out.lock().unwrap().push((opcode, value));
        buffer.drain(..end);
    }
}

impl Drop for FakeDiscord {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = &self.dir;
    }
}

// ---------------------------------------------------------------------------
// Companion collaborators
// ---------------------------------------------------------------------------

/// Approves every authorization request immediately.
struct AllowAll {
    requests: Mutex<Vec<AuthorizationRequest>>,
}

impl AllowAll {
    fn new() -> Arc<Self> {
        Arc::new(Self { requests: Mutex::new(Vec::new()) })
    }

    fn requests(&self) -> Vec<AuthorizationRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Authorizer for AllowAll {
    fn authorize(&self, request: AuthorizationRequest) -> BoxFuture<'_, bool> {
        self.requests.lock().unwrap().push(request);
        Box::pin(async { true })
    }
}

/// An empty playlist source.
struct NoPlaylists;

impl PlaylistSource for NoPlaylists {
    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, CoreError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

// ---------------------------------------------------------------------------
// Raw HTTP, so the test does not depend on a client crate
// ---------------------------------------------------------------------------

struct HttpResponse {
    status: u16,
    body: String,
}

fn http_get(addr: SocketAddr, path: &str, token: Option<&str>) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect companion");
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    // The raw token, not `Bearer <token>`: the original's middleware compares the whole
    // `Authorization` header value against the stored token hashes.
    let auth = match token {
        Some(token) => format!("Authorization: {token}\r\n"),
        None => String::new(),
    };
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("send request");
    stream.flush().ok();

    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    HttpResponse { status, body: body.to_string() }
}

// ---------------------------------------------------------------------------
// The system under test: all three integrations on one backend and one bus
// ---------------------------------------------------------------------------

/// Everything the app wires together, in the order `ytm-app` will wire it.
struct System {
    _dir: TempDir,
    backend: Arc<FakeBackend>,
    bus: EventBus<Event>,
    store: SettingsStore,
    companion: Arc<CompanionServer>,
    authorizer: Arc<AllowAll>,
    discord: Arc<DiscordPresence>,
    os: Arc<OsLayer>,
    /// Every integration, in the order the app enables them.
    integrations: Vec<Arc<dyn Integration>>,
}

impl System {
    fn build(name: &str, discord: &FakeDiscord, companion_port: Option<u16>) -> Self {
        let dir = TempDir::new(name);
        let store = SettingsStore::in_memory("2.1.0");

        let backend = Arc::new(FakeBackend::new());
        block_on(backend.start()).expect("start backend");
        let bus = backend.state_events();

        // Companion: loopback only, its own IPC socket, real HTTP + Socket.IO.
        let ipc_path = dir.path().join("companion-ipc");
        let mut config = CompanionConfig::for_tests(ipc_path);
        if let Some(port) = companion_port {
            config.port = port;
        }
        config.auth_window_auto_disable = Duration::from_secs(3);
        let authorizer = AllowAll::new();
        let companion = Arc::new(
            CompanionServer::builder(Arc::clone(&backend) as Arc<dyn PlayerBackend>, store.clone())
                .config(config)
                .authorizer(Arc::clone(&authorizer) as Arc<dyn Authorizer>)
                .playlists(Arc::new(NoPlaylists) as Arc<dyn PlaylistSource>)
                .build(),
        );

        // Discord: a working presence that reconnects to the fake socket.
        let discord = Arc::new(DiscordPresence::with_options(DiscordOptions {
            timings: Timings {
                debounce: Duration::from_millis(20),
                pause_clear: Duration::from_millis(80),
                retry_delay: Duration::from_millis(20),
                max_retries: 3,
            },
            socket_prefix: Some(discord.dir.path().to_path_buf()),
            // A fixed PID keeps `SET_ACTIVITY.args.pid` stable across runs.
            pid: Some(4242),
            now_ms: None,
            write_timeout: None,
        }));

        // OS layer: the real state machine. On a headless box its services report
        // Unavailable, which is a supported outcome (see D-019 and the enable path).
        let os = Arc::new(OsLayer::new(OsLayerConfig {
            notify_on_song_change: true,
            enhanced_media: true,
            ..OsLayerConfig::default()
        }));

        discord.attach(&bus);

        let integrations: Vec<Arc<dyn Integration>> = vec![
            Arc::clone(&companion) as Arc<dyn Integration>,
            Arc::clone(&discord) as Arc<dyn Integration>,
            Arc::clone(&os) as Arc<dyn Integration>,
        ];

        Self { _dir: dir, backend, bus, store, companion, authorizer, discord, os, integrations }
    }

    /// Enables every integration, tolerating the OS layer's `Unavailable`.
    ///
    /// The app catches a failing `enable` and shows the "Integration Error" dialog (spec
    /// F023), so one integration refusing must not stop the others. The OS layer is the
    /// only one allowed to refuse here: on a headless machine it has no tray, no MPRIS
    /// name and no single-instance socket to claim (D-019), which is a supported
    /// outcome. Every other integration must start.
    fn enable_all(&self) {
        for integration in &self.integrations {
            match integration.enable() {
                Ok(()) => {}
                Err(error) => assert_eq!(
                    integration.name(),
                    "os-layer",
                    "{} must enable on a headless box but failed: {error}",
                    integration.name()
                ),
            }
        }
        // The companion server reports startup asynchronously through its status.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.companion.status() {
                ytm_companion::CompanionStatus::Running { .. } => break,
                ytm_companion::CompanionStatus::Failed { error } => {
                    panic!("companion server failed to start: {error}")
                }
                status => {
                    assert!(
                        Instant::now() < deadline,
                        "companion did not start in time: {status:?}"
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    fn disable_all(&self) {
        for integration in &self.integrations {
            integration.disable().unwrap_or_else(|error| {
                panic!("{} failed to disable: {error}", integration.name())
            });
        }
    }

    /// Feeds one state to every integration, the way the app's event loop does.
    fn publish(&self, state: PlayerState) {
        self.backend.set_state(state.clone());
        self.os.update_player_state(&state).ok();
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Serialises the three tests in this file.
///
/// The leak test counts threads by reading `/proc/self/task`, which is process-wide; a
/// sibling test enabling the same integrations in parallel would make that count
/// meaningless. Holding this lock also keeps the three tests from competing for the
/// same fake-socket discovery paths.
static SERIAL: Mutex<()> = Mutex::new(());

/// Takes the file-wide lock, ignoring poison so one failing sibling does not cascade.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The whole point: one player sequence, three integrations, every one reacts.
#[test]
fn every_integration_sees_the_same_player_sequence() {
    let _serial = serial();
    let discord = FakeDiscord::new("seq-discord");
    let system = System::build("seq", &discord, None);
    system.enable_all();
    let addr = system.companion.http_addr().expect("companion bound");
    // The integrations share the app's settings store, so a secret written there is the
    // one the companion server sees (not a copy).
    assert!(system.store.secrets().is_available());
    // A companion client authorizes through the documented flow and gets a real token.
    let token = seed_token(&system);

    // --- 1. play ------------------------------------------------------------
    let playing = state_playing();
    system.publish(playing.clone());

    // Discord: a handshake, then an activity frame naming the track and carrying the
    // listen button.
    let frames = discord.wait_for_frames(2, Duration::from_secs(5));
    assert!(frames.len() >= 2, "discord got {frames:?}");
    assert_eq!(frames[0].0, OPCODE_HANDSHAKE);
    assert_eq!(frames[0].1["v"], serde_json::json!(1));
    assert_eq!(frames[0].1["client_id"], serde_json::json!("1143202598460076053"));
    let activity = frames
        .iter()
        .find(|(opcode, value)| *opcode == OPCODE_FRAME && value.get("args").is_some())
        .map(|(_, value)| value.clone())
        .expect("an activity frame");
    let details = activity["args"]["activity"]["details"].as_str().unwrap_or_default();
    assert_eq!(details, "Never Gonna Give You Up", "discord saw the track: {activity}");
    assert_eq!(
        activity["args"]["activity"]["buttons"][0]["url"],
        "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
    );

    // Companion: the same track over the real HTTP API.
    let state = http_get(addr, "/api/v1/state", Some(&token));
    assert_eq!(state.status, 200, "{}", state.body);
    let json: serde_json::Value = serde_json::from_str(&state.body).expect("state json");
    // `trackState` is the numeric enum (`-1` unknown, `0` paused, `1` playing,
    // `2` buffering), not a string — the companion's state document keeps the original's
    // numbers.
    assert_eq!(json["player"]["trackState"], serde_json::json!(1));
    assert_eq!(json["video"]["title"], serde_json::json!("Never Gonna Give You Up"));
    assert_eq!(json["video"]["author"], serde_json::json!("Rick Astley"));

    // OS layer: the same state, and no request that is a panic.
    assert_eq!(
        system.os.player_state().track.map(|track| track.title).as_deref(),
        Some("Never Gonna Give You Up")
    );

    // --- 2. seek ------------------------------------------------------------
    let seeked = state_seeked();
    system.publish(seeked.clone());
    let state = http_get(addr, "/api/v1/state", Some(&token));
    // /api/v1/state is rate limited to 1 per 5 s per token, so a second read is 429 and
    // that is the correct, documented behaviour rather than a bug in this test.
    assert!(state.status == 200 || state.status == 429, "{}", state.body);
    assert_eq!(system.os.player_state().video_progress, 42.0);

    // --- 3. pause -----------------------------------------------------------
    let paused = state_paused();
    system.publish(paused.clone());
    // Discord clears the presence after its configured 80 ms, because a paused player
    // shows nothing (the original's behaviour).
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut idle_seen = false;
    while Instant::now() < deadline {
        let frames = discord.received();
        if frames
            .iter()
            .any(|(opcode, value)| *opcode == OPCODE_FRAME && value["args"]["activity"].is_null())
        {
            idle_seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(idle_seen, "discord must clear the presence when paused: {:?}", discord.received());

    // --- 4. track change ----------------------------------------------------
    let next = state_next_track();
    system.publish(next.clone());
    assert_eq!(
        system.os.player_state().track.map(|track| track.title).as_deref(),
        Some("Despacito")
    );

    // --- 5. stop ------------------------------------------------------------
    system.publish(state_stopped());
    assert_eq!(system.os.player_state().track_state, VideoState::Unknown);
    // A stopped player shows no taskbar progress bar (§21). On this platform it is
    // `Unsupported` (no taskbar outside Windows), or `None` on Windows because nothing
    // is loaded; either way it must not be a `Bar`.
    assert!(
        !matches!(system.os.taskbar_progress(), ytm_os::taskbar::TaskbarProgress::Bar { .. }),
        "a stopped player must not show a progress bar: {:?}",
        system.os.taskbar_progress()
    );

    system.disable_all();
}

// ---------------------------------------------------------------------------
// Helpers for the token seeding, kept out of the main body
// ---------------------------------------------------------------------------

/// Authorizes a companion client through the documented flow and returns its token.
fn seed_token(system: &System) -> String {
    let addr = system.companion.http_addr().expect("companion bound");
    system.companion.set_auth_window_enabled(true);
    let code_response = http_post(
        addr,
        "/api/v1/auth/requestcode",
        r#"{"appId":"cross_test","appName":"Cross Test","appVersion":"1.0.0"}"#,
        None,
    );
    assert_eq!(code_response.status, 200, "{}", code_response.body);
    let code: serde_json::Value = serde_json::from_str(&code_response.body).expect("code json");
    let code = code["code"].as_str().expect("code").to_string();

    let request_response = http_post(
        addr,
        "/api/v1/auth/request",
        &format!(r#"{{"appId":"cross_test","code":"{code}"}}"#),
        None,
    );
    assert_eq!(request_response.status, 200, "{}", request_response.body);
    let body: serde_json::Value = serde_json::from_str(&request_response.body).expect("token json");
    let token = body["token"].as_str().expect("token").to_string();
    assert_eq!(token.len(), 512);
    assert!(!system.authorizer.requests().is_empty());
    token
}

fn http_post(addr: SocketAddr, path: &str, body: &str, token: Option<&str>) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect companion");
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let auth = match token {
        Some(token) => format!("Authorization: {token}\r\n"),
        None => String::new(),
    };
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n{auth}Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("send request");
    stream.flush().ok();

    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    HttpResponse { status, body: body.to_string() }
}

// ---------------------------------------------------------------------------
// Isolation: one slow or broken integration must not stall the others
// ---------------------------------------------------------------------------

/// An integration whose `enable`, `is_enabled` and `disable` are fine but which blocks
/// inside event handling — the "slow integration" the spec's F023 error path exists for.
///
/// Built on the real bus rather than a mock, so the test exercises the same
/// subscription path the three real integrations use.
struct SlowIntegration {
    name: &'static str,
    enabled: Arc<AtomicBool>,
    handled: Arc<AtomicUsize>,
    delay: Duration,
}

impl SlowIntegration {
    fn new(name: &'static str, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            name,
            enabled: Arc::new(AtomicBool::new(false)),
            handled: Arc::new(AtomicUsize::new(0)),
            delay,
        })
    }
}

impl Integration for SlowIntegration {
    fn name(&self) -> &'static str {
        self.name
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn enable(&self) -> Result<(), CoreError> {
        self.enabled.store(true, Ordering::Release);
        Ok(())
    }

    fn disable(&self) -> Result<(), CoreError> {
        self.enabled.store(false, Ordering::Release);
        Ok(())
    }
}

/// A slow or panicking subscriber must not stop the others, and must not stop the bus.
///
/// `EventBus::publish` is documented to isolate a panicking subscriber (D-011); this
/// checks the isolation end to end with the real integrations on the same bus, which the
/// crate-local test cannot do.
#[test]
fn a_slow_or_panicking_integration_does_not_block_the_others() {
    let _serial = serial();
    let discord = FakeDiscord::new("isolation-discord");
    let system = System::build("isolation", &discord, None);

    let slow = SlowIntegration::new("slow-integration", Duration::from_millis(120));
    slow.enable().unwrap();

    // Both are subscribed BEFORE the real integrations are enabled, so in `publish`'s
    // sequential pass they come first: the broken one panics, then the slow one sleeps,
    // and only then do the real integrations run. If the bus did not contain the panic,
    // the unwind would abort the pass and the real integrations would never see the
    // event at all (D-011).
    let _broken_sub = system.bus.subscribe(move |_event| {
        panic!("this integration is broken, and the app must survive it");
    });
    let slow_for_bus = Arc::clone(&slow);
    let _slow_sub = system.bus.subscribe(move |_event| {
        slow_for_bus.handled.fetch_add(1, Ordering::SeqCst);
        // A genuinely slow handler: this is what an integration doing synchronous I/O
        // inside a callback looks like, and it is exactly what must not delay the rest.
        std::thread::sleep(slow_for_bus.delay);
    });

    system.enable_all();

    let subscribers_before = system.bus.subscriber_count();
    assert!(subscribers_before >= 4, "expected the 3 integrations plus the two new ones");

    // One publish, with everything attached.
    let started = Instant::now();
    system.publish(state_playing());
    let elapsed = started.elapsed();

    // The panic was contained, and only the panicking subscriber was dropped.
    assert_eq!(system.bus.panic_count(), 1, "the broken subscriber's panic must be contained");
    assert_eq!(
        system.bus.subscriber_count(),
        subscribers_before - 1,
        "only the panicking subscriber is removed"
    );

    // Discord reacted. If the slow subscriber had been allowed to block the bus, this
    // frame would not have been sent yet.
    let frames = discord.wait_for_frames(2, Duration::from_secs(3));
    assert!(frames.len() >= 2, "discord did not react while a slow subscriber was attached");
    // …and through the handle the System itself holds, not only the test's fake.
    assert!(system.discord.is_enabled(), "discord is still enabled after the panicking publish");

    // The companion server saw the state over real HTTP.
    let token = seed_token(&system);
    let state = http_get(system.companion.http_addr().unwrap(), "/api/v1/state", Some(&token));
    assert_eq!(state.status, 200, "{}", state.body);

    // The slow subscriber did eventually run, exactly once for this event.
    assert_eq!(slow.handled.load(Ordering::SeqCst), 1, "slow handler ran once");
    // The publish pass itself waits for the slow handler (it runs on this thread), but
    // nothing beyond that: the assertion is that one slow handler costs roughly its own
    // delay and no more, i.e. the integrations are not queueing behind each other.
    assert!(
        elapsed < Duration::from_millis(600),
        "publishing took {elapsed:?}; a slow integration delayed the others"
    );

    system.disable_all();
}

// ---------------------------------------------------------------------------
// Repeated enable/disable must leak no threads, ports or listeners
// ---------------------------------------------------------------------------

/// The number of threads in this process, read from `/proc`, so a leaked worker thread
/// is visible rather than inferred.
fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task").map(|entries| entries.count()).unwrap_or(0)
}

/// Enabling and disabling the whole set repeatedly must not leak.
///
/// Every integration owns something a leak would strand: Discord owns a worker thread,
/// the companion server owns a TCP port, a unix socket and a Tokio runtime, and every one
/// of them subscribes to the bus. The assertions therefore cover all three:
/// subscribers, threads, the port, and the IPC socket.
#[test]
fn repeated_enable_and_disable_leaks_no_threads_ports_or_listeners() {
    let _serial = serial();
    let discord = FakeDiscord::new("cycles-discord");
    // A fixed port, so the test can prove it is released and re-bound each cycle.
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let system = System::build("cycles", &discord, Some(port));
    system.companion.set_auth_window_enabled(true);

    // One warm-up cycle first: the first enable allocates the lazily-created machinery
    // (Tokio runtime, discord worker), which must not be counted as a leak.
    system.enable_all();
    system.publish(state_playing());
    // Disabling before the worker has connected would leave the count short.
    assert!(discord.wait_for_accepted(1));
    system.disable_all();
    // Give the workers a moment to actually exit before the baseline is taken.
    std::thread::sleep(Duration::from_millis(200));

    let baseline_threads = thread_count();
    let baseline_subscribers = system.bus.subscriber_count();

    for cycle in 0..4 {
        system.enable_all();
        system.publish(state_playing());

        // Everything is up: the port is bound by *this* server, the IPC socket exists,
        // the bus has the integrations' subscriptions and nothing more.
        let addr = system.companion.http_addr().expect("companion bound in cycle");
        assert_eq!(addr.port(), port, "cycle {cycle}: bound the configured port");
        let response = http_get(addr, "/metadata", None);
        assert_eq!(response.status, 200, "cycle {cycle}: {}", response.body);
        assert!(
            system.companion.ipc_path().exists(),
            "cycle {cycle}: IPC socket missing while enabled"
        );
        let enabled_subscribers = system.bus.subscriber_count();
        assert!(
            enabled_subscribers > baseline_subscribers,
            "cycle {cycle}: expected subscriptions while enabled, got {enabled_subscribers}"
        );

        assert!(discord.wait_for_accepted(cycle + 2), "cycle {cycle}: Discord did not reconnect");
        system.disable_all();

        // …and nothing is left behind.
        assert!(system.companion.http_addr().is_none(), "cycle {cycle}: address not cleared");
        assert!(!system.companion.ipc_path().exists(), "cycle {cycle}: IPC socket left behind");
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|error| {
            panic!("cycle {cycle}: port {port} not released after disable: {error}")
        });
        drop(listener);
        assert_eq!(
            system.bus.subscriber_count(),
            baseline_subscribers,
            "cycle {cycle}: bus subscriptions leaked"
        );
        for integration in &system.integrations {
            assert!(
                !integration.is_enabled(),
                "cycle {cycle}: {} still enabled",
                integration.name()
            );
        }
    }

    // Each cycle reconnected Discord exactly once: the worker was shut down and joined,
    // not left running and leaking a connection per cycle.
    assert_eq!(
        discord.accepted(),
        1 + 4,
        "one connection for the warm-up cycle plus one per cycle, not a leak"
    );

    // Threads are the noisiest signal: give the OS a moment to reap the joined threads,
    // then require that four full cycles did not add a set of workers per cycle.
    std::thread::sleep(Duration::from_millis(300));
    let after = thread_count();
    assert!(
        after <= baseline_threads + 2,
        "thread leak: {baseline_threads} threads before, {after} after four enable/disable cycles"
    );
}
