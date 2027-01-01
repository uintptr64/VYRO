//! 200-track simulated soak: quick skip/next-style navigation must not leak
//! playback threads or memory, and must leave no old playback running.

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget};
use ytm_core::testing::block_on;
use ytm_native_audio::backend::NativeAudioBackend;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::resolver::{AudioCodec, ResolvedStream, StaticResolver};

const TONE_WEBM: &[u8] = include_bytes!("fixtures/tone_1s.webm");

struct MediaServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MediaServer {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        std::thread::spawn(move || serve(stream));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { addr, stop, handle: Some(handle) }
    }
}

impl Drop for MediaServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(mut stream: TcpStream) {
    use std::io::Write;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut start = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        let lower = header.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("range: bytes=") {
            start = rest.trim().split('-').next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }
    }
    // Small delay so an old, detached playback thread is visibly still alive.
    std::thread::sleep(Duration::from_millis(20));
    if start >= TONE_WEBM.len() {
        let _ = stream.write_all(
            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    let body = &TONE_WEBM[start..];
    let header = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        TONE_WEBM.len() - 1,
        TONE_WEBM.len(),
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
}

fn status_field(field: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(field) {
            return rest.trim().trim_end_matches(" kB").parse::<u64>().unwrap_or(0);
        }
    }
    0
}

#[test]
fn two_hundred_quick_tracks_do_not_leak_threads_or_memory() {
    let server = MediaServer::start();
    let stream = ResolvedStream {
        video_id: "soak".to_owned(),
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
    };
    let config = NativeAudioConfig {
        output: OutputConfig::Null,
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..NativeAudioConfig::default()
    };
    let backend = NativeAudioBackend::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    block_on(backend.start()).unwrap();
    // Let the server/worker threads settle before measuring.
    std::thread::sleep(Duration::from_millis(20));
    let threads_before = status_field("Threads:");
    let rss_before = status_field("VmRSS:");

    let started = Instant::now();
    let mut peak = threads_before;
    for index in 0..200 {
        let id = format!("track-{index:03}");
        block_on(backend.execute(Command::Navigate(NavigateTarget::video(id.clone())))).unwrap();
        // Wait until this track's playback thread is running, then immediately
        // navigate again (the quick-next case).
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = backend.state();
            if state.track.as_ref().map(|track| track.id.as_str()) == Some(id.as_str())
                && state.track_state == ytm_core::VideoState::Playing
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "track {id} never started: {:?}",
                backend.last_failure()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        peak = peak.max(status_field("Threads:"));
    }
    // A skipped track's playback thread is joined before the next one starts.
    // Its detached helpers need a moment to notice: the media reader (up to one
    // 50 ms cancel slice), the preload timer (10 ms here) and this test's server
    // threads (20 ms). A leaked thread never goes away.
    let max_expected = threads_before + 4;
    let settle_by = Instant::now() + Duration::from_secs(2);
    let mut threads_during = status_field("Threads:");
    peak = peak.max(threads_during);
    while threads_during > max_expected && Instant::now() < settle_by {
        std::thread::sleep(Duration::from_millis(10));
        threads_during = status_field("Threads:");
    }
    eprintln!("soak threads: before={threads_before} peak={peak} settled={threads_during}");
    assert!(
        threads_during <= max_expected,
        "thread growth over 200 quick tracks: before={threads_before}, during={threads_during}, peak={peak}"
    );
    block_on(backend.execute(Command::Pause)).unwrap();
    block_on(backend.shutdown()).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let threads_after = status_field("Threads:");
    assert!(
        threads_after <= threads_before + 2,
        "threads left after shutdown: before={threads_before}, after={threads_after}"
    );
    let rss_after = status_field("VmRSS:");
    if rss_before > 0 && rss_after > 0 {
        let growth_kb = rss_after.saturating_sub(rss_before);
        assert!(growth_kb < 64 * 1024, "RSS grew by {growth_kb} kB over 200 tracks");
    }
    assert!(started.elapsed() < Duration::from_secs(30));
}
