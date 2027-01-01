//! Playback speed at the engine seam: media-time duration, position, seek and
//! live speed changes, against a generated tone served from loopback.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ytm_api::testing::block_on;
use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget};
use ytm_core::models::VideoState;
use ytm_native_audio::backend::NativeAudioBackend;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::resolver::{AudioCodec, ResolvedStream, StaticResolver};
use ytm_native_audio::sink::Capture;

const TONE: &[u8] = include_bytes!("fixtures/tone_1s.webm");
const RATE: f64 = 48_000.0;

fn serve() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/tone.webm", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 2048];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let start = String::from_utf8_lossy(&buffer[..read])
                .to_ascii_lowercase()
                .lines()
                .find_map(|line| {
                    line.strip_prefix("range: bytes=")?.split('-').next()?.parse().ok()
                })
                .unwrap_or(0usize)
                .min(TONE.len());
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                TONE.len() - 1,
                TONE.len(),
                TONE.len() - start
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&TONE[start..]);
        }
    });
    url
}

fn backend(url: &str, capture: &Capture) -> NativeAudioBackend {
    let stream = ResolvedStream {
        video_id: "tone".to_owned(),
        url: url.to_owned(),
        itag: 251,
        mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
        codec: AudioCodec::Opus,
        bitrate_bps: None,
        content_length: Some(TONE.len() as u64),
        duration_ms: Some(1000),
        client_label: "test",
        user_agent: "test".to_owned(),
        signed_in: false,
        obtained_at: Instant::now(),
        audio: Default::default(),
        is_live: false,
        hls: false,
    };
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..NativeAudioConfig::default()
    };
    let backend = NativeAudioBackend::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    block_on(backend.start()).unwrap();
    backend
}

fn wait_until(seconds: u64, done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    done()
}

fn play(backend: &NativeAudioBackend, id: &str) {
    block_on(backend.execute(Command::Navigate(NavigateTarget::video(id)))).unwrap();
}

fn ended(backend: &NativeAudioBackend) -> bool {
    wait_until(15, || backend.metrics().ended)
}

#[test]
fn speed_clamps_and_scales_duration_and_position() {
    let url = serve();
    for speed in [0.5, 2.0] {
        let capture = Capture::default();
        let backend = backend(&url, &capture);
        backend.set_speed(speed);
        assert_eq!(backend.speed(), speed);
        play(&backend, "tone");
        assert!(ended(&backend), "{speed}x did not end: {:?}", backend.last_failure());
        let frames = capture.frames() as f64;
        let expected = RATE / f64::from(speed);
        assert!(
            (frames - expected).abs() / expected < 0.06,
            "{speed}x: {frames} output frames, expected about {expected}"
        );
        let position = backend.metrics().position_ms;
        assert!((900..=1100).contains(&position), "{speed}x: position {position} ms");
        assert_eq!(capture.opened(), 1, "{speed}x must stay on one output stream");
        block_on(backend.shutdown()).unwrap();
    }

    let capture = Capture::default();
    let backend = backend(&url, &capture);
    backend.set_speed(99.0);
    assert_eq!(backend.speed(), 2.0);
    backend.set_speed(0.01);
    assert_eq!(backend.speed(), 0.5);
    backend.set_speed(f32::NAN);
    assert_eq!(backend.speed(), 1.0);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn seeking_at_non_normal_speed_lands_in_media_time() {
    let url = serve();
    for speed in [0.5, 2.0] {
        let capture = Capture::default();
        let backend = backend(&url, &capture);
        backend.set_speed(speed);
        play(&backend, "tone");
        assert!(wait_until(5, || backend.metrics().position_ms > 150), "{speed}x did not start");
        block_on(backend.execute(Command::Pause)).unwrap();
        assert!(wait_until(5, || backend.state().track_state == VideoState::Paused));
        capture.clear();
        block_on(backend.execute(Command::SeekTo(0.5))).unwrap();
        assert!(
            wait_until(5, || {
                let position = backend.metrics().position_ms;
                (450..=550).contains(&position)
            }),
            "{speed}x seek landed at {} ms",
            backend.metrics().position_ms
        );
        block_on(backend.execute(Command::Play)).unwrap();
        assert!(ended(&backend), "{speed}x did not end after seek: {:?}", backend.last_failure());
        // Half a second of media remains, played at `speed`.
        let expected = RATE * 0.5 / f64::from(speed);
        let frames = capture.frames() as f64;
        assert!(
            (frames - expected).abs() / expected < 0.15,
            "{speed}x after seek: {frames} frames, expected about {expected}"
        );
        let position = backend.metrics().position_ms;
        assert!((900..=1100).contains(&position), "{speed}x end position {position} ms");
        block_on(backend.shutdown()).unwrap();
    }
}

#[test]
fn changing_speed_live_does_not_restart_the_track() {
    let url = serve();
    let capture = Capture::default();
    let backend = backend(&url, &capture);
    play(&backend, "tone");
    assert!(wait_until(5, || backend.metrics().position_ms > 200), "did not start");
    let before = backend.metrics().position_ms;
    backend.set_speed(2.0);
    assert_eq!(backend.speed(), 2.0);
    assert!(wait_until(5, || backend.metrics().position_ms > before));
    assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
    assert_eq!(capture.opened(), 1, "live speed change must not reopen the output");
    assert!(backend.last_failure().is_none());
    let frames = capture.frames() as f64;
    // Roughly 200 ms at 1x plus 800 ms at 2x.
    assert!(frames > RATE * 0.45 && frames < RATE * 0.9, "live change frames {frames}");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_speed_change_while_paused_applies_on_resume() {
    let url = serve();
    let capture = Capture::default();
    let backend = backend(&url, &capture);
    play(&backend, "tone");
    assert!(wait_until(5, || backend.metrics().position_ms > 150), "did not start");
    block_on(backend.execute(Command::Pause)).unwrap();
    assert!(wait_until(5, || backend.state().track_state == VideoState::Paused));
    backend.set_speed(0.5);
    assert_eq!(backend.speed(), 0.5);
    capture.clear();
    block_on(backend.execute(Command::Play)).unwrap();
    assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
    let frames = capture.frames() as f64;
    // Most of the second remains, played at half speed.
    assert!(frames > RATE * 1.2 && frames < RATE * 2.2, "paused change frames {frames}");
    assert_eq!(capture.opened(), 1);
    block_on(backend.shutdown()).unwrap();
}
