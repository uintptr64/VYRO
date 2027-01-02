//! Integration tests for the native audio engine using local fake servers and
//! synthetic sessions. No request leaves the machine and no real credentials are
//! used.

#![allow(clippy::field_reassign_with_default)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ytm_api::Session;
use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget, QueueAddRequest};
use ytm_core::models::{PlayerState, Queue, QueueItem, RepeatMode, Track, VideoState};
use ytm_native_audio::NativeAudioEngine;
use ytm_native_audio::backend::NativeAudioBackend;
use ytm_native_audio::check::{CheckOptions, LongCheck, run_long_check, run_native_check};
use ytm_native_audio::config::{AccountMode, NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::error::{FailureReason, NativeAudioError, ResolutionError};
use ytm_native_audio::fallback::{FallbackRequest, RecordingHandoff};
use ytm_native_audio::http::{Http, with_cancel_token};
use ytm_native_audio::premium::{
    PremiumResolver, PremiumRoute, PremiumStatus, PreparingSolver, TRIES,
};
use ytm_native_audio::resolver::{
    AudioCodec, InnerTubeResolver, ResolveRequest, ResolvedStream, StaticResolver, StreamResolver,
};
use ytm_native_audio::script::{
    PlayerScript, ScriptError, ScriptSolver, Solutions, StaticScriptSolver,
};
use ytm_native_audio::sink::map_channels;

const TONE_WEBM: &[u8] = include_bytes!("fixtures/tone_1s.webm");
/// The same tone written as a live stream: no Cues at the end, so opening it
/// needs only its first bytes (a partial stream can still start playing).
const TONE_STREAMING_WEBM: &[u8] = include_bytes!("fixtures/tone_1s_streaming.webm");
const TONE_M4A: &[u8] = include_bytes!("fixtures/tone_1s.m4a");

#[derive(Clone, Debug)]
struct Recorded {
    headers: HashMap<String, String>,
    body: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlayerMode {
    Ok,
    BotCheck,
    CipherOnly,
    AgeRestricted,
    NChallenge,
    Attestation,
    ThrottleOnce,
    ExpireFirstMedia,
    ExpireAllMedia,
    ExpireMidMedia,
    DropFirstMedia,
    FirstClientNoFormats,
    NoFormats,
    DrmOnly,
    Premium,
    PremiumExpired,
    SignInAgain,
    ServerError,
    /// Premium, after one server error.
    PremiumAfterError,
    /// Premium, and the media server refuses every address.
    PremiumRefused,
    /// Premium and standard formats in one reply.
    PremiumAndStandard,
    /// A podcast episode: ordinary formats only.
    Episode,
    /// A third of the song arrives, then every media request is refused.
    RefusedMidway,
    /// A live stream offered as an HLS master/media playlist and segments.
    LiveHls,
    /// A live stream offered only as a live adaptive audio format.
    LiveAdaptive,
    /// The player request itself is refused with HTTP 403.
    Forbidden,
}

struct FakeState {
    mode: PlayerMode,
    player_requests: Vec<Recorded>,
    media_requests: Vec<Recorded>,
    visitor_requests: usize,
    throttled: bool,
    media_failures_left: u32,
    drop_first: bool,
    bot_check_for: Option<String>,
    visitor_delay_ms: u64,
}

struct FakeServer {
    addr: SocketAddr,
    state: Arc<Mutex<FakeState>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeServer {
    fn start(mode: PlayerMode) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let state = Arc::new(Mutex::new(FakeState {
            mode,
            player_requests: Vec::new(),
            media_requests: Vec::new(),
            visitor_requests: 0,
            throttled: false,
            media_failures_left: 1,
            drop_first: true,
            bot_check_for: None,
            visitor_delay_ms: 0,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let state = Arc::clone(&thread_state);
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, state, addr);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { addr, state, stop, handle: Some(handle) }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn counts(&self) -> (usize, usize, usize) {
        let state = self.state.lock().unwrap();
        (state.visitor_requests, state.player_requests.len(), state.media_requests.len())
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<FakeState>>,
    addr: SocketAddr,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length: usize =
        headers.get("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body_text = String::from_utf8_lossy(&body).into_owned();
    let recorded = Recorded { headers: headers.clone(), body: body_text.clone() };

    if method == "POST" && path.starts_with("/youtubei/v1/visitor_id") {
        let delay = {
            let mut locked = state.lock().unwrap();
            locked.visitor_requests += 1;
            locked.visitor_delay_ms
        };
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        let json = r#"{"responseContext":{"visitorData":"test-visitor"}}"#;
        write_response(&mut stream, 200, "application/json", json.as_bytes())?;
        return Ok(());
    }
    if method == "POST" && path.starts_with("/youtubei/v1/player") {
        let mode = {
            let mut state = state.lock().unwrap();
            state.player_requests.push(recorded);
            state.mode
        };
        let requested_video = serde_json::from_str::<serde_json::Value>(&body_text)
            .ok()
            .and_then(|value| value["videoId"].as_str().map(str::to_owned))
            .unwrap_or_default();
        if mode == PlayerMode::Ok
            && state
                .lock()
                .unwrap()
                .bot_check_for
                .as_deref()
                .is_some_and(|id| id == requested_video)
        {
            let json = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you\u2019re not a bot"}}"#;
            write_response(&mut stream, 200, "application/json", json.as_bytes())?;
            return Ok(());
        }
        if mode == PlayerMode::NoFormats
            || (mode == PlayerMode::FirstClientNoFormats
                && body_text.contains("\"clientName\":\"VISIONOS\""))
        {
            let json =
                r#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[]}}"#;
            write_response(&mut stream, 200, "application/json", json.as_bytes())?;
            return Ok(());
        }
        if mode == PlayerMode::SignInAgain {
            let json =
                r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Please sign in"}}"#;
            write_response(&mut stream, 200, "application/json", json.as_bytes())?;
            return Ok(());
        }
        if mode == PlayerMode::PremiumAfterError {
            let mut state = state.lock().unwrap();
            if !state.throttled {
                state.throttled = true;
                drop(state);
                write_response(&mut stream, 500, "application/json", b"{}")?;
                return Ok(());
            }
        }
        if mode == PlayerMode::ServerError {
            write_response(&mut stream, 500, "application/json", b"{}")?;
            return Ok(());
        }
        if mode == PlayerMode::DrmOnly {
            let json = r#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[{"itag":251,"mimeType":"audio/webm; codecs=\"opus\"","url":"https://rr1.googlevideo.com/x","drmFamilies":["WIDEVINE"],"drmTrackType":"AUDIO"}]}}"#;
            write_response(&mut stream, 200, "application/json", json.as_bytes())?;
            return Ok(());
        }
        if body_text.contains("slow-next") {
            std::thread::sleep(Duration::from_secs(5));
        }
        let mode = match mode {
            PlayerMode::FirstClientNoFormats | PlayerMode::RefusedMidway => PlayerMode::Ok,
            PlayerMode::PremiumAfterError | PlayerMode::PremiumRefused => PlayerMode::Premium,
            other => other,
        };
        let json = match mode {
            PlayerMode::Premium
            | PlayerMode::PremiumExpired
            | PlayerMode::PremiumAfterError
            | PlayerMode::PremiumRefused => {
                let base = format!("http://{addr}");
                let expire = if mode == PlayerMode::PremiumExpired { 1 } else { 4_102_444_800u64 };
                serde_json::json!({
                    "playabilityStatus": {"status": "OK"},
                    "streamingData": {"adaptiveFormats": [{
                        "itag": 774,
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "url": format!("{base}/media.webm?video={requested_video}&expire={expire}"),
                        "contentLength": TONE_WEBM.len().to_string(),
                        "approxDurationMs": "1000",
                        "bitrate": 256000
                    }]}
                })
                .to_string()
            }
            PlayerMode::PremiumAndStandard => {
                let formats: Vec<_> = [774, 251]
                    .into_iter()
                    .map(|itag| {
                        serde_json::json!({
                            "itag": itag,
                            "mimeType": "audio/webm; codecs=\"opus\"",
                            "url": format!("http://{addr}/media.webm?itag={itag}"),
                            "contentLength": TONE_WEBM.len().to_string(),
                            "approxDurationMs": "1000",
                            "bitrate": if itag == 774 { 256_000 } else { 130_000 }
                        })
                    })
                    .collect();
                serde_json::json!({
                    "playabilityStatus": {"status": "OK"},
                    "streamingData": {"adaptiveFormats": formats}
                })
                .to_string()
            }
            PlayerMode::Episode => serde_json::json!({
                "playabilityStatus": {"status": "OK"},
                "videoDetails": {"musicVideoType": "MUSIC_VIDEO_TYPE_PODCAST_EPISODE"},
                "streamingData": {"adaptiveFormats": [{
                    "itag": 251,
                    "mimeType": "audio/webm; codecs=\"opus\"",
                    "url": format!("http://{addr}/media.webm?video={requested_video}"),
                    "contentLength": TONE_WEBM.len().to_string(),
                    "approxDurationMs": "10800000",
                    "bitrate": 130_000
                }]}
            })
            .to_string(),
            PlayerMode::Ok => {
                let video_id = requested_video;
                let base = format!("http://{addr}");
                serde_json::json!({
                    "responseContext": {"visitorData": "test-visitor"},
                    "playabilityStatus": {"status": "OK"},
                    "streamingData": {"adaptiveFormats": [
                        {
                            "itag": 251,
                            "mimeType": "audio/webm; codecs=\"opus\"",
                            "url": format!("{base}/media.webm?video={video_id}"),
                            "contentLength": TONE_WEBM.len().to_string(),
                            "approxDurationMs": "1000",
                            "bitrate": 32000,
                            "averageBitrate": 32000,
                            "audioTrack": {"id": "en.4", "audioIsDefault": true}
                        },
                        {
                            "itag": 140,
                            "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                            "url": format!("{base}/media.m4a?video={video_id}"),
                            "contentLength": TONE_M4A.len().to_string(),
                            "approxDurationMs": "1000",
                            "bitrate": 64000,
                            "averageBitrate": 64000,
                            "audioTrack": {"id": "en.4", "audioIsDefault": true}
                        }
                    ]}
                })
                .to_string()
            }
            PlayerMode::BotCheck => {
                r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you\u2019re not a bot"}}"#.to_owned()
            }
            PlayerMode::AgeRestricted => {
                r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm your age"}}"#.to_owned()
            }
            PlayerMode::CipherOnly => {
                let base = format!("http://{addr}");
                serde_json::json!({
                    "playabilityStatus": {"status": "OK"},
                    "streamingData": {"adaptiveFormats": [
                        {
                            "itag": 140,
                            "mimeType": "audio/mp4",
                            "signatureCipher": format!("s=abc&sp=sig&url={base}%2Fmedia.m4a"),
                            "contentLength": TONE_M4A.len().to_string(),
                        }
                    ]}
                })
                .to_string()
            }
            PlayerMode::Attestation => {
                r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Attestation token required"}}"#.to_owned()
            }
            PlayerMode::NChallenge => {
                let base = format!("http://{addr}");
                serde_json::json!({
                    "playabilityStatus": {"status": "OK"},
                    "streamingData": {"adaptiveFormats": [
                        {
                            "itag": 251,
                            "mimeType": "audio/webm; codecs=\"opus\"",
                            "url": format!("{base}/media.webm?n=abc"),
                            "contentLength": TONE_WEBM.len().to_string(),
                            "approxDurationMs": "1000",
                            "audioTrack": {"id": "en.4", "audioIsDefault": true}
                        }
                    ]}
                })
                .to_string()
            }
            PlayerMode::Forbidden => {
                stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                return Ok(());
            }
            PlayerMode::ThrottleOnce => {
                let mut state = state.lock().unwrap();
                if !state.throttled {
                    state.throttled = true;
                    drop(state);
                    let header = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(header.as_bytes())?;
                    return Ok(());
                }
                drop(state);
                r#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[]}}"#.to_owned()
            }
            PlayerMode::ExpireFirstMedia
            | PlayerMode::ExpireAllMedia
            | PlayerMode::ExpireMidMedia
            | PlayerMode::DropFirstMedia => {
                let base = format!("http://{addr}");
                serde_json::json!({
                    "playabilityStatus": {"status": "OK"},
                    "streamingData": {"adaptiveFormats": [
                        {
                            "itag": 251,
                            "mimeType": "audio/webm; codecs=\"opus\"",
                            "url": format!("{base}/media.webm"),
                            "contentLength": TONE_WEBM.len().to_string(),
                            "approxDurationMs": "1000",
                            "audioTrack": {"id": "en.4", "audioIsDefault": true}
                        }
                    ]}
                })
                .to_string()
            }
            PlayerMode::LiveHls => serde_json::json!({
                "playabilityStatus": {"status": "OK"},
                "videoDetails": {"isLive": true, "musicVideoType": "MUSIC_VIDEO_TYPE_UGC"},
                "streamingData": {
                    "hlsManifestUrl": format!("http://{addr}/live/master.m3u8")
                }
            })
            .to_string(),
            PlayerMode::LiveAdaptive => serde_json::json!({
                "playabilityStatus": {"status": "OK"},
                "videoDetails": {"isLive": true},
                "streamingData": {"adaptiveFormats": [{
                    "itag": 251,
                    "mimeType": "audio/webm; codecs=\"opus\"",
                    "url": format!("http://{addr}/media.webm?live=1"),
                    "bitrate": 128000,
                    "targetDurationSec": 5,
                    "audioTrack": {"id": "en.4", "audioIsDefault": true}
                }]}
            })
            .to_string(),
            PlayerMode::FirstClientNoFormats
            | PlayerMode::NoFormats
            | PlayerMode::DrmOnly
            | PlayerMode::SignInAgain
            | PlayerMode::ServerError
            | PlayerMode::RefusedMidway => {
                unreachable!()
            }
        };
        write_response(&mut stream, 200, "application/json", json.as_bytes())?;
        return Ok(());
    }
    if method == "GET" && path.starts_with("/live/") {
        state.lock().unwrap().media_requests.push(recorded);
        match path.as_str() {
            "/live/master.m3u8" => write_response(
                &mut stream,
                200,
                "application/vnd.apple.mpegurl",
                b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"opus\"\nmedia.m3u8\n",
            )?,
            "/live/media.m3u8" => write_response(
                &mut stream,
                200,
                "application/vnd.apple.mpegurl",
                b"#EXTM3U\n#EXT-X-TARGETDURATION:0.2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:1.0,\ntone.webm\n",
            )?,
            "/live/tone.webm" => write_response(&mut stream, 200, "audio/webm", TONE_WEBM)?,
            _ => write_response(&mut stream, 404, "text/plain", b"not found")?,
        }
        return Ok(());
    }
    if method == "GET" && (path.starts_with("/media.webm") || path.starts_with("/media.m4a")) {
        let mode = {
            let mut state = state.lock().unwrap();
            state.media_requests.push(recorded);
            state.mode
        };
        if matches!(mode, PlayerMode::ExpireAllMedia | PlayerMode::PremiumRefused) {
            write_response(&mut stream, 403, "text/plain", b"expired")?;
            return Ok(());
        }
        if mode == PlayerMode::RefusedMidway {
            if state.lock().unwrap().media_requests.len() > 1 {
                write_response(&mut stream, 403, "text/plain", b"refused")?;
                return Ok(());
            }
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/webm\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                TONE_STREAMING_WEBM.len() - 1,
                TONE_STREAMING_WEBM.len(),
                TONE_STREAMING_WEBM.len()
            );
            stream.write_all(header.as_bytes())?;
            stream.write_all(&TONE_STREAMING_WEBM[..TONE_STREAMING_WEBM.len() / 3])?;
            stream.flush()?;
            return Ok(());
        }
        if mode == PlayerMode::ExpireMidMedia {
            let count = state.lock().unwrap().media_requests.len();
            if count == 1 {
                // First connection breaks part-way through the track.
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/webm\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    TONE_WEBM.len() - 1,
                    TONE_WEBM.len(),
                    TONE_WEBM.len()
                );
                stream.write_all(header.as_bytes())?;
                stream.write_all(&TONE_WEBM[..TONE_WEBM.len() / 3])?;
                stream.flush()?;
                return Ok(());
            }
            if count == 2 {
                // Reconnect for the remaining bytes meets an expired URL, late
                // enough for a test to press Pause first.
                std::thread::sleep(Duration::from_millis(600));
                write_response(&mut stream, 403, "text/plain", b"expired")?;
                return Ok(());
            }
            // A refreshed URL works normally.
        }
        if mode == PlayerMode::ExpireFirstMedia {
            let mut state = state.lock().unwrap();
            if state.media_failures_left > 0 {
                state.media_failures_left -= 1;
                drop(state);
                write_response(&mut stream, 403, "text/plain", b"expired")?;
                return Ok(());
            }
        }
        let drop_this = if mode == PlayerMode::DropFirstMedia {
            let mut state = state.lock().unwrap();
            if state.drop_first {
                state.drop_first = false;
                true
            } else {
                false
            }
        } else {
            false
        };
        let data: &[u8] = if path.starts_with("/media.webm") { TONE_WEBM } else { TONE_M4A };
        let start: usize = headers
            .get("range")
            .and_then(|value| value.strip_prefix("bytes="))
            .and_then(|value| value.split('-').next())
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        if start >= data.len() {
            write_response(&mut stream, 416, "text/plain", b"range")?;
            return Ok(());
        }
        let body = &data[start..];
        let header = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len() - 1,
            data.len(),
            body.len()
        );
        stream.write_all(header.as_bytes())?;
        if drop_this {
            let cut = body.len().min(1200);
            stream.write_all(&body[..cut])?;
            stream.flush()?;
            return Ok(());
        }
        stream.write_all(body)?;
        return Ok(());
    }
    write_response(&mut stream, 404, "text/plain", b"not found")?;
    Ok(())
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        _ => "Status",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn test_config(server: &FakeServer, output: OutputConfig) -> NativeAudioConfig {
    let mut config = NativeAudioConfig::default();
    config.output = output;
    config.politeness = PolitenessConfig::for_tests();
    config.api_base_url = server.base_url();
    config.allow_insecure_loopback_tests = true;
    config
}

#[test]
fn signed_out_resolves_and_streams_without_cookies() {
    let server = FakeServer::start(PlayerMode::Ok);
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("v1")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    let metrics = backend.metrics();
    assert!(metrics.peak > 0.01, "peak {}", metrics.peak);
    assert!(metrics.non_silent_frames > 0);
    assert!(backend.last_failure().is_none());

    let state = server.state.lock().unwrap();
    let player = state.player_requests.first().expect("player request");
    assert!(!player.headers.contains_key("cookie"));
    assert!(!player.headers.contains_key("authorization"));
    let media = state.media_requests.first().expect("media request");
    assert!(!media.headers.contains_key("cookie"));
    assert!(!media.headers.contains_key("authorization"));
    assert!(media.headers.contains_key("range"));
    drop(state);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_live_hls_stream_plays_and_is_marked_live_without_seeking() {
    let server = FakeServer::start(PlayerMode::LiveHls);
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("live1")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    let metrics = backend.metrics();
    assert!(metrics.peak > 0.01, "peak {}", metrics.peak);
    assert!(backend.last_failure().is_none(), "{:?}", backend.last_failure());
    let state = backend.state();
    let track = state.track.expect("live track");
    assert!(track.is_live, "the live track must carry the live flag");
    assert_eq!(track.duration_seconds, 0);

    // A live stream cannot be seeked: the position keeps moving instead of jumping.
    let before = backend.metrics().position_ms;
    block_on(backend.execute(Command::SeekTo(0.25))).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert!(backend.metrics().position_ms >= before, "live seek must not rewind");

    // The master playlist, media playlist and media segment were all fetched
    // without credentials or a Range header.
    let state = server.state.lock().unwrap();
    assert!(state.media_requests.len() >= 3, "expected playlists and segment");
    assert!(state.media_requests.iter().all(|request| {
        !request.headers.contains_key("cookie")
            && !request.headers.contains_key("authorization")
            && !request.headers.contains_key("range")
    }));
    drop(state);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_live_stream_with_only_segmented_adaptive_audio_is_not_fetched_like_a_song() {
    let server = FakeServer::start(PlayerMode::LiveAdaptive);
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("live2")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.last_failure().is_some()));
    assert!(server.state.lock().unwrap().media_requests.is_empty());
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn signed_in_attaches_cookies_only_to_youtube_api_and_never_logs_them() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::Session;
    config.session = Some(
        Session::from_cookie_header("SAPISID=super-secret-test-value; SID=another-secret")
            .with_auth_user(0)
            .with_visitor_data("test-visitor"),
    );
    let debug = format!("{config:?}");
    assert!(!debug.contains("super-secret"));
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("v2")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    assert!(backend.last_failure().is_none());
    assert!(backend.stop_message().is_none());

    let state = server.state.lock().unwrap();
    let player = state.player_requests.first().expect("player request");
    let cookie = player.headers.get("cookie").expect("cookie on API request");
    assert!(cookie.contains("SAPISID=super-secret-test-value"));
    let auth = player.headers.get("authorization").expect("authorization header");
    assert!(auth.starts_with("SAPISIDHASH "));
    assert_eq!(player.headers.get("x-goog-authuser").map(String::as_str), Some("0"));
    // Media requests never carry credentials.
    let media = state.media_requests.first().expect("media request");
    assert!(!media.headers.contains_key("cookie"));
    assert!(!media.headers.contains_key("authorization"));
    drop(state);

    // Errors and notices never include the secret.
    let debug_backend = format!("{backend:?}");
    assert!(!debug_backend.contains("super-secret"));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn account_mode_switch_is_a_setting() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::SignedOut;
    config.session = Some(Session::from_cookie_header("SAPISID=secret-switch-test"));
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    // Signed-out mode must not send the session even though one is present.
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    {
        let state = server.state.lock().unwrap();
        let first = &state.player_requests[0];
        assert!(!first.headers.contains_key("cookie"));
        assert!(!first.headers.contains_key("authorization"));
    }
    // Switching the setting to Session makes the next resolution signed-in.
    backend.set_account_mode(AccountMode::Session);
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("b")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        server.state.lock().unwrap().player_requests.len() >= 2
    }));
    {
        let state = server.state.lock().unwrap();
        let second = &state.player_requests[1];
        assert!(second.headers.contains_key("cookie"));
    }
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn block_hands_off_to_web_player_and_stops_resolution() {
    let server = FakeServer::start(PlayerMode::BotCheck);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("blocked")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.fallback_count() >= 1));
    let failure = backend.last_failure().expect("typed failure");
    assert!(matches!(failure, NativeAudioError::Resolution(ResolutionError::BotCheck { .. })));
    assert!(backend.stop_message().unwrap().contains("not a bot"));
    let requests_after_block = server.counts();
    // A second play must hand off without any new network request.
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("blocked2")))).unwrap();
    assert!(wait_until(Duration::from_secs(2), || backend.fallback_count() >= 2));
    assert_eq!(server.counts(), requests_after_block);
    let handoffs = recorder.requests();
    assert_eq!(handoffs.len(), 2);
    assert!(handoffs[0].stopped);
    assert_eq!(handoffs[0].video_id, "blocked");
    assert_eq!(handoffs[1].error_label, "stopped");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn content_limit_falls_back_but_does_not_stop_everything() {
    let server = FakeServer::start(PlayerMode::AgeRestricted);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("age")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.fallback_count() >= 1));
    let handoffs = recorder.requests();
    assert_eq!(handoffs[0].error_label, "age_restricted");
    assert!(!handoffs[0].stopped);
    assert!(backend.stop_message().is_some());
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn cancelled_resolution_does_not_back_off_the_next_request() {
    let server = FakeServer::start(PlayerMode::Ok);
    server.state.lock().unwrap().visitor_delay_ms = 300;
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let cancel = Arc::new(AtomicBool::new(false));
    let first = {
        let resolver = Arc::clone(&resolver);
        let cancel = Arc::clone(&cancel);
        let request = ResolveRequest {
            video_id: "cancelled".to_owned(),
            mode: AccountMode::SignedOut,
            session: None,
            cancel: Some(Arc::clone(&cancel)),
            quality: Default::default(),
        };
        std::thread::spawn(move || {
            with_cancel_token(Some(Arc::clone(&cancel)), || resolver.resolve(&request))
        })
    };
    assert!(wait_until(Duration::from_secs(2), || {
        server.state.lock().unwrap().visitor_requests >= 1
    }));
    cancel.store(true, Ordering::Relaxed);
    let first_result = first.join().unwrap();
    assert!(matches!(first_result, Err(NativeAudioError::Cancelled)), "{first_result:?}");
    server.state.lock().unwrap().visitor_delay_ms = 0;
    // Cancelling the previous track must not start a politeness back-off that
    // rejects the next track immediately.
    let next = ResolveRequest {
        video_id: "next".to_owned(),
        mode: AccountMode::SignedOut,
        session: None,
        cancel: None,
        quality: Default::default(),
    };
    let resolved = resolver.resolve(&next).expect("next resolve after a cancel");
    assert_eq!(resolved.video_id, "next");
}

#[test]
fn player_script_required_is_reported_per_track() {
    let server = FakeServer::start(PlayerMode::CipherOnly);
    let resolver = loopback_resolver(&server);
    let err = resolver.resolve(&signed_out("v")).unwrap_err();
    assert!(matches!(
        err,
        NativeAudioError::Resolution(ResolutionError::PlayerScriptRequired { .. })
    ));
    assert_eq!(err.reason(), FailureReason::YouTubeChanged);
    assert!(resolver.stop_message().is_none());
}

#[test]
fn repeated_server_errors_back_off_briefly() {
    let resolver =
        InnerTubeResolver::new("http://127.0.0.1:1", true, PolitenessConfig::for_tests());
    for _ in 0..3 {
        let error = resolver.resolve(&signed_out("v")).unwrap_err();
        assert_eq!(error.reason(), FailureReason::Network, "{error:?}");
        assert!(!matches!(error, NativeAudioError::Resolution(ResolutionError::Backoff { .. })));
    }
    assert!(matches!(
        resolver.resolve(&signed_out("v")).unwrap_err(),
        NativeAudioError::Resolution(ResolutionError::Backoff { .. })
    ));
}

#[test]
fn pause_seek_volume_queue_and_preload_work() {
    let server = FakeServer::start(PlayerMode::Ok);
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("one")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));

    // Volume, mute, pause and resume update state and do not break playback.
    block_on(backend.execute(Command::SetVolume(40))).unwrap();
    assert!(wait_until(Duration::from_secs(2), || backend.state().volume == 40));
    block_on(backend.execute(Command::Mute)).unwrap();
    assert!(wait_until(Duration::from_secs(2), || backend.state().muted));
    block_on(backend.execute(Command::Unmute)).unwrap();
    assert!(wait_until(Duration::from_secs(2), || !backend.state().muted));
    block_on(backend.execute(Command::SetVolume(150))).await_err_invalid();
    block_on(backend.execute(Command::SeekTo(-1.0))).await_err_invalid();

    block_on(backend.execute(Command::Pause)).unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || backend.state().track_state == VideoState::Paused)
    );
    std::thread::sleep(Duration::from_millis(100));
    let paused_at = backend.metrics().position_ms;
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(backend.metrics().position_ms, paused_at);
    block_on(backend.execute(Command::Play)).unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || backend.state().track_state == VideoState::Playing)
    );

    // Queue a second track; the engine preloads it once.
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "two".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        backend.preloaded_video_id().as_deref() == Some("two")
    }));

    // Next uses the preloaded stream; no extra player request is needed.
    let before = server.counts().1;
    block_on(backend.execute(Command::Next)).unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        backend.state().track.as_ref().map(|t| t.id.as_str()) == Some("two")
    }));
    assert!(wait_until(Duration::from_secs(2), || backend.metrics().first_sound_ms.is_some()));
    assert!(server.counts().1 <= before + 1);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn aac_and_opus_both_decode() {
    for (label, itag, mime, data) in [
        ("opus", 251u32, "audio/webm; codecs=\"opus\"", TONE_WEBM),
        ("aac", 140u32, "audio/mp4; codecs=\"mp4a.40.2\"", TONE_M4A),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 2048];
                        let read = stream.read(&mut buf).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..read]).to_string();
                        let start = request
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("range: bytes=")
                                    .and_then(|v| v.split('-').next())
                                    .and_then(|v| v.parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        let body = &data[start.min(data.len())..];
                        let header = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len() - 1,
                            data.len(),
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(body);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let stream = ResolvedStream {
            video_id: format!("tone-{label}"),
            url: format!("http://{addr}/tone"),
            itag,
            mime_type: mime.to_owned(),
            codec: if label == "opus" { AudioCodec::Opus } else { AudioCodec::Aac },
            bitrate_bps: None,
            content_length: Some(data.len() as u64),
            duration_ms: Some(1000),
            client_label: "test",
            user_agent: "test".to_owned(),
            signed_in: false,
            obtained_at: Instant::now(),
            audio: Default::default(),
            is_live: false,
            hls: false,
        };
        let mut config = NativeAudioConfig::default();
        config.output = OutputConfig::Null;
        config.allow_insecure_loopback_tests = true;
        config.politeness = PolitenessConfig::for_tests();
        let backend =
            NativeAudioBackend::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
        block_on(backend.start()).unwrap();
        block_on(backend.execute(Command::Navigate(NavigateTarget::video("tone")))).unwrap();
        let ok = wait_until(Duration::from_secs(5), || backend.metrics().peak > 0.01);
        let metrics = backend.metrics();
        assert!(ok, "{label}: no sound; failure {:?}", backend.last_failure());
        assert!(metrics.peak > 0.01, "{label}: peak {}", metrics.peak);
        block_on(backend.shutdown()).unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(addr);
        let _ = handle.join();
    }
}

#[test]
fn fallback_request_reports_position() {
    // Static resolver fails with a typed error; handoff must include the track
    // and the position (0 for a resolution failure before playback).
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.politeness = PolitenessConfig::for_tests();
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(StaticResolver::err(NativeAudioError::Resolution(
        ResolutionError::NoAudioFormat { client: "test", reason: "fixture".to_owned() },
    )));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("fv"))).unwrap();
    assert!(wait_until(Duration::from_secs(2), || engine.fallback_count() >= 1));
    let requests: Vec<FallbackRequest> = recorder.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].video_id, "fv");
    assert_eq!(requests[0].position_secs, 0.0);
    assert_eq!(requests[0].error_label, "no_audio_format");
    engine.shutdown().unwrap();
}

trait AwaitErrInvalid {
    fn await_err_invalid(self);
}

impl AwaitErrInvalid for Result<(), ytm_core::CoreError> {
    fn await_err_invalid(self) {
        assert!(matches!(self, Err(ytm_core::CoreError::InvalidArgument(_))));
    }
}

use ytm_core::testing::block_on;

const N_SCRIPT: &str = include_str!("fixtures/player_iife.js");

fn local_stream(server: &FakeServer, label: &str) -> ResolvedStream {
    ResolvedStream {
        video_id: label.to_owned(),
        url: format!("http://{}/media.webm", server.addr),
        itag: 251,
        mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
        codec: AudioCodec::Opus,
        bitrate_bps: None,
        content_length: Some(TONE_WEBM.len() as u64),
        duration_ms: Some(1000),
        client_label: "test",
        user_agent: "test".to_owned(),
        signed_in: false,
        obtained_at: Instant::now(),
        audio: Default::default(),
        is_live: false,
        hls: false,
    }
}

#[test]
fn script_solver_rewrites_n_challenge_and_plays() {
    let server = FakeServer::start(PlayerMode::NChallenge);
    let mut config = test_config(&server, OutputConfig::Null);
    config.politeness.min_request_interval = Duration::ZERO;
    let resolver = Arc::new(
        InnerTubeResolver::new(config.api_base_url.clone(), true, config.politeness.clone())
            .with_script_solver(Some(Arc::new(StaticScriptSolver::new(N_SCRIPT)))),
    );
    let request = ResolveRequest {
        video_id: "v".to_owned(),
        mode: AccountMode::SignedOut,
        session: None,
        cancel: None,
        quality: Default::default(),
    };
    let stream = resolver.resolve(&request).expect("solved n challenge");
    assert!(stream.url.ends_with("n=cba_n"), "unsolved n parameter");
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("v")))).unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()),
        "failure {:?}",
        backend.last_failure()
    );
    assert!(backend.metrics().peak > 0.01);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn attestation_demand_is_typed_and_falls_back_without_media_request() {
    let server = FakeServer::start(PlayerMode::Attestation);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(
        InnerTubeResolver::new(config.api_base_url.clone(), true, config.politeness.clone())
            .with_script_solver(Some(Arc::new(StaticScriptSolver::new(N_SCRIPT)))),
    );
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("att")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.fallback_count() >= 1));
    let failure = backend.last_failure().expect("typed failure");
    assert!(
        matches!(
            failure,
            NativeAudioError::Resolution(ResolutionError::AttestationRequired { .. })
        ),
        "{failure:?}"
    );
    assert!(backend.stop_message().is_some());
    let counts = server.counts();
    assert_eq!(counts.2, 0, "no media request after attestation demand");
    // Stopped for good: no new player or media requests.
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("att2")))).unwrap();
    assert!(wait_until(Duration::from_secs(2), || backend.fallback_count() >= 2));
    assert_eq!(server.counts().1, counts.1);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn expired_media_link_refreshes_once_and_resumes() {
    let server = FakeServer::start(PlayerMode::ExpireFirstMedia);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("exp")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    assert_eq!(backend.fallback_count(), 0, "refresh should avoid fallback");
    assert!(server.counts().1 >= 2, "one refresh resolve expected");
    assert!(backend.metrics().peak > 0.01);
    block_on(backend.shutdown()).unwrap();
}

/// The engine and the media source must not each ask again on their own.
#[test]
fn a_persistently_refused_first_range_causes_exactly_one_fresh_resolve() {
    let server = FakeServer::start(PlayerMode::ExpireAllMedia);
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("refused")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || server.counts().1 >= 2));
    std::thread::sleep(Duration::from_millis(500));
    assert!(wait_until(Duration::from_secs(5), || server.counts().1 >= 3));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(server.counts().1, 3, "one resolve, one fresh and one after a wait");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn dropped_media_connection_reconnects_at_offset() {
    let server = FakeServer::start(PlayerMode::DropFirstMedia);
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("drop")))).unwrap();
    assert!(
        wait_until(Duration::from_secs(6), || backend.metrics().first_sound_ms.is_some()),
        "failure {:?}",
        backend.last_failure()
    );
    assert!(backend.metrics().peak > 0.01);
    assert!(server.counts().2 >= 2, "media should be re-requested after a drop");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn ranged_source_seek_issues_a_new_range_request() {
    let server = FakeServer::start(PlayerMode::Ok);
    let http = ytm_native_audio::http::Http::new(Duration::from_secs(2), 1024);
    let stop = Arc::new(AtomicBool::new(false));
    let (mut source, _failure, _stats) = ytm_native_audio::source::RangedSource::new(
        http,
        format!("http://{}/media.webm", server.addr),
        "test".to_owned(),
        Some(TONE_WEBM.len() as u64),
        stop,
    );
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = [0u8; 64];
    source.read_exact(&mut buf).unwrap();
    // A short forward skip reuses the open response.
    source.seek(SeekFrom::Start(3000)).unwrap();
    source.read_exact(&mut buf).unwrap();
    assert_eq!(&buf[..], &TONE_WEBM[3000..3064]);
    assert_eq!(server.counts().2, 1);
    // A step back into bytes already received needs no request either.
    source.seek(SeekFrom::Start(10)).unwrap();
    source.read_exact(&mut buf).unwrap();
    assert_eq!(&buf[..], &TONE_WEBM[10..74]);
    assert_eq!(server.counts().2, 1);
    assert!(
        server.state.lock().unwrap().media_requests[0]
            .headers
            .get("range")
            .is_some_and(|range| range.starts_with("bytes=0-"))
    );
}

#[test]
fn output_device_change_recreates_sink() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut config = test_config(&server, OutputConfig::TestFaultAfterWrites { writes: 3 });
    config.politeness.min_request_interval = Duration::ZERO;
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("out")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    std::thread::sleep(Duration::from_millis(250));
    assert!(backend.last_failure().is_none(), "{:?}", backend.last_failure());
    assert!(backend.metrics().pcm_frames > 4800, "playback continued after recovery");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn volume_follows_the_loudness_taper() {
    let peak_for = |volume: u8| -> f32 {
        let server = FakeServer::start(PlayerMode::Ok);
        let stream = local_stream(&server, "vol");
        let mut config = NativeAudioConfig::default();
        config.output = OutputConfig::Null;
        config.allow_insecure_loopback_tests = true;
        config.politeness = PolitenessConfig::for_tests();
        let backend =
            NativeAudioBackend::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
        block_on(backend.start()).unwrap();
        block_on(backend.execute(Command::SetVolume(volume))).unwrap();
        assert!(wait_until(Duration::from_secs(2), || backend.state().volume == volume));
        block_on(backend.execute(Command::Navigate(NavigateTarget::video("vol")))).unwrap();
        assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
        std::thread::sleep(Duration::from_millis(150));
        let peak = backend.metrics().peak;
        block_on(backend.shutdown()).unwrap();
        peak
    };
    let full = peak_for(100);
    let half = peak_for(50);
    assert!(full > 0.04, "peak {full}");
    let expected = full * ytm_core::volume::volume_gain(50);
    assert!((half - expected).abs() < expected * 0.1, "{half} expected {expected}");
}

#[test]
fn suspend_resume_pauses_position_and_continues() {
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "sleep");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    let resolver = Arc::new(StaticResolver::ok(stream));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("sleep"))).unwrap();
    assert!(wait_until(Duration::from_secs(3), || engine.metrics().first_sound_ms.is_some()));
    std::thread::sleep(Duration::from_millis(100));
    engine.suspend();
    assert!(wait_until(Duration::from_secs(2), || {
        engine.state().track_state == VideoState::Paused
    }));
    std::thread::sleep(Duration::from_millis(60));
    let paused = engine.metrics().position_ms;
    std::thread::sleep(Duration::from_millis(200));
    let still = engine.metrics().position_ms;
    assert!(still <= paused + 25, "position moved while suspended: {paused} -> {still}");
    engine.resume_after_suspend();
    assert!(wait_until(Duration::from_secs(2), || {
        engine.state().track_state == VideoState::Playing || engine.metrics().ended
    }));
    std::thread::sleep(Duration::from_millis(120));
    assert!(engine.metrics().ended || engine.metrics().position_ms > still);
    engine.shutdown().unwrap();
}

#[test]
fn api_queue_automix_preload_is_gapless_and_single() {
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "queue");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    config.api = Some(Arc::new(ytm_api::DemoApi::new()));
    let resolver = Arc::new(StaticResolver::ok(stream));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("demo_track_01"))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || engine.metrics().first_sound_ms.is_some()));
    assert!(wait_until(Duration::from_secs(3), || {
        engine.state().queue.as_ref().is_some_and(|queue| queue.len() > 2)
    }));
    let state = engine.state();
    let queue = state.queue.clone().unwrap();
    assert_eq!(queue.items[0].video_id, "demo_track_01");
    assert!(!queue.items[0].title.is_empty(), "API metadata filled the current track");
    let next_id = queue.items[1].video_id.clone();
    assert!(wait_until(Duration::from_secs(3), || {
        engine.preloaded_video_id().as_deref() == Some(next_id.as_str())
    }));
    // Preload is exactly one track: no second preload job replaces it.
    engine.execute(Command::Next).unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        engine.state().track.as_ref().map(|track| track.id.clone()) == Some(next_id.clone())
    }));
    assert!(wait_until(Duration::from_secs(3), || engine.metrics().first_sound_ms.is_some()));
    assert!(engine.gapless_switches() >= 1, "next track used the pre-opened decoder");
    engine.shutdown().unwrap();
}

#[test]
fn only_a_missing_playlist_goes_on_to_another_client() {
    let asked = |mode: PlayerMode| {
        let server = FakeServer::start(mode);
        let mut config = test_config(&server, OutputConfig::Null);
        config.politeness.min_request_interval = Duration::ZERO;
        let resolver =
            InnerTubeResolver::new(config.api_base_url.clone(), true, config.politeness.clone());
        let request = ResolveRequest {
            video_id: "v".to_owned(),
            mode: AccountMode::SignedOut,
            session: None,
            cancel: None,
            quality: Default::default(),
        };
        assert!(resolver.resolve(&request).is_err());
        server.counts().1
    };
    for stop in [PlayerMode::BotCheck, PlayerMode::Forbidden, PlayerMode::ThrottleOnce] {
        assert_eq!(asked(stop), 1, "a stop must not reach a second client");
    }
    assert!(asked(PlayerMode::LiveAdaptive) > 1);
}

#[test]
fn throttling_stops_without_retry_storm() {
    let server = FakeServer::start(PlayerMode::ThrottleOnce);
    let mut config = test_config(&server, OutputConfig::Null);
    config.politeness.min_request_interval = Duration::ZERO;
    let resolver =
        InnerTubeResolver::new(config.api_base_url.clone(), true, config.politeness.clone());
    let request = ResolveRequest {
        video_id: "v".to_owned(),
        mode: AccountMode::SignedOut,
        session: None,
        cancel: None,
        quality: Default::default(),
    };
    let error = resolver.resolve(&request).unwrap_err();
    assert!(
        matches!(error, NativeAudioError::Resolution(ResolutionError::RateLimited { .. })),
        "{error:?}"
    );
    let counts = server.counts();
    let error2 = resolver.resolve(&request).unwrap_err();
    assert!(matches!(
        error2,
        NativeAudioError::Resolution(ResolutionError::Stopped { .. })
            | NativeAudioError::Resolution(ResolutionError::Backoff { .. })
    ));
    assert_eq!(server.counts(), counts, "no immediate retry after 429");
    resolver.clear_backoff();
    let _ = resolver.resolve(&request);
    assert!(server.counts().1 > counts.1);
}

#[test]
fn channel_mapping_keeps_the_frame_count() {
    let input = vec![0.25f32; 4800 * 2];
    assert_eq!(map_channels(&input, 2), input);
    assert_eq!(map_channels(&input, 1).len(), 4800);
    assert_eq!(map_channels(&input, 6).len(), 4800 * 6);
}

#[test]
fn persistent_403_refreshes_once_then_falls_back_without_storm() {
    let server = FakeServer::start(PlayerMode::ExpireAllMedia);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("gone")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.fallback_count() >= 1));
    // The first resolve, a fresh one and one after a wait, then one fallback.
    assert_eq!(server.counts().1, 3, "two refresh resolves expected");
    assert_eq!(backend.fallback_count(), 1);
    assert!(recorder.requests()[0].reason.contains("403"));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn repeat_shuffle_and_engine_seek_work() {
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "repeat");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    let resolver = Arc::new(StaticResolver::ok(stream));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();
    engine.execute(Command::RepeatMode(ytm_core::RepeatMode::One)).unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("repeat"))).unwrap();
    assert!(wait_until(Duration::from_secs(3), || engine.metrics().first_sound_ms.is_some()));
    engine.execute(Command::SeekTo(0.7)).unwrap();
    assert!(wait_until(Duration::from_secs(2), || engine.metrics().position_ms >= 700));
    // Repeat One restarts the track when the 1 s tone ends, staying Playing.
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(engine.state().track_state, VideoState::Playing);
    assert_eq!(engine.state().queue.as_ref().unwrap().repeat_mode, ytm_core::RepeatMode::One);
    engine
        .execute(Command::QueueAdd(ytm_core::command::QueueAddRequest {
            video_id: "next1".to_owned(),
            playlist_id: None,
            index: None,
        }))
        .unwrap();
    engine
        .execute(Command::QueueAdd(ytm_core::command::QueueAddRequest {
            video_id: "next2".to_owned(),
            playlist_id: None,
            index: None,
        }))
        .unwrap();
    engine.execute(Command::Shuffle).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        engine.state().queue.as_ref().is_some_and(|queue| queue.shuffle_enabled)
    }));
    engine.execute(Command::RepeatMode(ytm_core::RepeatMode::All)).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        engine.state().queue.as_ref().map(|q| q.repeat_mode) == Some(ytm_core::RepeatMode::All)
    }));
    engine.shutdown().unwrap();
}

#[test]
fn native_session_invalidation_stops_playback_and_requests() {
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "session");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    let backend = NativeAudioBackend::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("session")))).unwrap();
    assert!(wait_until(Duration::from_secs(3), || backend.metrics().first_sound_ms.is_some()));
    backend.invalidate_session();
    assert!(wait_until(Duration::from_secs(2), || {
        backend.state().track_state == VideoState::Paused
    }));
    let requests = server.counts().2;
    let position = backend.metrics().position_ms;
    std::thread::sleep(Duration::from_millis(180));
    assert!(backend.metrics().position_ms <= position + 50);
    assert_eq!(server.counts().2, requests, "no further media fetch after session invalidation");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn probe_first_try_stops_for_good_only_on_block_or_account_warning() {
    use std::process::Command;

    let dir = std::env::temp_dir().join(format!("ytm-first-try-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let stop_file = dir.join("native-audio-STOP");
    let bin = env!("CARGO_BIN_EXE_ytm-native-audio-probe");

    // A plain failure (here a ciphered URL with no solver) must not write the
    // persistent STOP marker.
    let server = FakeServer::start(PlayerMode::CipherOnly);
    let output = Command::new(bin)
        .args(["first-try", "v1", "--api-base", &server.base_url(), "--seconds", "0.2"])
        .env("YTMD_USER_DATA", &dir)
        .output()
        .expect("run probe");
    assert_eq!(output.status.code(), Some(2));
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().last().unwrap_or("");
    let json: serde_json::Value = serde_json::from_str(line).expect("json result");
    assert_eq!(json["ok"], false, "{line}");
    assert!(!stop_file.exists(), "plain failure wrote STOP marker: {line}");

    // A bot check writes the STOP marker and the next run makes no request.
    let server = FakeServer::start(PlayerMode::BotCheck);
    let output = Command::new(bin)
        .args(["first-try", "v2", "--api-base", &server.base_url(), "--seconds", "0.2"])
        .env("YTMD_USER_DATA", &dir)
        .output()
        .expect("run probe");
    assert_eq!(output.status.code(), Some(2));
    let line = String::from_utf8_lossy(&output.stdout);
    let line = line.lines().last().unwrap_or("");
    let json: serde_json::Value = serde_json::from_str(line).expect("json result");
    assert_eq!(json["failure"]["error_label"], "bot_check", "{line}");
    assert!(stop_file.exists(), "bot check must write STOP marker");
    assert!(std::fs::read_to_string(&stop_file).unwrap().contains("v2"));
    let requests = server.counts();
    let output = Command::new(bin)
        .args(["first-try", "v3", "--api-base", &server.base_url(), "--seconds", "0.2"])
        .env("YTMD_USER_DATA", &dir)
        .output()
        .expect("run probe");
    assert_eq!(output.status.code(), Some(2));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("stopped_for_good"), "{text}");
    assert_eq!(server.counts(), requests, "no request after STOP marker");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expiry_in_the_middle_of_a_track_refreshes_once_and_continues() {
    let server = FakeServer::start(PlayerMode::ExpireMidMedia);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("mid")))).unwrap();
    assert!(
        wait_until(Duration::from_secs(6), || backend.metrics().first_sound_ms.is_some()),
        "no sound after mid-track expiry refresh: {:?}",
        backend.last_failure()
    );
    assert_eq!(backend.fallback_count(), 0, "refresh should avoid fallback");
    assert!(server.counts().1 >= 2, "one refresh resolve expected");
    assert!(server.counts().2 >= 3, "mid-track reconnect + refreshed stream expected");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn seek_during_load_applies_when_playback_starts() {
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "seek-load");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("seek-load"))).unwrap();
    engine.execute(Command::SeekTo(0.4)).unwrap();
    assert!(
        wait_until(Duration::from_secs(4), || {
            engine.metrics().first_sound_ms.is_some() && engine.metrics().position_ms >= 400
        }),
        "seek during load lost: position {} failure {:?}",
        engine.metrics().position_ms,
        engine.last_failure()
    );
    engine.shutdown().unwrap();
}

#[test]
fn shutdown_during_playback_stops_the_thread_and_sink_promptly() {
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "stop");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    let backend = NativeAudioBackend::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("stop")))).unwrap();
    assert!(wait_until(Duration::from_secs(3), || backend.metrics().first_sound_ms.is_some()));
    std::thread::sleep(Duration::from_millis(60));
    let started = Instant::now();
    block_on(backend.shutdown()).unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "shutdown took {:?}", started.elapsed());
    let position = backend.metrics().position_ms;
    std::thread::sleep(Duration::from_millis(160));
    assert_eq!(backend.metrics().position_ms, position, "playback continued after shutdown");
    assert!(!backend.is_started());
}

#[test]
fn native_session_clear_stops_playback_immediately_without_invalidate_call() {
    use ytm_api::AccountProfile;
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "session-clear");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    config.account_mode = AccountMode::Session;
    let profile = AccountProfile {
        name: "A".to_owned(),
        handle: None,
        channel_id: Some("UC_A".to_owned()),
        datasync_id: None,
        avatar: None,
        is_premium: true,
        membership_unknown: false,
    };
    config.session = Some(Session::from_cookie_header("SAPISID=secret").with_account(profile));
    let backend = NativeAudioBackend::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("session-clear")))).unwrap();
    assert!(wait_until(Duration::from_secs(3), || backend.metrics().first_sound_ms.is_some()));
    backend.set_session(None);
    assert!(wait_until(Duration::from_secs(2), || {
        backend.state().track_state == VideoState::Paused
    }));
    let position = backend.metrics().position_ms;
    std::thread::sleep(Duration::from_millis(180));
    assert!(
        backend.metrics().position_ms <= position + 50,
        "playback continued after set_session(None): {position} -> {}",
        backend.metrics().position_ms
    );
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn seek_while_stopped_is_not_lost_by_play() {
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "stopped-seek");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("stopped-seek"))).unwrap();
    assert!(wait_until(Duration::from_secs(3), || engine.metrics().first_sound_ms.is_some()));
    // Manual next on the last track stops playback (current thread gone) and
    // tells the app the queue ran out, then a seek while stopped must be
    // honoured when Play restarts the track.
    let ended = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ended);
    let _subscription = engine.events().subscribe(move |event| {
        if matches!(event, ytm_core::Event::PlaybackSignal(ytm_core::PlaybackSignal::EndOfQueue)) {
            flag.store(true, Ordering::SeqCst);
        }
    });
    engine.execute(Command::Next).unwrap();
    assert!(wait_until(Duration::from_secs(2), || engine.state().track_state == VideoState::Paused));
    assert!(ended.load(Ordering::SeqCst), "no end-of-queue signal for Next at the end");
    engine.execute(Command::SeekTo(0.4)).unwrap();
    engine.execute(Command::Play).unwrap();
    assert!(wait_until(Duration::from_secs(3), || engine.metrics().first_sound_ms.is_some()));
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        engine.metrics().position_ms >= 400,
        "seek while stopped was lost; position {}",
        engine.metrics().position_ms
    );
    engine.shutdown().unwrap();
}

#[test]
fn bot_check_during_preload_stops_current_track_and_hands_it_over_at_position() {
    let server = FakeServer::start(PlayerMode::Ok);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.politeness.preload_delay = Duration::from_millis(300);
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    server.state.lock().unwrap().bot_check_for = Some("next".to_owned());
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("current")))).unwrap();
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "next".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
    assert!(wait_until(Duration::from_secs(3), || backend.metrics().first_sound_ms.is_some()));
    assert!(
        wait_until(Duration::from_secs(3), || backend.fallback_count() >= 1),
        "preload bot check did not hand off"
    );
    let requests = recorder.requests();
    assert_eq!(requests[0].video_id, "current", "must hand over the playing track");
    assert_eq!(requests[0].error_label, "bot_check");
    assert!(requests[0].stopped);
    assert!(wait_until(Duration::from_secs(2), || {
        backend.state().track_state == VideoState::Paused
    }));
    let position = backend.metrics().position_ms;
    std::thread::sleep(Duration::from_millis(150));
    assert!(backend.metrics().position_ms <= position + 50, "current track kept playing");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn session_invalidation_cancels_resolution_before_the_next_request() {
    let server = FakeServer::start(PlayerMode::Ok);
    server.state.lock().unwrap().visitor_delay_ms = 200;
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::Session;
    config.session = Some(Session::from_cookie_header("SAPISID=secret-cancel").with_account(
        ytm_api::AccountProfile {
            name: "A".to_owned(),
            handle: None,
            channel_id: Some("UC_A".to_owned()),
            datasync_id: None,
            avatar: None,
            is_premium: true,
            membership_unknown: false,
        },
    ));
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("cancel")))).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        server.state.lock().unwrap().visitor_requests >= 1
    }));
    backend.invalidate_session();
    std::thread::sleep(Duration::from_millis(350));
    {
        let state = server.state.lock().unwrap();
        assert_eq!(state.player_requests.len(), 0, "player request sent after sign-out");
        assert_eq!(state.media_requests.len(), 0);
    }
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn engine_shutdown_cancels_resolution_before_the_next_request() {
    let server = FakeServer::start(PlayerMode::Ok);
    server.state.lock().unwrap().visitor_delay_ms = 200;
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("cancel-shutdown")))).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        server.state.lock().unwrap().visitor_requests >= 1
    }));
    block_on(backend.shutdown()).unwrap();
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(server.state.lock().unwrap().player_requests.len(), 0);
}

#[test]
fn pause_while_buffering_cancels_load_and_never_starts_playback_later() {
    let server = FakeServer::start(PlayerMode::Ok);
    server.state.lock().unwrap().visitor_delay_ms = 150;
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("buffering-pause")))).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        server.state.lock().unwrap().visitor_requests >= 1
    }));
    block_on(backend.execute(Command::Pause)).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        backend.state().track_state == VideoState::Paused
    }));
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(backend.state().track_state, VideoState::Paused);
    assert!(
        backend.metrics().first_sound_ms.is_none(),
        "playback started after Pause while buffering"
    );
    assert_eq!(server.state.lock().unwrap().player_requests.len(), 0);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn restore_playback_session_preserves_full_queue_metadata_index_and_position() {
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    let resolver = Arc::new(StaticResolver::err(NativeAudioError::Unavailable(
        "restore paused must not resolve",
    )));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();

    let item = |id: &str, title: &str, author: &str, dur: u32| {
        let mut item = QueueItem::new(id, title);
        item.author = author.to_owned();
        item.duration = dur;
        item.thumbnails = vec![ytm_core::models::Thumbnail {
            url: format!("https://i.ytimg.test/{id}.jpg"),
            width: 120,
            height: 120,
        }];
        item
    };
    let items = vec![
        item("a", "Alpha", "Artist A", 101),
        item("b", "Beta", "Artist B", 202),
        item("c", "Gamma", "Artist C", 303),
    ];
    let automix = vec![item("d", "Delta", "Artist D", 404)];
    let mut track = Track::placeholder("b");
    track.title = "Beta".to_owned();
    track.author = "Artist B".to_owned();
    track.duration_seconds = 202;
    let mut snapshot = PlayerState::default();
    snapshot.track = Some(track);
    snapshot.track_state = VideoState::Paused;
    snapshot.video_progress = 42.5;
    snapshot.playlist_id = Some("PL-restore".to_owned());
    snapshot.volume = 67;
    snapshot.muted = true;
    snapshot.queue = Some(Queue {
        items: items.clone(),
        automix_items: automix.clone(),
        selected_item_index: 1,
        autoplay: true,
        is_generating: true,
        is_infinite: false,
        shuffle_enabled: true,
        repeat_mode: RepeatMode::All,
    });
    engine.restore_session(snapshot.clone()).unwrap();
    let state = engine.state();
    assert_eq!(state.queue, snapshot.queue);
    assert_eq!(state.track.as_ref().map(|t| t.id.as_str()), Some("b"));
    assert_eq!(state.track.as_ref().map(|t| t.title.as_str()), Some("Beta"));
    assert_eq!(state.playlist_id.as_deref(), Some("PL-restore"));
    assert_eq!(state.volume, 67);
    assert!(state.muted);
    assert_eq!(state.track_state, VideoState::Paused);
    assert!((state.video_progress - 42.5).abs() < 0.001);
    // Queue commands still operate on the restored order.
    engine.execute(Command::PlayQueueIndex(2)).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        engine.state().queue.as_ref().map(|q| q.selected_item_index) == Some(2)
    }));
    engine.shutdown().unwrap();
}

#[test]
fn in_flight_http_request_is_cancelled_quickly() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
        // Stall before sending any response headers.
        std::thread::sleep(Duration::from_secs(5));
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    });
    let http = Http::new(Duration::from_secs(10), 4096);
    let cancel = Arc::new(AtomicBool::new(false));
    let trigger = Arc::clone(&cancel);
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        trigger.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    let result =
        with_cancel_token(Some(cancel), || http.get_text(&format!("http://{addr}/stall"), 1024));
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert!(result.is_err(), "stalled request must abort on cancel");
    assert!(elapsed < Duration::from_secs(1), "cancel took {elapsed:?}");
    drop(server);
}

#[test]
fn shutdown_cancels_stalled_media_http_within_a_second() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    // Accept one media request and stall before sending response headers.
    let _server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            std::thread::sleep(Duration::from_secs(3));
        }
    });
    let stream = ResolvedStream {
        video_id: "stalled".to_owned(),
        url: format!("http://{addr}/stalled.webm"),
        itag: 251,
        mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
        codec: AudioCodec::Opus,
        bitrate_bps: None,
        content_length: None,
        duration_ms: Some(1000),
        client_label: "test",
        user_agent: "test".to_owned(),
        signed_in: false,
        obtained_at: Instant::now(),
        audio: Default::default(),
        is_live: false,
        hls: false,
    };
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    let backend = NativeAudioBackend::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("stalled")))).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let started = Instant::now();
    block_on(backend.shutdown()).unwrap();
    assert!(started.elapsed() < Duration::from_secs(1), "shutdown took {:?}", started.elapsed());
    assert!(!backend.is_started());
}

#[test]
fn brand_account_headers_match_and_invalid_context_stops_signed_in_track() {
    let server = FakeServer::start(PlayerMode::Ok);
    let profile = ytm_api::AccountProfile {
        name: "Brand".to_owned(),
        handle: None,
        channel_id: Some("UC_BRAND".to_owned()),
        datasync_id: None,
        avatar: None,
        is_premium: false,
        membership_unknown: false,
    };
    let valid = Session::from_cookie_header("SAPISID=brand-secret; SID=other-secret")
        .with_account(profile)
        .with_auth_user(2)
        .with_page_id("BRAND_PAGE")
        .with_visitor_data("brand-visitor");
    let config = NativeAudioConfig {
        output: OutputConfig::Null,
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        api_base_url: server.base_url(),
        account_mode: AccountMode::Session,
        session: Some(valid.clone()),
        ..NativeAudioConfig::default()
    };
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("brand-track")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    {
        let state = server.state.lock().unwrap();
        let player = state.player_requests.first().expect("player request");
        assert_eq!(player.headers.get("x-goog-authuser").map(String::as_str), Some("2"));
        assert_eq!(player.headers.get("x-goog-pageid").map(String::as_str), Some("BRAND_PAGE"));
        assert_eq!(
            player.headers.get("x-youtube-bootstrap-logged-in").map(String::as_str),
            Some("true")
        );
        assert!(player.headers.get("cookie").is_some_and(|c| c.contains("SAPISID=brand-secret")));
        assert!(player.headers.get("authorization").is_some_and(|a| a.starts_with("SAPISIDHASH ")));
        let media = state.media_requests.first().expect("media request");
        assert!(!media.headers.contains_key("cookie"));
        assert!(!media.headers.contains_key("authorization"));
        assert!(!media.headers.contains_key("x-goog-authuser"));
        assert!(!media.headers.contains_key("x-goog-pageid"));
    }
    // The context turns invalid while the track is playing: playback stops and
    // no request may fall back to X-Goog-AuthUser: 0.
    let invalid = valid.with_account_context_valid(false);
    backend.set_session(Some(invalid));
    assert!(wait_until(Duration::from_secs(2), || {
        backend.state().track_state == VideoState::Paused
    }));
    let stopped_at = backend.metrics().position_ms;
    std::thread::sleep(Duration::from_millis(180));
    assert!(backend.metrics().position_ms <= stopped_at + 50);
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("after-invalid")))).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let state = server.state.lock().unwrap();
    assert!(
        !state.player_requests.iter().any(|request| {
            request.headers.get("x-goog-authuser").map(String::as_str) == Some("0")
        }),
        "invalid context must never fall back to auth_user 0"
    );
    drop(state);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn resolver_rejects_an_invalid_account_context_without_any_network_request() {
    let server = FakeServer::start(PlayerMode::Ok);
    let resolver = InnerTubeResolver::new(server.base_url(), true, PolitenessConfig::for_tests());
    let session = Session::from_cookie_header("SAPISID=invalid-context-secret")
        .with_account(ytm_api::AccountProfile {
            name: "Brand".to_owned(),
            handle: None,
            channel_id: Some("UC_BRAND".to_owned()),
            datasync_id: None,
            avatar: None,
            is_premium: false,
            membership_unknown: false,
        })
        .with_account_context_valid(false);
    let request = ResolveRequest {
        video_id: "blocked-context".to_owned(),
        mode: AccountMode::Session,
        session: Some(session),
        cancel: None,
        quality: Default::default(),
    };
    let error = resolver.resolve(&request).unwrap_err();
    assert!(
        matches!(error, NativeAudioError::Resolution(ResolutionError::SessionMissing)),
        "{error:?}"
    );
    assert_eq!(server.counts(), (0, 0, 0), "invalid context must not reach the network");
}

fn failing_engine(error: ResolutionError) -> NativeAudioEngine {
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.politeness = PolitenessConfig::for_tests();
    config.api = Some(Arc::new(ytm_api::DemoApi::new()));
    let resolver = Arc::new(StaticResolver::err(NativeAudioError::Resolution(error)));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("demo_track_01"))).unwrap();
    engine
}

fn selected_index(engine: &NativeAudioEngine) -> usize {
    engine.state().queue.map_or(0, |queue| queue.selected_item_index)
}

#[test]
fn unavailable_tracks_are_skipped_only_a_limited_number_of_times() {
    let engine = failing_engine(ResolutionError::AgeRestricted { reason: "age".to_owned() });
    assert!(wait_until(Duration::from_secs(5), || selected_index(&engine) == 3));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(selected_index(&engine), 3, "no endless skipping");
    assert_eq!(engine.state().track_state, VideoState::Paused);
    engine.shutdown().unwrap();
}

#[test]
fn a_bot_check_never_skips_ahead() {
    let engine = failing_engine(ResolutionError::BotCheck { reason: "bot".to_owned() });
    assert!(wait_until(Duration::from_secs(5), || engine.state().track_state == VideoState::Paused));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(selected_index(&engine), 0);
    engine.shutdown().unwrap();
}

#[test]
fn a_paused_restore_of_one_track_keeps_position_and_fills_metadata_on_play() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    config.api = Some(Arc::new(ytm_api::DemoApi::new()));
    let resolver = Arc::new(StaticResolver::ok(local_stream(&server, "resume")));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();
    let mut snapshot = PlayerState::default();
    snapshot.track = Some(Track::placeholder("demo_track_01"));
    snapshot.track_state = VideoState::Paused;
    snapshot.video_progress = 0.4;
    engine.restore_session(snapshot).unwrap();
    assert_eq!(engine.state().track_state, VideoState::Paused);
    assert!((engine.state().video_progress - 0.4).abs() < 0.01);
    assert_eq!(server.counts().2, 0, "nothing is fetched while paused");

    engine.execute(Command::Play).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        let state = engine.state();
        state.queue.is_some_and(|queue| queue.len() > 2)
            && state.track.is_some_and(|track| track.metadata_filled && !track.title.is_empty())
    }));
    engine.shutdown().unwrap();
}

fn signed_out(video_id: &str) -> ResolveRequest {
    ResolveRequest {
        video_id: video_id.to_owned(),
        mode: AccountMode::SignedOut,
        session: None,
        cancel: None,
        quality: Default::default(),
    }
}

fn loopback_resolver(server: &FakeServer) -> InnerTubeResolver {
    InnerTubeResolver::new(server.base_url(), true, PolitenessConfig::for_tests())
}

#[test]
fn ordinary_failure_of_the_first_client_tries_the_second_one() {
    let server = FakeServer::start(PlayerMode::FirstClientNoFormats);
    let stream = loopback_resolver(&server).resolve(&signed_out("v")).expect("second client");
    assert_eq!(stream.client_label, "ios_producer");
    assert_eq!(server.counts().1, 2);
}

#[test]
fn a_protected_track_is_never_tried_with_another_client() {
    let server = FakeServer::start(PlayerMode::DrmOnly);
    let error = loopback_resolver(&server).resolve(&signed_out("v")).unwrap_err();
    assert_eq!(error.reason(), ytm_native_audio::FailureReason::Protected, "{error}");
    assert_eq!(server.counts().1, 1);
}

/// Serves `data` honouring both ends of the range and records each request.
fn range_server(data: Vec<u8>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/media.webm", listener.local_addr().expect("addr"));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 2048];
            let read = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..read]).to_ascii_lowercase();
            let Some(range) = request.lines().find_map(|line| line.strip_prefix("range: bytes="))
            else {
                continue;
            };
            log.lock().unwrap().push(range.trim().to_owned());
            let (first, last) = range.trim().split_once('-').expect("range");
            let first: usize = first.parse().expect("start");
            let last = last.parse::<usize>().expect("bounded").min(data.len() - 1);
            let body = &data[first..=last];
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {first}-{last}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.len(),
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    (url, seen)
}

#[test]
fn a_long_track_is_read_completely_in_bounded_ranges() {
    let chunk = ytm_native_audio::source::CHUNK_BYTES as usize;
    let data: Vec<u8> = (0..chunk * 2 + 12345).map(|index| (index % 251) as u8).collect();
    let (url, seen) = range_server(data.clone());
    let (mut source, _failure, stats) = ytm_native_audio::source::RangedSource::new(
        ytm_native_audio::http::Http::new(Duration::from_secs(2), 1024),
        url,
        "test".to_owned(),
        None,
        Arc::new(AtomicBool::new(false)),
    );
    let mut all = Vec::new();
    source.read_to_end(&mut all).expect("read");
    assert_eq!(all, data);
    let ranges = seen.lock().unwrap().clone();
    let expected = [
        format!("0-{}", chunk - 1),
        format!("{chunk}-{}", chunk * 2 - 1),
        format!("{}-{}", chunk * 2, data.len() - 1),
    ];
    assert_eq!(ranges, expected);
    assert_eq!(stats.lock().unwrap().bytes_fetched, data.len() as u64);
}

#[test]
fn a_failed_track_does_not_block_the_next_one() {
    let server = FakeServer::start(PlayerMode::NoFormats);
    let resolver = loopback_resolver(&server);
    for (index, id) in ["a", "b", "c", "d"].into_iter().enumerate() {
        let error = resolver.resolve(&signed_out(id)).unwrap_err();
        assert!(
            matches!(error, NativeAudioError::Resolution(ResolutionError::NoAudioFormat { .. })),
            "{error:?}"
        );
        assert_eq!(server.counts().1, (index + 1) * 2, "each client asked once per track");
    }
}

#[test]
fn player_request_carries_the_signature_timestamp_of_the_script() {
    let server = FakeServer::start(PlayerMode::Ok);
    let solver = StaticScriptSolver::new("var cfg={signatureTimestamp:20444};");
    let resolver = loopback_resolver(&server).with_script_solver(Some(Arc::new(solver)));
    let request = ResolveRequest {
        video_id: "v".to_owned(),
        mode: AccountMode::Session,
        session: Some(Session::from_cookie_header("SAPISID=synthetic; SID=synthetic")),
        cancel: None,
        quality: Default::default(),
    };
    resolver.resolve(&request).expect("resolve");
    let body = server.state.lock().unwrap().player_requests[0].body.clone();
    let body: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(
        body["playbackContext"]["contentPlaybackContext"]["signatureTimestamp"], 20444,
        "{body}"
    );
}

/// The stage log is one per process, so the tests that read it run one at a time.
fn check_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

fn check_options(server: &FakeServer, dir: &std::path::Path) -> CheckOptions {
    let mut options = CheckOptions::new(Some("diag-video"), dir);
    options.output = OutputConfig::Null;
    options.seconds = 0.3;
    options.stop_file = Some(dir.join("native-audio-STOP"));
    options.test_api_base = Some(server.base_url());
    options.solver = Some(Arc::new(StaticScriptSolver::new(N_SCRIPT)));
    options
}

#[test]
fn native_check_reports_every_stage_and_plays() {
    let _serial = check_lock();
    let dir = std::env::temp_dir().join(format!("ytm-check-ok-{}", std::process::id()));
    let server = FakeServer::start(PlayerMode::Ok);
    let report = run_native_check(check_options(&server, &dir)).unwrap();
    assert!(report.ok, "{}", report.text);
    for stage in [
        "player-script",
        "solver",
        "player-request",
        "format-choice",
        "media-request",
        "decode",
        "sound-output",
        "playback",
    ] {
        assert!(report.text.contains(&format!("[ok]      {stage}")), "{}", report.text);
    }
    assert!(report.path.is_file());
    assert!(!report.text.contains("http://"), "{}", report.text);
    assert_eq!(server.counts().1, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_check_stops_at_a_bot_check() {
    let _serial = check_lock();
    let dir = std::env::temp_dir().join(format!("ytm-check-bot-{}", std::process::id()));
    let server = FakeServer::start(PlayerMode::BotCheck);
    let report = run_native_check(check_options(&server, &dir)).unwrap();
    assert!(!report.ok);
    assert!(report.verdict.starts_with("STOPPED AT player-request"), "{}", report.text);
    assert!(dir.join("native-audio-STOP").is_file());
    let counts = server.counts();
    assert_eq!((counts.1, counts.2), (1, 0), "one player request, no media");
    let again = run_native_check(check_options(&server, &dir)).unwrap();
    assert!(again.text.contains("stop-marker"), "{}", again.text);
    assert_eq!(server.counts(), counts);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn long_check_plays_one_track_prepares_the_next_and_seeks() {
    let _serial = check_lock();
    let dir = std::env::temp_dir().join(format!("ytm-long-ok-{}", std::process::id()));
    let server = FakeServer::start(PlayerMode::Ok);
    let mut options = check_options(&server, &dir);
    options.second_video = Some("diag-next".to_owned());
    let plan = LongCheck { head_seconds: 0.2, tail_seconds: 0.2, first_seconds: None };
    let report = run_long_check(options, plan).unwrap();
    assert!(report.ok, "{}", report.text);
    for part in ["track-1:", "preparing track 2", "track-2:", "seek:", "after-seek:", "range=0-"] {
        assert!(report.text.contains(part), "{part} missing\n{}", report.text);
    }
    assert!(report.text.contains("underruns: 0"), "{}", report.text);
    assert_eq!(server.counts().1, 2, "one player request per track");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn long_check_asks_once_more_after_a_refused_first_range_then_stops() {
    let _serial = check_lock();
    let dir = std::env::temp_dir().join(format!("ytm-long-403-{}", std::process::id()));
    let server = FakeServer::start(PlayerMode::ExpireAllMedia);
    let mut options = check_options(&server, &dir);
    options.second_video = Some("diag-next".to_owned());
    let report = run_long_check(options, LongCheck::default()).unwrap();
    assert!(report.verdict.starts_with("STOPPED AT media-request"), "{}", report.text);
    assert_eq!(server.counts().1, 2, "one fresh resolve");
    assert_eq!(server.counts().2, 2);
    for part in [
        "fresh_address=asking-once",
        "fresh_address=also-refused",
        "same_host=yes",
        "stage=media-net offset=0 connection=new family=v4 url_ip=none",
        "status=403 content_type=text/plain body=text body_bytes=7",
        "stage=media-refused headers=connection,content-length,content-type",
        "stage=address expires_in_s=",
    ] {
        assert!(report.text.contains(part), "{part} missing\n{}", report.text);
    }
    assert!(!report.text.contains("127.0.0.1"), "{}", report.text);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn long_check_recovers_from_one_refused_first_range() {
    let _serial = check_lock();
    let dir = std::env::temp_dir().join(format!("ytm-long-once-{}", std::process::id()));
    let server = FakeServer::start(PlayerMode::ExpireFirstMedia);
    let mut options = check_options(&server, &dir);
    options.second_video = Some("diag-next".to_owned());
    let plan = LongCheck { head_seconds: 0.2, tail_seconds: 0.2, first_seconds: None };
    let report = run_long_check(options, plan).unwrap();
    assert!(report.ok, "{}", report.text);
    assert_eq!(server.counts().1, 3, "one extra player request");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn media_follows_the_address_family_of_the_url_and_falls_back() {
    let manner = Manner { stall_after: None, first_byte: Duration::ZERO, pace: None };
    let (url, count) = slow_server(vec![7; 100], manner);
    let http = Http::new(Duration::from_secs(5), 1024);
    // Same family as the server, and one the server has no address of.
    for ip in ["203.0.113.7", "2001%3Adb8%3A%3A7"] {
        let response = http.get_range(&format!("{url}?ip={ip}"), 0, 99, "ua", &|| false).expect(ip);
        assert_eq!(response.status, 206);
    }
    assert_eq!(*count.lock().unwrap(), 2);
}

/// How the synthetic media server behaves.
#[derive(Clone, Copy)]
struct Manner {
    /// Silent for good after this many bytes of the first response.
    stall_after: Option<usize>,
    /// Delay before each response.
    first_byte: Duration,
    /// Body speed in bytes per second.
    pace: Option<usize>,
}

fn slow_server(data: Vec<u8>, manner: Manner) -> (String, Arc<std::sync::Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/media.webm", listener.local_addr().expect("addr"));
    let count = Arc::new(std::sync::Mutex::new(0usize));
    let seen = Arc::clone(&count);
    let data = Arc::new(data);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let (data, seen) = (Arc::clone(&data), Arc::clone(&seen));
            std::thread::spawn(move || {
                let mut buf = [0u8; 2048];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).to_ascii_lowercase();
                let Some(range) =
                    request.lines().find_map(|line| line.strip_prefix("range: bytes="))
                else {
                    return;
                };
                let (first, last) = range.trim().split_once('-').expect("range");
                let first: usize = first.parse().expect("start");
                let last = last.parse::<usize>().expect("bounded").min(data.len() - 1);
                let number = {
                    let mut seen = seen.lock().unwrap();
                    *seen += 1;
                    *seen
                };
                std::thread::sleep(manner.first_byte);
                let body = &data[first..=last];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {first}-{last}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                if let Some(cut) = manner.stall_after.filter(|_| number == 1) {
                    let _ = stream.write_all(&body[..cut.min(body.len())]);
                    std::thread::sleep(Duration::from_secs(60));
                    return;
                }
                for piece in body.chunks(32 * 1024) {
                    if stream.write_all(piece).is_err() {
                        return;
                    }
                    if let Some(pace) = manner.pace {
                        std::thread::sleep(Duration::from_secs_f64(
                            piece.len() as f64 / pace as f64,
                        ));
                    }
                }
            });
        }
    });
    (url, count)
}

/// Reads the whole source at `speed` bytes per second and returns the longest
/// wait for data after playback began.
fn play_bytes(url: String, data: &[u8], speed: usize) -> Duration {
    let (mut source, _failure, _stats) = ytm_native_audio::source::RangedSource::new(
        Http::new(Duration::from_secs(5), 1024),
        url,
        "test".to_owned(),
        Some(data.len() as u64),
        Arc::new(AtomicBool::new(false)),
    );
    let mut got = vec![0u8; data.len()];
    let (mut at, mut longest) = (0usize, Duration::ZERO);
    let began = Instant::now();
    let mut played_from = None;
    while at < got.len() {
        let end = (at + 16 * 1024).min(got.len());
        let asked = Instant::now();
        source.read_exact(&mut got[at..end]).expect("read");
        if played_from.is_some() {
            longest = longest.max(asked.elapsed());
        }
        at = end;
        let from = *played_from.get_or_insert(began.elapsed());
        let due = from + Duration::from_secs_f64(at as f64 / speed as f64);
        std::thread::sleep(due.saturating_sub(began.elapsed()));
    }
    assert!(got == data, "bytes differ");
    longest
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

/// At 128 KiB/s half a megabyte of read-ahead is four seconds, so a wait well
/// under that is inaudible.
const SPEED: usize = 128 * 1024;
const NO_WAIT: Duration = Duration::from_millis(500);

#[test]
fn a_stalled_response_is_dropped_and_resumed_without_a_gap() {
    let data = pattern(1536 * 1024);
    let manner = Manner { stall_after: Some(900 * 1024), first_byte: Duration::ZERO, pace: None };
    let (url, count) = slow_server(data.clone(), manner);
    let longest = play_bytes(url, &data, SPEED);
    assert!(longest < NO_WAIT, "{longest:?}");
    assert_eq!(*count.lock().unwrap(), 2);
}

#[test]
fn a_slow_server_with_late_first_bytes_causes_no_gap() {
    let data = pattern(2560 * 1024);
    let manner = Manner {
        stall_after: None,
        first_byte: Duration::from_millis(1500),
        pace: Some(SPEED * 3 / 2),
    };
    let (url, count) = slow_server(data.clone(), manner);
    let longest = play_bytes(url, &data, SPEED / 2);
    assert!(longest < NO_WAIT, "{longest:?}");
    assert_eq!(*count.lock().unwrap(), 3);
}

#[test]
fn a_slow_preparation_of_the_next_track_does_not_hold_up_playback() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut politeness = PolitenessConfig::for_tests();
    politeness.request_timeout = Duration::from_secs(20);
    let resolver = InnerTubeResolver::new(server.base_url(), true, politeness);
    let next = std::thread::spawn(move || resolver.resolve(&signed_out("slow-next")).is_ok());
    let data = pattern(1536 * 1024);
    let manner = Manner { stall_after: None, first_byte: Duration::from_secs(1), pace: None };
    let (url, _) = slow_server(data.clone(), manner);
    let longest = play_bytes(url, &data, SPEED);
    assert!(longest < NO_WAIT, "{longest:?}");
    assert!(next.join().expect("thread"));
}

const SECRET: &str = "premium-secret-test-value";

struct Ready(StaticScriptSolver);

impl ScriptSolver for Ready {
    fn ensure_script(&self) -> Result<PlayerScript, ScriptError> {
        self.0.ensure_script()
    }

    fn solve(
        &self,
        script: &PlayerScript,
        sig: Option<&str>,
        n: Option<&str>,
    ) -> Result<Solutions, ScriptError> {
        self.0.solve(script, sig, n)
    }
}

impl PreparingSolver for Ready {
    fn ready(&self) -> bool {
        true
    }

    fn prepare(&self) -> Result<(), ScriptError> {
        Ok(())
    }
}

fn premium_route(
    server: &FakeServer,
) -> (Arc<PremiumResolver>, PremiumRoute, Arc<NativeAudioEngine>) {
    let mut config = test_config(server, OutputConfig::Null);
    config.account_mode = AccountMode::SignedOut;
    let engine =
        Arc::new(NativeAudioEngine::with_resolver(config, Arc::new(loopback_resolver(server))));
    let solver = Arc::new(Ready(StaticScriptSolver::new(N_SCRIPT)));
    let premium = InnerTubeResolver::new(server.base_url(), true, PolitenessConfig::for_tests())
        .with_script_solver(Some(Arc::clone(&solver) as Arc<dyn ScriptSolver>))
        .with_web_music_only();
    let resolver = PremiumResolver::new(
        Arc::new(loopback_resolver(server)),
        premium,
        solver,
        Default::default(),
    );
    (Arc::clone(&resolver), PremiumRoute(resolver), engine)
}

#[test]
fn premium_asks_the_other_signed_in_client_for_a_station_without_a_playlist() {
    let server = FakeServer::start(PlayerMode::LiveAdaptive);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_enabled(true);
    premium.set_account_for_test(account());
    let request = ResolveRequest {
        video_id: "station".to_owned(),
        mode: AccountMode::Session,
        session: Some(account()),
        cancel: None,
        quality: Default::default(),
    };
    assert!(route.resolve(&request).is_err());
    let clients: Vec<String> = server
        .state
        .lock()
        .unwrap()
        .player_requests
        .iter()
        .filter_map(|request| request.headers.get("x-youtube-client-name").cloned())
        .collect();
    assert!(clients.contains(&"67".to_owned()) && clients.contains(&"7".to_owned()), "{clients:?}");
}

fn account() -> Session {
    Session::from_cookie_header(format!("SAPISID={SECRET}; SID=another-{SECRET}"))
        .with_auth_user(0)
        .with_visitor_data("test-visitor")
}

fn carries_account(request: &Recorded) -> bool {
    request.headers.contains_key("cookie") || request.headers.contains_key("authorization")
}

#[test]
fn premium_is_off_until_switched_on_and_then_keeps_the_account_off_the_media_host() {
    let server = FakeServer::start(PlayerMode::Premium);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_account_for_test(account());
    let _ = route.resolve(&signed_out("v"));
    assert!(server.state.lock().unwrap().player_requests.iter().all(|r| !carries_account(r)));
    premium.set_enabled(true);
    // A click with nothing solved ahead waits for the account's answer.
    assert_eq!(route.resolve(&signed_out("w")).expect("cold click").itag, 774);
    route.upcoming("v");
    premium.wait_ahead();
    let stream = route.resolve(&signed_out("v")).expect("premium");
    assert_eq!((stream.itag, stream.client_label, stream.signed_in), (774, "web_music", true));
    let (mut source, _, _) = ytm_native_audio::source::RangedSource::new(
        Http::new(Duration::from_secs(2), 1024),
        stream.url.clone(),
        stream.user_agent.clone(),
        stream.content_length,
        Arc::new(AtomicBool::new(false)),
    );
    let mut first = [0u8; 16];
    source.read_exact(&mut first).expect("media");
    let state = server.state.lock().unwrap();
    assert!(state.player_requests.iter().any(carries_account));
    assert!(!state.media_requests.is_empty());
    assert!(!state.media_requests.iter().any(carries_account));
}

#[test]
fn a_song_without_premium_plays_in_normal_quality_and_says_so() {
    let server = FakeServer::start(PlayerMode::Ok);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_account_for_test(profiled(false));
    premium.set_enabled(true);
    let account_requests = || {
        let state = server.state.lock().unwrap();
        state.player_requests.iter().filter(|request| carries_account(request)).count()
    };
    for (index, id) in ["a", "b", "c"].into_iter().enumerate() {
        route.upcoming(id);
        premium.wait_ahead();
        // Asked once per song, never again for the same one.
        route.upcoming(id);
        premium.wait_ahead();
        assert!(route.resolve(&signed_out(id)).expect("the signed-in reply").signed_in);
        assert_eq!(account_requests(), index + 1);
        if index < 2 {
            assert_eq!(premium.status_for(Some(id)), PremiumStatus::NotOffered);
            assert_eq!(premium.status_for(Some("other")), PremiumStatus::Normal);
        }
    }
    // Three in a row: stop asking.
    assert!(matches!(premium.status(), PremiumStatus::OffForSession(_)));
    route.upcoming("d");
    premium.wait_ahead();
    assert!(!route.resolve(&signed_out("d")).expect("signed out").signed_in);
    assert_eq!(account_requests(), 3);
}

#[test]
fn premium_block_and_protection_are_never_followed_by_the_signed_out_route() {
    for (mode, stop) in [(PlayerMode::BotCheck, true), (PlayerMode::DrmOnly, false)] {
        let server = FakeServer::start(mode);
        let (premium, route, _engine) = premium_route(&server);
        premium.set_account_for_test(account());
        premium.set_enabled(true);
        route.upcoming("v");
        premium.wait_ahead();
        let error = route.resolve(&signed_out("v")).unwrap_err();
        assert_eq!(error.stop_signal().is_some(), stop, "{error}");
        assert_eq!(server.counts().1, 1);
    }
}

#[test]
fn a_refused_premium_address_is_asked_for_afresh_and_the_route_stays_on() {
    let server = FakeServer::start(PlayerMode::Premium);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_account_for_test(account());
    premium.set_enabled(true);
    route.resolve(&signed_out("v")).expect("premium");
    let asked = server.counts().1;
    route.media_refused("v");
    assert_eq!(premium.status(), PremiumStatus::Active);
    let again = route.resolve(&signed_out("v")).expect("a fresh address");
    assert_eq!((again.itag, server.counts().1), (774, asked + 1));
}

#[test]
fn an_expired_premium_address_is_solved_again_once() {
    let server = FakeServer::start(PlayerMode::PremiumExpired);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_account_for_test(account());
    premium.set_enabled(true);
    route.upcoming("v");
    premium.wait_ahead();
    // Refused although solved ahead, and past its own expiry time.
    route.media_refused("v");
    assert_eq!(premium.status(), PremiumStatus::Active);
    let asked = server.counts().1;
    let again = route.resolve(&signed_out("v")).expect("solved again");
    assert_eq!((again.itag, server.counts().1), (774, asked + 1));
}

#[test]
fn public_tracks_never_use_the_account_and_own_uploads_do() {
    let server = FakeServer::start(PlayerMode::Ok);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_account_for_test(account());
    let mut as_account = signed_out("public");
    as_account.mode = AccountMode::Session;
    as_account.session = Some(account());
    route.resolve(&as_account).expect("public");
    assert!(server.state.lock().unwrap().player_requests.iter().all(|r| !carries_account(r)));
    route.own_upload("mine");
    let _ = route.resolve(&signed_out("mine"));
    assert!(server.state.lock().unwrap().player_requests.iter().any(carries_account));
}

#[test]
fn the_engine_plays_a_premium_stream_solved_ahead() {
    let server = FakeServer::start(PlayerMode::Premium);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_account_for_test(account());
    premium.set_enabled(true);
    route.upcoming("v");
    premium.wait_ahead();
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::SignedOut;
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(route));
    engine.start().expect("start");
    engine.execute(Command::Navigate(NavigateTarget::video("v"))).expect("play");
    assert!(wait_until(Duration::from_secs(10), || !server
        .state
        .lock()
        .unwrap()
        .media_requests
        .is_empty()));
    assert!(wait_until(Duration::from_secs(10), || {
        engine.metrics().ended || engine.state().track_state == VideoState::Playing
    }));
    let state = server.state.lock().unwrap();
    assert!(state.player_requests.iter().any(carries_account));
    assert!(!state.media_requests.iter().any(carries_account));
    drop(state);
    let _ = engine.shutdown();
}

/// Counts player requests and then answers from a fixed stream.
struct Counting {
    inner: StaticResolver,
    asked: Arc<Mutex<Vec<String>>>,
}

impl StreamResolver for Counting {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        self.asked.lock().unwrap().push(request.video_id.clone());
        self.inner.resolve(request)
    }
}

fn counting_engine(
    server: &FakeServer,
    politeness: PolitenessConfig,
) -> (NativeAudioEngine, Arc<Mutex<Vec<String>>>) {
    let mut config = test_config(server, OutputConfig::Null);
    config.politeness = politeness;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let resolver = Counting {
        inner: StaticResolver::ok(local_stream(server, "count")),
        asked: Arc::clone(&asked),
    };
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(resolver));
    engine.start().unwrap();
    (engine, asked)
}

#[test]
fn quick_skipping_asks_only_for_the_last_track() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut politeness = PolitenessConfig::for_tests();
    politeness.skip_debounce = Duration::from_millis(300);
    politeness.preload_delay = Duration::from_secs(60);
    let (engine, asked) = counting_engine(&server, politeness);
    engine.execute(Command::Navigate(NavigateTarget::video("first"))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || !asked.lock().unwrap().is_empty()));
    for id in ["second", "third", "fourth"] {
        engine.execute(Command::Navigate(NavigateTarget::video(id))).unwrap();
    }
    assert!(wait_until(Duration::from_secs(5), || asked.lock().unwrap().len() >= 2));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(*asked.lock().unwrap(), vec!["first".to_owned(), "fourth".to_owned()]);
    engine.shutdown().unwrap();
}

#[test]
fn renewed_cookies_keep_the_preloaded_track() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::Session;
    let session = |cookie: &str| {
        Session::from_cookie_header(cookie).with_account(ytm_api::AccountProfile {
            name: "A".to_owned(),
            handle: None,
            channel_id: Some("UC_A".to_owned()),
            datasync_id: None,
            avatar: None,
            is_premium: true,
            membership_unknown: false,
        })
    };
    config.session = Some(session("SAPISID=first"));
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("one")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "two".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        backend.preloaded_video_id().as_deref() == Some("two")
    }));
    backend.set_session(Some(session("SAPISID=renewed")));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(backend.preloaded_video_id().as_deref(), Some("two"));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn the_retry_after_an_expired_link_stays_paused() {
    let server = FakeServer::start(PlayerMode::ExpireMidMedia);
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("paused")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || server.counts().2 >= 2));
    block_on(backend.execute(Command::Pause)).unwrap();
    assert!(wait_until(Duration::from_secs(5), || server.counts().2 >= 3), "no retry");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(backend.state().track_state, VideoState::Paused);
    block_on(backend.shutdown()).unwrap();
}

struct SlowResolver(StaticResolver);

impl ytm_native_audio::StreamResolver for SlowResolver {
    fn resolve(
        &self,
        request: &ResolveRequest,
    ) -> Result<ytm_native_audio::ResolvedStream, ytm_native_audio::NativeAudioError> {
        std::thread::sleep(Duration::from_millis(400));
        ytm_native_audio::StreamResolver::resolve(&self.0, request)
    }
}

#[test]
fn pause_while_loading_keeps_the_queue_for_the_next_play() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    config.api = Some(Arc::new(ytm_api::DemoApi::new()));
    let resolver = SlowResolver(StaticResolver::ok(local_stream(&server, "slow")));
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(resolver));
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("demo_track_01"))).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        engine.state().track_state == VideoState::Buffering
    }));
    engine.execute(Command::Pause).unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        engine.state().track_state == VideoState::Paused
    }));
    engine.execute(Command::Play).unwrap();
    assert!(wait_until(Duration::from_secs(4), || {
        engine.state().queue.as_ref().is_some_and(|queue| queue.len() > 2)
    }));
    engine.shutdown().unwrap();
}

#[test]
fn premium_status_changes_are_announced_not_polled() {
    let server = FakeServer::start(PlayerMode::Ok);
    let (premium, _route, _engine) = premium_route(&server);
    let seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counted = Arc::clone(&seen);
    premium.set_waker(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    let at = |step: &str, before: u64| {
        let now = seen.load(Ordering::SeqCst);
        assert!(now > before, "{step} was not announced");
        assert_eq!(now, premium.revision());
        now
    };
    premium.set_enabled(true);
    let switched = at("switching on", 0);
    premium.set_enabled(true);
    assert_eq!(seen.load(Ordering::SeqCst), switched, "no change, no repaint");
    premium.set_account_for_test(account());
    at("signing in", switched);
}

struct Unprepared(StaticScriptSolver, AtomicBool);

impl ScriptSolver for Unprepared {
    fn ensure_script(&self) -> Result<PlayerScript, ScriptError> {
        self.0.ensure_script()
    }

    fn solve(
        &self,
        script: &PlayerScript,
        sig: Option<&str>,
        n: Option<&str>,
    ) -> Result<Solutions, ScriptError> {
        self.0.solve(script, sig, n)
    }
}

impl PreparingSolver for Unprepared {
    fn ready(&self) -> bool {
        self.1.load(Ordering::SeqCst)
    }

    fn prepare(&self) -> Result<(), ScriptError> {
        self.1.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn preparing_is_announced_when_it_starts_and_when_it_ends() {
    let server = FakeServer::start(PlayerMode::Ok);
    let solver = Arc::new(Unprepared(StaticScriptSolver::new(N_SCRIPT), AtomicBool::new(false)));
    let inner = InnerTubeResolver::new(server.base_url(), true, PolitenessConfig::for_tests())
        .with_script_solver(Some(Arc::clone(&solver) as Arc<dyn ScriptSolver>))
        .with_web_music_only();
    let premium = PremiumResolver::new(
        Arc::new(loopback_resolver(&server)),
        inner,
        solver,
        Default::default(),
    );
    premium.set_enabled(true);
    premium.set_account_for_test(account());
    assert_eq!(premium.status(), PremiumStatus::Waiting);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (log, weak) = (Arc::clone(&seen), Arc::downgrade(&premium));
    premium.set_waker(move || {
        if let Some(premium) = weak.upgrade() {
            log.lock().unwrap().push(premium.status());
        }
    });
    premium.prepare();
    assert!(wait_until(Duration::from_secs(5), || {
        seen.lock().unwrap().last() == Some(&PremiumStatus::Active)
    }));
    assert_eq!(seen.lock().unwrap().len(), 2, "one at the start, one at the end");
}

#[test]
fn a_long_queue_fetches_more_near_its_end() {
    let server = FakeServer::start(PlayerMode::Ok);
    let stream = local_stream(&server, "radio");
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::Null;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    config.api = Some(Arc::new(ytm_api::DemoApi::new()));
    let resolver = Arc::new(StaticResolver::ok(stream));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("demo_track_01"))).unwrap();
    let len = || engine.state().queue.map_or(0, |queue| queue.items.len());
    assert!(wait_until(Duration::from_secs(5), || len() > 2));
    std::thread::sleep(Duration::from_millis(200));
    let first = len();
    engine.execute(Command::PlayQueueIndex(first - 2)).unwrap();
    assert!(wait_until(Duration::from_secs(5), || len() > first), "stuck at {first}");
    let queue = engine.state().queue.unwrap();
    let mut ids: Vec<_> = queue.items.iter().map(|item| item.video_id.clone()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), queue.items.len(), "no song appears twice");
    engine.shutdown().unwrap();
}

/// A route whose signed-out side answers from a fixed stream and whose account
/// side asks `server` with `solver`.
fn premium_over(
    server: &FakeServer,
    base: Arc<dyn StreamResolver>,
    solver: Arc<dyn PreparingSolver>,
) -> (Arc<PremiumResolver>, PremiumRoute) {
    let inner = InnerTubeResolver::new(server.base_url(), true, PolitenessConfig::for_tests())
        .with_script_solver(Some(Arc::clone(&solver) as Arc<dyn ScriptSolver>))
        .with_web_music_only();
    let premium = PremiumResolver::new(base, inner, solver, Default::default());
    premium.set_account_for_test(account());
    premium.set_enabled(true);
    (Arc::clone(&premium), PremiumRoute(premium))
}

fn account_requests(server: &FakeServer) -> usize {
    let state = server.state.lock().unwrap();
    state.player_requests.iter().filter(|request| carries_account(request)).count()
}

struct StoppedBase;

impl StreamResolver for StoppedBase {
    fn resolve(&self, _: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        Err(ResolutionError::Stopped { reason: "bot check".to_owned() }.into())
    }

    fn stop_message(&self) -> Option<String> {
        Some("bot check".to_owned())
    }
}

#[test]
fn a_stop_of_the_signed_out_route_stops_the_account_route_too() {
    let server = FakeServer::start(PlayerMode::Premium);
    let solver = Arc::new(Unprepared(StaticScriptSolver::new(N_SCRIPT), AtomicBool::new(false)));
    let (premium, route) = premium_over(&server, Arc::new(StoppedBase), Arc::clone(&solver) as _);
    assert!(matches!(premium.status(), PremiumStatus::Stopped(_)));
    premium.prepare();
    route.upcoming("v");
    premium.wait_ahead();
    assert!(route.resolve(&signed_out("v")).unwrap_err().stop_signal().is_some());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!solver.ready(), "no player script after a stop");
    assert_eq!(server.counts().1, 0);
}

#[test]
fn an_account_failure_is_an_error_and_never_the_signed_out_route() {
    for (mode, tries) in [(PlayerMode::SignInAgain, 1), (PlayerMode::ServerError, TRIES)] {
        let server = FakeServer::start(mode);
        let base = Arc::new(StaticResolver::ok(local_stream(&server, "a")));
        let solver = Arc::new(Ready(StaticScriptSolver::new(N_SCRIPT)));
        let (premium, route) = premium_over(&server, base, solver);
        route.resolve(&signed_out("a")).expect_err("no normal quality instead");
        assert_eq!(account_requests(&server), tries, "{:?}", premium.status());
    }
}

/// The signed-out route must not be asked at all with Premium on.
#[test]
fn a_premium_account_never_asks_the_signed_out_route() {
    let server = FakeServer::start(PlayerMode::Premium);
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let base = Arc::new(Counting {
        inner: StaticResolver::ok(local_stream(&server, "a")),
        asked: Arc::clone(&asked),
    });
    let solver = Arc::new(Ready(StaticScriptSolver::new(N_SCRIPT)));
    let (premium, route) = premium_over(&server, base, solver);
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::SignedOut;
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(route));
    engine.start().expect("start");
    for id in ["a", "b", "c", "a"] {
        engine.execute(Command::Navigate(NavigateTarget::video(id))).expect("play");
        std::thread::sleep(Duration::from_millis(50));
    }
    for step in 0..30 {
        engine.execute(Command::SeekTo(f64::from(step % 3) * 0.2)).expect("seek");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(wait_until(Duration::from_secs(10), || {
        engine.metrics().ended || engine.state().track_state == VideoState::Playing
    }));
    assert!(asked.lock().unwrap().is_empty(), "{:?}", asked.lock().unwrap());
    assert_eq!(premium.status(), PremiumStatus::Active);
    let _ = engine.shutdown();
}

/// Holds the account request just before it is sent.
struct Gate {
    inner: StaticScriptSolver,
    reached: AtomicBool,
    open: AtomicBool,
}

impl ScriptSolver for Gate {
    fn ensure_script(&self) -> Result<PlayerScript, ScriptError> {
        self.reached.store(true, Ordering::SeqCst);
        wait_until(Duration::from_secs(5), || self.open.load(Ordering::SeqCst));
        self.inner.ensure_script()
    }

    fn solve(
        &self,
        script: &PlayerScript,
        sig: Option<&str>,
        n: Option<&str>,
    ) -> Result<Solutions, ScriptError> {
        self.inner.solve(script, sig, n)
    }
}

impl PreparingSolver for Gate {
    fn ready(&self) -> bool {
        true
    }

    fn prepare(&self) -> Result<(), ScriptError> {
        Ok(())
    }
}

#[test]
fn switching_off_or_signing_out_cancels_the_request_made_ahead() {
    for sign_out in [false, true] {
        let server = FakeServer::start(PlayerMode::Premium);
        let gate = Arc::new(Gate {
            inner: StaticScriptSolver::new(N_SCRIPT),
            reached: AtomicBool::new(false),
            open: AtomicBool::new(false),
        });
        let base = Arc::new(StaticResolver::ok(local_stream(&server, "v")));
        let (premium, route) = premium_over(&server, base, Arc::clone(&gate) as _);
        route.upcoming("v");
        assert!(wait_until(Duration::from_secs(5), || gate.reached.load(Ordering::SeqCst)));
        if sign_out {
            premium.set_account_for_test(Session::from_cookie_header(String::new()));
        } else {
            premium.set_enabled(false);
        }
        gate.open.store(true, Ordering::SeqCst);
        premium.wait_ahead();
        assert_eq!(account_requests(&server), 0);
    }
}

#[test]
fn the_status_is_active_only_while_a_premium_stream_plays() {
    let server = FakeServer::start(PlayerMode::Premium);
    let base = Arc::new(StaticResolver::ok(local_stream(&server, "v")));
    let solver = Arc::new(Ready(StaticScriptSolver::new(N_SCRIPT)));
    let (premium, route) = premium_over(&server, base, solver);
    assert_eq!(premium.status_for(Some("v")), PremiumStatus::Normal);
    route.resolve(&signed_out("v")).expect("cold click");
    assert_eq!(premium.status_for(Some("v")), PremiumStatus::Active);
    route.upcoming("v");
    premium.wait_ahead();
    route.resolve(&signed_out("v")).expect("premium");
    assert_eq!(premium.status_for(Some("v")), PremiumStatus::Active);
}

/// A signed-out route that can be stopped from outside.
#[derive(Default)]
struct StoppableBase(AtomicBool);

impl StreamResolver for StoppableBase {
    fn resolve(&self, _: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        Err(ResolutionError::Stopped { reason: "bot check".to_owned() }.into())
    }

    fn stop_message(&self) -> Option<String> {
        self.0.load(Ordering::SeqCst).then(|| "bot check".to_owned())
    }
}

#[test]
fn a_stop_during_the_wait_between_requests_sends_nothing() {
    for renewing in [false, true] {
        let server = FakeServer::start(PlayerMode::PremiumExpired);
        let base = Arc::new(StoppableBase::default());
        let solver = Arc::new(Ready(StaticScriptSolver::new(N_SCRIPT)));
        let mut politeness = PolitenessConfig::for_tests();
        politeness.min_request_interval = Duration::from_secs(1);
        let inner = InnerTubeResolver::new(server.base_url(), true, politeness)
            .with_script_solver(Some(Arc::clone(&solver) as Arc<dyn ScriptSolver>))
            .with_web_music_only();
        let premium = PremiumResolver::new(
            Arc::clone(&base) as Arc<dyn StreamResolver>,
            inner,
            solver,
            Default::default(),
        );
        premium.set_account_for_test(account());
        premium.set_enabled(true);
        let route = PremiumRoute(Arc::clone(&premium));
        // The first request starts the wait that the next one sits in.
        route.upcoming("v");
        premium.wait_ahead();
        assert_eq!(account_requests(&server), 1);
        let stop = {
            let base = Arc::clone(&base);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                base.0.store(true, Ordering::SeqCst);
            })
        };
        if renewing {
            route.media_refused("v");
            let error = route.resolve(&signed_out("v")).unwrap_err();
            assert!(error.stop_signal().is_some(), "{error}");
        } else {
            route.upcoming("w");
            premium.wait_ahead();
        }
        stop.join().unwrap();
        assert_eq!(account_requests(&server), 1, "renewing: {renewing}");
    }
}

#[test]
fn a_stop_set_on_the_engine_stops_premium_until_reset() {
    let server = FakeServer::start(PlayerMode::PremiumExpired);
    let solver = Arc::new(Unprepared(StaticScriptSolver::new(N_SCRIPT), AtomicBool::new(true)));
    let base = Arc::new(StaticResolver::ok(local_stream(&server, "v")));
    let (premium, route) = premium_over(&server, base, Arc::clone(&solver) as _);
    let config = test_config(&server, OutputConfig::Null);
    let mut engine = NativeAudioEngine::with_resolver(config, Arc::new(loopback_resolver(&server)));
    engine.attach_premium(Arc::clone(&premium));
    route.upcoming("v");
    premium.wait_ahead();
    assert_eq!(account_requests(&server), 1);

    // As the app does after a bot check found by another feature.
    engine.halt("bot check");
    assert!(matches!(premium.status(), PremiumStatus::Stopped(_)));
    route.media_refused("v");
    solver.1.store(false, Ordering::SeqCst);
    premium.prepare();
    route.upcoming("w");
    premium.wait_ahead();
    assert!(route.resolve(&signed_out("v")).unwrap_err().stop_signal().is_some());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!solver.ready(), "no player script after a stop");
    assert_eq!(account_requests(&server), 1);

    engine.clear_block();
    assert!(!matches!(premium.status(), PremiumStatus::Stopped(_)));
    solver.1.store(true, Ordering::SeqCst);
    route.upcoming("w");
    premium.wait_ahead();
    assert_eq!(account_requests(&server), 2);
}

#[test]
fn a_bot_check_met_in_the_background_is_published_once_without_a_command() {
    let server = FakeServer::start(PlayerMode::BotCheck);
    let base = Arc::new(StaticResolver::ok(local_stream(&server, "v")));
    let solver = Arc::new(Ready(StaticScriptSolver::new(N_SCRIPT)));
    let (premium, route) = premium_over(&server, base, solver);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.fallback = Some(recorder.clone());
    let mut engine = NativeAudioEngine::with_resolver(config, Arc::new(loopback_resolver(&server)));
    engine.attach_premium(Arc::clone(&premium));
    engine.start().unwrap();

    route.upcoming("v");
    assert!(wait_until(Duration::from_secs(5), || !recorder.requests().is_empty()));
    route.upcoming("w");
    premium.wait_ahead();
    std::thread::sleep(Duration::from_millis(200));
    let events = recorder.requests();
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].stopped);
    assert_eq!(events[0].error_label, "bot_check");
    assert!(engine.stop_message().is_some());
    assert!(matches!(premium.status(), PremiumStatus::Stopped(_)));
    assert_eq!(account_requests(&server), 1);
    engine.shutdown().unwrap();
}

/// A confirmed account whose profile says `member`.
fn profiled(member: bool) -> Session {
    account().with_account(ytm_api::AccountProfile {
        name: "A".to_owned(),
        handle: None,
        channel_id: Some("UC_A".to_owned()),
        datasync_id: None,
        avatar: None,
        is_premium: member,
        membership_unknown: false,
    })
}

/// A Premium route over a signed-out side that records what it is asked.
fn watched_route(
    server: &FakeServer,
    solver: Arc<dyn PreparingSolver>,
) -> (Arc<PremiumResolver>, PremiumRoute, Arc<Mutex<Vec<String>>>) {
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let base = Arc::new(Counting {
        inner: StaticResolver::ok(local_stream(server, "a")),
        asked: Arc::clone(&asked),
    });
    let (premium, route) = premium_over(server, base, solver);
    (premium, route, asked)
}

fn ready() -> Arc<dyn PreparingSolver> {
    Arc::new(Ready(StaticScriptSolver::new(N_SCRIPT)))
}

/// A solver that takes ten seconds over the player script.
struct Slow(StaticScriptSolver);

impl ScriptSolver for Slow {
    fn ensure_script(&self) -> Result<PlayerScript, ScriptError> {
        std::thread::sleep(Duration::from_secs(10));
        self.0.ensure_script()
    }

    fn solve(
        &self,
        script: &PlayerScript,
        sig: Option<&str>,
        n: Option<&str>,
    ) -> Result<Solutions, ScriptError> {
        self.0.solve(script, sig, n)
    }
}

impl PreparingSolver for Slow {
    fn ready(&self) -> bool {
        true
    }

    fn prepare(&self) -> Result<(), ScriptError> {
        Ok(())
    }
}

#[test]
fn a_slow_premium_answer_is_waited_for() {
    let server = FakeServer::start(PlayerMode::Premium);
    let solver = Arc::new(Slow(StaticScriptSolver::new(N_SCRIPT)));
    let (_premium, route, asked) = watched_route(&server, solver);
    assert_eq!(route.resolve(&signed_out("a")).expect("premium").itag, 774);
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn one_server_error_is_tried_again() {
    let server = FakeServer::start(PlayerMode::PremiumAfterError);
    let (_premium, route, asked) = watched_route(&server, ready());
    assert_eq!(route.resolve(&signed_out("a")).expect("second try").itag, 774);
    assert_eq!(account_requests(&server), 2);
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn a_refused_premium_address_is_tried_three_times_and_pauses() {
    let server = FakeServer::start(PlayerMode::PremiumRefused);
    let (_premium, route, asked) = watched_route(&server, ready());
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::SignedOut;
    config.fallback = Some(recorder.clone());
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(route));
    engine.start().expect("start");
    engine.execute(Command::Navigate(NavigateTarget::video("a"))).expect("play");
    assert!(wait_until(Duration::from_secs(10), || !recorder.requests().is_empty()));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(account_requests(&server), 3);
    assert_eq!(recorder.requests()[0].error_label, "media_refused");
    assert!(!recorder.requests()[0].stopped);
    assert_eq!(engine.state().track_state, VideoState::Paused);
    assert!(asked.lock().unwrap().is_empty());
    let _ = engine.shutdown();
}

#[test]
fn an_account_still_being_checked_is_waited_for() {
    let server = FakeServer::start(PlayerMode::Premium);
    let (premium, route, asked) = watched_route(&server, ready());
    premium.set_account_for_test(Session::from_cookie_header(""));
    let mut waiting = signed_out("a");
    waiting.mode = AccountMode::Session;
    let confirmed = Arc::clone(&premium);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        confirmed.set_account_for_test(account());
    });
    assert_eq!(route.resolve(&waiting).expect("premium").itag, 774);
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn an_expired_address_is_replaced_without_the_signed_out_route() {
    let server = FakeServer::start(PlayerMode::PremiumExpired);
    let (_premium, route, asked) = watched_route(&server, ready());
    route.resolve(&signed_out("a")).expect("premium");
    // As on resume after a long pause: the address is past its time.
    assert_eq!(route.resolve(&signed_out("a")).expect("again").itag, 774);
    assert_eq!(account_requests(&server), 2);
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn three_songs_without_premium_do_not_send_a_member_back() {
    for member in [true, false] {
        let server = FakeServer::start(PlayerMode::Ok);
        let (premium, route, asked) = watched_route(&server, ready());
        premium.set_account_for_test(profiled(member));
        for id in ["u1", "u2", "u3"] {
            assert!(route.resolve(&signed_out(id)).expect("signed-in reply").signed_in);
        }
        let off = matches!(premium.status(), PremiumStatus::OffForSession(_));
        assert_eq!(off, !member);
        // Only a member's missing formats say something about the sign-in.
        assert_eq!(premium.formats_missing(), if member { 3 } else { 0 });
        let _ = route.resolve(&signed_out("song"));
        assert_eq!(asked.lock().unwrap().is_empty(), member);
    }
}

#[test]
fn play_after_a_refused_song_starts_again_where_it_paused() {
    let server = FakeServer::start(PlayerMode::RefusedMidway);
    let recorder = Arc::new(RecordingHandoff::new());
    let mut config = test_config(&server, OutputConfig::Null);
    config.fallback = Some(recorder.clone());
    let resolver = Arc::new(StaticResolver::ok(local_stream(&server, "v")));
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("v"))).unwrap();
    assert!(wait_until(Duration::from_secs(8), || !recorder.requests().is_empty()));
    assert_eq!(recorder.requests()[0].error_label, "media_refused");
    assert!(!recorder.requests()[0].stopped);
    assert!(wait_until(Duration::from_secs(2), || engine.state().track_state == VideoState::Paused));
    let paused_at = engine.state().video_progress;
    assert!(paused_at > 0.0, "nothing had played");

    server.state.lock().unwrap().mode = PlayerMode::Ok;
    engine.execute(Command::Play).unwrap();
    assert!(wait_until(Duration::from_secs(2), || engine.state().track_state != VideoState::Paused));
    // Set at the start of the new playback, before any sound: from the top it
    // would be nought here.
    assert!(engine.metrics().position_ms >= (paused_at * 1000.0) as u64);
    engine.shutdown().unwrap();
}

/// Stands for a stream fetched before the account was known: the first answer
/// is the ordinary one, later ones are the route's.
struct EarlyAnswer {
    route: PremiumRoute,
    early: Mutex<Option<ResolvedStream>>,
}

impl StreamResolver for EarlyAnswer {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        if let Some(stream) = self.early.lock().unwrap().take() {
            return Ok(stream);
        }
        self.route.resolve(request)
    }

    fn lacks_account(&self, stream: &ResolvedStream) -> bool {
        self.route.lacks_account(stream)
    }

    fn started_signed_out(&self, video_id: Option<&str>) {
        self.route.started_signed_out(video_id);
    }
}

#[test]
fn an_ordinary_stream_is_never_played_for_a_signed_in_premium_user() {
    let server = FakeServer::start(PlayerMode::Premium);
    let (premium, route, _engine) = premium_route(&server);
    let early = local_stream(&server, "v");
    assert!(!route.lacks_account(&early), "switch off");
    premium.set_enabled(true);
    assert!(!route.lacks_account(&early), "nobody signed in");
    premium.set_account_for_test(account());
    assert!(route.lacks_account(&early));
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::SignedOut;
    let resolver = EarlyAnswer { route, early: Mutex::new(Some(early)) };
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(resolver));
    engine.start().expect("start");
    engine.execute(Command::Navigate(NavigateTarget::video("v"))).expect("play");
    assert!(wait_until(Duration::from_secs(10), || account_requests(&server) == 1
        && premium.status_for(Some("v")) == PremiumStatus::Active));
    let _ = engine.shutdown();
}

/// Every answer is the ordinary signed-out route, even though the engine
/// believes a Premium account is signed in.
struct OrdinaryForever(InnerTubeResolver);

impl StreamResolver for OrdinaryForever {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        let mut ordinary = request.clone();
        ordinary.mode = AccountMode::SignedOut;
        ordinary.session = None;
        self.0.resolve(&ordinary)
    }

    fn lacks_account(&self, _stream: &ResolvedStream) -> bool {
        true
    }
}

#[test]
fn a_reply_that_stays_ordinary_is_bounded_and_does_not_play() {
    let server = FakeServer::start(PlayerMode::Ok);
    let mut config = test_config(&server, OutputConfig::Null);
    config.account_mode = AccountMode::SignedOut;
    let resolver = OrdinaryForever(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(resolver));
    engine.start().expect("start");
    engine.execute(Command::Navigate(NavigateTarget::video("v"))).expect("play");
    let settled = wait_until(Duration::from_secs(5), || {
        engine.last_failure().is_some()
            || engine.state().track_state == VideoState::Paused
            || server.counts().2 > 0
    });
    assert!(settled, "engine neither paused nor played");
    let (_, player_requests, media_requests) = server.counts();
    let state = engine.state();
    let failure = engine.last_failure();
    assert!(player_requests <= 2, "resolve looped: {player_requests} player requests");
    assert!(
        failure.is_some() && state.track_state == VideoState::Paused && media_requests == 0,
        "ordinary stream played or no clear error: player_requests={player_requests} \
         media_requests={media_requests} state={:?} failure={:?}",
        state.track_state,
        failure.map(|error| error.to_string())
    );
    let _ = engine.shutdown();
}

#[test]
fn renewed_cookies_keep_what_is_known_about_songs() {
    for (mode, status) in
        [(PlayerMode::Premium, PremiumStatus::Active), (PlayerMode::Ok, PremiumStatus::NotOffered)]
    {
        let server = FakeServer::start(mode);
        let (premium, route, _engine) = premium_route(&server);
        premium.set_account_for_test(profiled(true));
        premium.set_enabled(true);
        route.upcoming("next");
        premium.wait_ahead();
        route.resolve(&signed_out("v")).expect("playing");
        let asked = account_requests(&server);
        premium.set_account_for_test(profiled(true).with_visitor_data("renewed"));
        assert_eq!(premium.status_for(Some("v")), status);
        route.resolve(&signed_out("next")).expect("kept");
        assert_eq!(account_requests(&server), asked, "solved ahead before the renewal");
        // Another account starts clean.
        premium.set_account_for_test(profiled(true).with_auth_user(1));
        assert_eq!(premium.status_for(Some("v")), PremiumStatus::Normal);
    }
}

#[test]
fn a_song_with_nothing_higher_says_so() {
    assert_eq!(PremiumStatus::NotOffered.line(), "YouTube offers no higher quality for this song.");
    let server = FakeServer::start(PlayerMode::PremiumAndStandard);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_account_for_test(account());
    premium.set_enabled(true);
    let mut request = signed_out("v");
    request.quality.level = ytm_native_audio::quality::QualityLevel::High;
    let stream = route.resolve(&request).expect("lower level");
    assert_eq!(stream.itag, 251);
    assert!(stream.audio.offered.contains(&774));
    assert_eq!(premium.status_for(Some("v")), PremiumStatus::BySetting);
}

#[test]
fn the_signed_in_player_request_carries_the_live_client_version() {
    for (live, sent) in [(Some("1.20261221.01.00"), "1.20261221.01.00"), (None, "1.20260707.12.00")]
    {
        let server = FakeServer::start(PlayerMode::Premium);
        let resolver =
            InnerTubeResolver::new(server.base_url(), true, PolitenessConfig::for_tests())
                .with_script_solver(Some(Arc::new(StaticScriptSolver::new(N_SCRIPT))))
                .with_web_music_only()
                .with_client_version(move || live.map(str::to_owned));
        let mut request = signed_out("v");
        request.mode = AccountMode::Session;
        request.session = Some(account());
        resolver.resolve(&request).expect("answer");
        let state = server.state.lock().unwrap();
        let player = state.player_requests.last().expect("asked");
        assert_eq!(player.headers["x-youtube-client-version"], sent);
        assert!(player.body.contains(&format!("\"clientVersion\":\"{sent}\"")));
    }
}

#[test]
fn a_run_of_podcast_episodes_leaves_premium_on_for_music() {
    let server = FakeServer::start(PlayerMode::Episode);
    let (premium, route, _engine) = premium_route(&server);
    // Even an account that is not known to be a member.
    premium.set_account_for_test(profiled(false));
    premium.set_enabled(true);
    for (index, id) in ["a", "b", "c", "d", "e"].into_iter().enumerate() {
        let stream = route.resolve(&signed_out(id)).expect("the signed-in reply");
        assert_eq!((stream.itag, stream.signed_in), (251, true));
        assert!(!route.lacks_account(&stream), "the guard lets it play");
        assert_eq!(premium.status_for(Some(id)), PremiumStatus::NotOfferedEpisode);
        assert_eq!(account_requests(&server), index + 1, "asked once");
    }
    assert_eq!(premium.status(), PremiumStatus::Active);
}

/// Told that a video is an episode, the player shows the show's name whatever
/// the replies call it, and keeps that through a restart.
#[test]
fn an_episode_keeps_its_show_name_through_a_restore() {
    let server = FakeServer::start(PlayerMode::Ok);
    let start = || {
        let config = test_config(&server, OutputConfig::Null);
        let resolver = Arc::new(InnerTubeResolver::new(
            config.api_base_url.clone(),
            true,
            config.politeness.clone(),
        ));
        let backend = NativeAudioBackend::with_resolver(config, resolver);
        block_on(backend.start()).unwrap();
        backend
    };
    let first = start();
    let tags = vec![("v1".to_owned(), "The Show".to_owned())];
    block_on(first.execute(Command::Episodes(tags))).unwrap();
    block_on(first.execute(Command::Navigate(NavigateTarget::video("v1")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || first.metrics().first_sound_ms.is_some()));
    let saved = first.state();
    let track = saved.track.clone().expect("track");
    assert_eq!((track.author.as_str(), track.podcast.as_deref()), ("The Show", Some("The Show")));
    assert_eq!(saved.queue.as_ref().unwrap().items[0].author, "The Show");
    block_on(first.shutdown()).unwrap();

    let second = start();
    block_on(second.restore_playback_session(&saved)).unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        second.state().track.is_some_and(|t| t.author == "The Show" && t.podcast.is_some())
    }));
    block_on(second.shutdown()).unwrap();
}

/// The podcast flag alone, without the reply saying so, keeps a short episode
/// out of the count that switches Premium off.
#[test]
fn flagged_episodes_leave_premium_on_for_music() {
    let server = FakeServer::start(PlayerMode::Ok);
    let (premium, route, _engine) = premium_route(&server);
    premium.set_account_for_test(profiled(false));
    premium.set_enabled(true);
    for id in ["a", "b", "c", "d", "e"] {
        route.episode(id);
        route.resolve(&signed_out(id)).expect("the signed-in reply");
        assert_eq!(premium.status_for(Some(id)), PremiumStatus::NotOfferedEpisode);
    }
    assert_eq!(premium.status(), PremiumStatus::Active);
}

/// Signed in while a song plays its signed-out stream: the account is asked
/// once, nothing jumps, and the next seek or resume uses its answer.
#[test]
fn signing_in_mid_song_asks_once_and_switches_at_the_next_pause_or_seek() {
    for by_seek in [true, false] {
        let server = FakeServer::start(PlayerMode::Premium);
        let (premium, route, _engine) = premium_route(&server);
        premium.set_enabled(true);
        let mut config = test_config(&server, OutputConfig::Null);
        config.account_mode = AccountMode::SignedOut;
        // The first answer is the signed-out one; later ones are the route's.
        let resolver = EarlyAnswer { route, early: Mutex::new(Some(local_stream(&server, "v"))) };
        let engine = NativeAudioEngine::with_resolver(config, Arc::new(resolver));
        engine.start().expect("start");
        engine.execute(Command::Navigate(NavigateTarget::video("v"))).expect("play");
        assert!(wait_until(Duration::from_secs(5), || engine.metrics().first_sound_ms.is_some()));
        engine.execute(Command::Pause).expect("pause");
        assert!(
            wait_until(Duration::from_secs(5), || engine.state().track_state == VideoState::Paused)
        );
        let (players, media) = (server.counts().1, server.counts().2);

        premium.set_account_for_test(profiled(true));
        engine.set_session(Some(profiled(true)));
        assert!(wait_until(Duration::from_secs(10), || account_requests(&server) == 1));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(premium.status_for(Some("v")), PremiumStatus::StartedSignedOut);
        assert_eq!(server.counts().2, media, "no media until the listener acts");
        assert_eq!(engine.state().track_state, VideoState::Paused);
        // Renewed cookies ask nothing more.
        engine.set_session(Some(profiled(true).with_visitor_data("renewed")));

        if by_seek {
            engine.execute(Command::SeekTo(0.2)).expect("seek");
        } else {
            engine.execute(Command::Play).expect("resume");
        }
        assert!(wait_until(Duration::from_secs(10), || server.counts().2 > media
            && premium.status_for(Some("v")) == PremiumStatus::Active));
        if by_seek {
            assert!(wait_until(Duration::from_secs(5), || engine.state().track_state
                == VideoState::Paused));
        }
        assert_eq!(account_requests(&server), 1, "asked once");
        assert_eq!(server.counts().1, players + 1, "one more player request in all");
        let _ = engine.shutdown();
    }
}

fn prepare_backend(server: &FakeServer) -> NativeAudioBackend {
    let config = test_config(server, OutputConfig::Null);
    let resolver = Arc::new(InnerTubeResolver::new(
        config.api_base_url.clone(),
        true,
        config.politeness.clone(),
    ));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    backend
}

#[test]
fn a_prepared_song_is_asked_for_once_and_preparations_are_spaced() {
    let server = FakeServer::start(PlayerMode::Ok);
    let backend = prepare_backend(&server);
    backend.prepare("v1", true);
    assert!(wait_until(Duration::from_secs(5), || server.counts().1 == 1));
    // Too soon after the first: nothing is asked.
    backend.prepare("v2", true);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((server.counts().1, server.counts().2), (1, 0), "no media before a click");
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("v1")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    assert_eq!(server.counts().1, 1, "the click reused the answer");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_refused_preparation_ends_preparing() {
    for mode in [PlayerMode::BotCheck, PlayerMode::Forbidden, PlayerMode::ThrottleOnce] {
        let server = FakeServer::start(mode);
        let backend = prepare_backend(&server);
        backend.prepare("v1", true);
        assert!(wait_until(Duration::from_secs(5), || server.counts().1 >= 1));
        std::thread::sleep(Duration::from_millis(2300));
        let asked = server.counts();
        backend.prepare("v2", true);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(server.counts(), asked);
        block_on(backend.shutdown()).unwrap();
    }
}

#[test]
fn resting_is_spaced_and_gives_up_after_three_songs_nobody_clicked() {
    let server = FakeServer::start(PlayerMode::Ok);
    let backend = prepare_backend(&server);
    let asked = || server.counts().1;
    let settle = |ms| std::thread::sleep(Duration::from_millis(ms));
    let prepare = |id: &str, hover| {
        backend.prepare(id, hover);
        settle(500);
    };
    prepare("v1", true);
    assert_eq!(asked(), 1);
    // 2.5 s later is still too soon for a resting pointer, not for a press.
    settle(2000);
    prepare("v2", true);
    assert_eq!(asked(), 1);
    prepare("v3", false);
    assert_eq!(asked(), 2);
    for (id, total) in [("v4", 3), ("v5", 4), ("v6", 4)] {
        settle(4600);
        prepare(id, true);
        assert_eq!(asked(), total, "{id}");
    }
    // A press still prepares, and a click lets resting prepare again.
    settle(1600);
    prepare("v7", false);
    assert_eq!(asked(), 5);
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("v8")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || asked() == 6));
    settle(5100);
    prepare("v9", true);
    assert_eq!(asked(), 7);
    block_on(backend.shutdown()).unwrap();
}

/// The first answer is held back until released, and leads nowhere.
struct FirstHeld {
    inner: InnerTubeResolver,
    calls: std::sync::atomic::AtomicUsize,
    release: AtomicBool,
}

impl StreamResolver for FirstHeld {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut stream = self.inner.resolve(request)?;
        if call == 0 {
            wait_until(Duration::from_secs(20), || self.release.load(Ordering::SeqCst));
            stream.url = "http://127.0.0.1:1/old-account".to_owned();
        }
        Ok(stream)
    }
}

#[test]
fn a_preparation_answered_after_an_account_change_is_not_used() {
    let server = FakeServer::start(PlayerMode::Ok);
    let config = test_config(&server, OutputConfig::Null);
    let resolver = Arc::new(FirstHeld {
        inner: InnerTubeResolver::new(config.api_base_url.clone(), true, config.politeness.clone()),
        calls: Default::default(),
        release: AtomicBool::new(false),
    });
    let backend = NativeAudioBackend::with_resolver(config, Arc::clone(&resolver) as _);
    block_on(backend.start()).unwrap();
    let calls = || resolver.calls.load(Ordering::SeqCst);
    backend.prepare("v1", false);
    assert!(wait_until(Duration::from_secs(5), || calls() == 1));
    // The event of a changed account; signed out throughout.
    backend.set_account_mode(AccountMode::SignedOut);
    std::thread::sleep(Duration::from_millis(2100));
    backend.prepare("v1", false);
    assert!(wait_until(Duration::from_secs(5), || calls() == 2));
    std::thread::sleep(Duration::from_millis(300));
    resolver.release.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(300));
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("v1")))).unwrap();
    assert!(wait_until(Duration::from_secs(5), || backend.metrics().first_sound_ms.is_some()));
    assert_eq!(calls(), 2, "the click reused the newer answer");
    block_on(backend.shutdown()).unwrap();
}
