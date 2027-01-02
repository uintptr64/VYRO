//! Engine performance measurements against a local fake server with a simulated
//! network. Ignored by default; `scripts/engine-perf.sh` runs them.
//! Nothing leaves the machine. Public API only, so the same file measures an
//! older build.
//!
//! `BENCH_DIR` holds `opus-hi.webm`, `opus.webm`, `aac-hi.m4a`, `aac.m4a`;
//! `BENCH_RTT_MS` (80) and `BENCH_MBIT` (30) set the network. A new connection
//! costs two extra round trips (TCP + TLS 1.3).

#![allow(clippy::field_reassign_with_default)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget, QueueAddRequest};
use ytm_core::testing::block_on;
use ytm_native_audio::backend::NativeAudioBackend;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig};
use ytm_native_audio::decode::{DecodedAudio, StreamDecoder};
use ytm_native_audio::http::Http;
use ytm_native_audio::resolver::InnerTubeResolver;
use ytm_native_audio::sink::Capture;
use ytm_native_audio::source::RangedSource;
use ytm_native_audio::transition::TransitionSetting;

struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
/// Bytes of heap in use: tells a leak from memory the allocator keeps.
static LIVE: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards to the system allocator and only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

pub fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[derive(Default)]
struct Counts {
    connections: AtomicU64,
    api: AtomicU64,
    media: AtomicU64,
    bytes: AtomicU64,
}

pub struct Server {
    addr: SocketAddr,
    counts: Arc<Counts>,
    /// Container served: a file name in `BENCH_DIR`.
    song: Arc<Mutex<String>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let counts: Arc<Counts> = Arc::default();
        let song = Arc::new(Mutex::new("opus.webm".to_owned()));
        let files: Arc<Files> = Arc::default();
        let (c, s) = (Arc::clone(&counts), Arc::clone(&song));
        std::thread::Builder::new()
            .name("srv".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    c.connections.fetch_add(1, Ordering::SeqCst);
                    let (c, s, f) = (Arc::clone(&c), Arc::clone(&s), Arc::clone(&files));
                    let _ = std::thread::Builder::new().name("srv".into()).spawn(move || {
                        let _ = serve(stream, addr, &c, &s, &f);
                    });
                }
            })
            .unwrap();
        Self { addr, counts, song }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        let c = &self.counts;
        (
            c.api.load(Ordering::SeqCst),
            c.media.load(Ordering::SeqCst),
            c.bytes.load(Ordering::SeqCst),
            c.connections.load(Ordering::SeqCst),
        )
    }
}

type Files = Mutex<Vec<(String, Arc<Vec<u8>>)>>;
/// Voluntary context switches by thread id, with the thread's name.
type Switches = std::collections::HashMap<String, (String, u64)>;

fn load(files: &Files, name: &str) -> Arc<Vec<u8>> {
    let mut files = files.lock().unwrap();
    if let Some((_, data)) = files.iter().find(|(n, _)| n == name) {
        return Arc::clone(data);
    }
    let dir = std::env::var("BENCH_DIR").expect("BENCH_DIR");
    let data = Arc::new(std::fs::read(format!("{dir}/{name}")).expect("fixture"));
    files.push((name.to_owned(), Arc::clone(&data)));
    data
}

fn serve(
    stream: TcpStream,
    addr: SocketAddr,
    counts: &Counts,
    song: &Mutex<String>,
    files: &Files,
) -> std::io::Result<()> {
    let rtt = Duration::from_millis(env("BENCH_RTT_MS", 80));
    let bytes_per_second = env("BENCH_MBIT", 30) * 125_000;
    let jitter = env("BENCH_JITTER", 0) != 0;
    let mut seed = u64::from(stream.peer_addr()?.port()).wrapping_mul(2654435761) | 1;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below.max(1)
    };
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(240)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    // TCP and TLS handshakes.
    std::thread::sleep(rtt * 2);
    loop {
        let mut request = String::new();
        if reader.read_line(&mut request)? == 0 {
            return Ok(());
        }
        let (mut length, mut range) = (0usize, None);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            let line = line.to_ascii_lowercase();
            if let Some(v) = line.strip_prefix("content-length:") {
                length = v.trim().parse().unwrap_or(0);
            }
            if let Some(v) = line.strip_prefix("range: bytes=") {
                range = v.trim().split_once('-').map(|(a, b)| {
                    (a.parse::<usize>().unwrap_or(0), b.parse::<usize>().unwrap_or(usize::MAX))
                });
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        std::thread::sleep(rtt);
        if jitter && random(20) == 0 {
            std::thread::sleep(Duration::from_millis(200 + random(1200)));
        }
        let mut send = |status: &str, extra: &str, data: &[u8]| -> std::io::Result<()> {
            write!(writer, "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}\r\n", data.len())?;
            for piece in data.chunks(16 * 1024) {
                // A stall in the middle of a response, short of the read limit.
                if jitter && random(400) == 0 {
                    std::thread::sleep(Duration::from_millis(200 + random(2800)));
                }
                writer.write_all(piece)?;
                counts.bytes.fetch_add(piece.len() as u64, Ordering::SeqCst);
                let us = piece.len() as u64 * 1_000_000 / bytes_per_second;
                let us = if jitter { us / 2 + random(us + 1) } else { us };
                std::thread::sleep(Duration::from_micros(us));
            }
            Ok(())
        };
        let name = song.lock().unwrap().clone();
        if request.starts_with("POST /youtubei/v1/visitor_id") {
            counts.api.fetch_add(1, Ordering::SeqCst);
            send(
                "200 OK",
                "Content-Type: application/json\r\n",
                br#"{"responseContext":{"visitorData":"v"}}"#,
            )?;
        } else if request.starts_with("POST /youtubei/v1/player") {
            counts.api.fetch_add(1, Ordering::SeqCst);
            let video = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["videoId"].as_str().map(str::to_owned))
                .unwrap_or_default();
            let size = load(files, &name).len();
            let aac = name.ends_with("m4a");
            let hi = name.contains("-hi");
            let (itag, mime) = match (aac, hi) {
                (true, true) => (141, "audio/mp4; codecs=\"mp4a.40.2\""),
                (true, false) => (140, "audio/mp4; codecs=\"mp4a.40.2\""),
                (false, true) => (774, "audio/webm; codecs=\"opus\""),
                (false, false) => (251, "audio/webm; codecs=\"opus\""),
            };
            let reply = serde_json::json!({
                "responseContext": {"visitorData": "v"},
                "playabilityStatus": {"status": "OK"},
                "streamingData": {"adaptiveFormats": [{
                    "itag": itag, "mimeType": mime,
                    "url": format!("http://{addr}/media?video={video}&expire=4102444800"),
                    "contentLength": size.to_string(),
                    "approxDurationMs": "200000",
                    "bitrate": if hi { 256_000 } else { 128_000 }
                }]}
            })
            .to_string();
            send("200 OK", "Content-Type: application/json\r\n", reply.as_bytes())?;
        } else if let Some((from, last)) = range {
            counts.media.fetch_add(1, Ordering::SeqCst);
            let data = load(files, &name);
            let last = last.min(data.len() - 1);
            let extra = format!("Content-Range: bytes {from}-{last}/{}\r\n", data.len());
            send("206 Partial Content", &extra, &data[from.min(last)..=last])?;
        } else {
            send("404 Not Found", "", b"")?;
        }
    }
}

pub struct Rig {
    pub server: Server,
    backend: NativeAudioBackend,
    pub capture: Capture,
}

impl Rig {
    pub fn new(early_preload: bool) -> Self {
        let server = Server::start();
        Self::with_server(server, early_preload)
    }

    fn with_server(server: Server, early_preload: bool) -> Self {
        let capture = Capture::device(48_000, 960);
        let mut config = NativeAudioConfig::default();
        config.output = OutputConfig::TestCapture(capture.clone());
        config.api_base_url = server.url();
        config.allow_insecure_loopback_tests = true;
        if early_preload {
            config.politeness.preload_lead = Duration::from_secs(3600);
            config.politeness.preload_delay = Duration::from_millis(500);
        }
        let resolver =
            Arc::new(InnerTubeResolver::new(server.url(), true, config.politeness.clone()));
        let backend = NativeAudioBackend::with_resolver(config, resolver);
        block_on(backend.start()).unwrap();
        backend.set_transition(TransitionSetting::from_setting("gapless", 6));
        Self { server, backend, capture }
    }

    pub fn run(&self, command: Command) {
        block_on(self.backend.execute(command)).unwrap();
    }

    pub fn open(&self, id: &str) {
        self.run(Command::Navigate(NavigateTarget::video(id)));
    }

    pub fn queue(&self, id: &str) {
        self.run(Command::QueueAdd(QueueAddRequest {
            video_id: id.to_owned(),
            playlist_id: None,
            index: None,
        }));
    }

    /// From `act` to sound at the device: with `gap`, the first sound after a
    /// silence that began after the action.
    pub fn to_sound(&self, gap: bool, act: impl FnOnce()) -> f64 {
        let mut at = self.capture.samples().len();
        let began = Instant::now();
        act();
        let (mut silent, mut gapped) = (0, !gap);
        while began.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(2));
            let samples = self.capture.samples();
            for &sample in &samples[at..] {
                if sample.abs() < 1e-5 {
                    silent += 1;
                    gapped |= silent > 192;
                } else {
                    silent = 0;
                    if gapped {
                        return began.elapsed().as_secs_f64() * 1000.0;
                    }
                }
            }
            at = samples.len();
        }
        f64::NAN
    }

    fn settle(&self) {
        std::thread::sleep(Duration::from_millis(1500));
    }
}

fn metric(name: &str, value: f64) {
    println!("METRIC {name} {value:.1}");
}

fn status_kb(field: &str) -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|l| l.strip_prefix(field)?.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

/// Voluntary context switches of every thread that is not the harness's.
fn wakeups() -> Switches {
    let mut out = std::collections::HashMap::new();
    for task in std::fs::read_dir("/proc/self/task").into_iter().flatten().flatten() {
        let status = std::fs::read_to_string(task.path().join("status")).unwrap_or_default();
        let field = |f: &str| {
            status.lines().find_map(|l| l.strip_prefix(f)).map(|v| v.trim_start_matches(':').trim())
        };
        let name = field("Name").unwrap_or("?").to_owned();
        let count = field("voluntary_ctxt_switches").and_then(|v| v.parse().ok()).unwrap_or(0);
        out.insert(task.file_name().to_string_lossy().into_owned(), (name, count));
    }
    out
}

/// Process CPU time in ms (user + system, all threads).
fn cpu_ms() -> f64 {
    let mut total = 0.0;
    for task in std::fs::read_dir("/proc/self/task").into_iter().flatten().flatten() {
        // Nanoseconds on CPU; finer than the ticks of `stat`.
        let name = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        if !name.starts_with("ytm") {
            continue;
        }
        let stat = std::fs::read_to_string(task.path().join("schedstat")).unwrap_or_default();
        total += stat.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    }
    total / 1e6
}

#[test]
#[ignore]
fn clicks_and_skips() {
    let rig = Rig::new(false);
    metric("cold_click_ms", rig.to_sound(false, || rig.open("a")));
    let (api, media, _, conns) = rig.server.snapshot();
    metric("cold_click_requests", (api + media) as f64);
    metric("cold_click_connections", conns as f64);
    // A listener picks another song a while later.
    std::thread::sleep(Duration::from_secs(20));
    let before = rig.server.snapshot().3;
    metric("click_after_20s_ms", rig.to_sound(true, || rig.open("b")));
    metric("click_after_20s_connections", (rig.server.snapshot().3 - before) as f64);
    rig.settle();
    metric("click_while_playing_ms", rig.to_sound(true, || rig.open("c")));
    rig.queue("d");
    rig.settle();
    metric("next_not_preloaded_ms", rig.to_sound(true, || rig.run(Command::Next)));
    rig.settle();
    let t = rig.to_sound(true, || rig.run(Command::SeekTo(4.0)));
    metric("seek_buffered_ms", t);
    rig.settle();
    metric("seek_unbuffered_ms", rig.to_sound(true, || rig.run(Command::SeekTo(150.0))));
    rig.settle();
    metric("seek_back_ms", rig.to_sound(true, || rig.run(Command::SeekTo(2.0))));
    rig.settle();
    rig.run(Command::Pause);
    rig.settle();
    metric("resume_ms", rig.to_sound(false, || rig.run(Command::Play)));
    block_on(rig.backend.shutdown()).unwrap();
}

#[test]
#[ignore]
fn preloaded_next() {
    let rig = Rig::new(true);
    rig.open("a");
    for id in ["b", "c", "d"] {
        rig.queue(id);
    }
    let mut total = 0.0;
    for id in ["b", "c", "d"] {
        let until = Instant::now() + Duration::from_secs(20);
        while rig.backend.preloaded_video_id().as_deref() != Some(id) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        rig.settle();
        total += rig.to_sound(true, || rig.run(Command::Next));
    }
    metric("next_preloaded_ms", total / 3.0);
    block_on(rig.backend.shutdown()).unwrap();
}

#[test]
#[ignore]
fn ten_fast_nexts_and_fifty_songs() {
    let rig = Rig::new(false);
    rig.to_sound(false, || rig.open("s0"));
    for i in 1..=60 {
        rig.queue(&format!("s{i}"));
    }
    rig.settle();
    let before = rig.server.snapshot();
    let t = rig.to_sound(true, || {
        for _ in 0..10 {
            rig.run(Command::Next);
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    metric("ten_fast_nexts_ms", t);
    let after = rig.server.snapshot();
    metric("ten_fast_nexts_requests", (after.0 + after.1 - before.0 - before.1) as f64);
    for _ in 0..50 {
        rig.settle();
        rig.to_sound(true, || rig.run(Command::Next));
    }
    rig.settle();
    metric("rss_after_60_songs_mb", status_kb("VmRSS") / 1024.0);
    metric("peak_rss_mb", status_kb("VmHWM") / 1024.0);
    block_on(rig.backend.shutdown()).unwrap();
}

#[test]
#[ignore]
fn steady_state() {
    let songs = ["opus.webm", "opus-hi.webm", "aac.m4a", "aac-hi.m4a"];
    for song in songs {
        let server = Server::start();
        *server.song.lock().unwrap() = song.to_owned();
        let rig = Rig::with_server(server, false);
        rig.to_sound(false, || rig.open("a"));
        std::thread::sleep(Duration::from_secs(3));
        let tag = song.split('.').next().unwrap_or(song);
        rig.capture.clear();
        let (w, c, a) = (wakeups(), cpu_ms(), ALLOCS.load(Ordering::Relaxed));
        let seconds = 30.0;
        std::thread::sleep(Duration::from_secs(30));
        let (now, c2) = (wakeups(), cpu_ms());
        // Includes the capture device's and the harness's few.
        let allocs = ALLOCS.load(Ordering::Relaxed) - a;
        metric(&format!("allocs_per_s_{tag}"), allocs as f64 / seconds);
        let mut by_name = std::collections::BTreeMap::<String, u64>::new();
        for (tid, (name, count)) in &now {
            if name.starts_with("ytm") {
                *by_name.entry(name.clone()).or_default() += count - w.get(tid).map_or(0, |w| w.1);
            }
        }
        for (name, count) in &by_name {
            metric(&format!("wakeups_per_s_{tag}_{name}"), *count as f64 / seconds);
        }
        metric(
            &format!("wakeups_per_s_{tag}_total"),
            by_name.values().sum::<u64>() as f64 / seconds,
        );
        metric(&format!("cpu_ms_per_min_{tag}"), (c2 - c) * 60.0 / seconds);
        metric(&format!("rss_playing_{tag}_mb"), status_kb("VmRSS") / 1024.0);
        let (api, media, bytes, _) = rig.server.snapshot();
        metric(&format!("requests_{tag}"), (api + media) as f64);
        metric(&format!("mb_{tag}"), bytes as f64 / 1e6);
        rig.run(Command::Pause);
        std::thread::sleep(Duration::from_secs(1));
        let w = wakeups();
        std::thread::sleep(Duration::from_secs(5));
        let paused: u64 = wakeups()
            .iter()
            .filter(|(_, (name, _))| name.starts_with("ytm"))
            .map(|(tid, (_, count))| count - w.get(tid).map_or(0, |w| w.1))
            .sum();
        metric(&format!("wakeups_per_s_{tag}_paused"), paused as f64 / 5.0);
        block_on(rig.backend.shutdown()).unwrap();
    }
}

/// Decoding whole songs as fast as possible: CPU and allocations per minute of
/// audio, without the engine around it.
#[test]
#[ignore]
fn decode_cost() {
    let server = Server::start();
    for song in ["opus-hi.webm", "opus.webm", "aac-hi.m4a", "aac.m4a"] {
        *server.song.lock().unwrap() = song.to_owned();
        let http = Http::new(Duration::from_secs(20), 1 << 20);
        let (source, failure, stats) = RangedSource::new(
            http,
            format!("{}/media", server.url()),
            "bench".into(),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        let mime = if song.ends_with("m4a") { "audio/mp4" } else { "audio/webm" };
        let mut decoder = StreamDecoder::open(source, failure, stats, Some(mime)).unwrap();
        let mut spent = 0.0;
        let (mut allocs, mut frames, mut hash) = (0, 0u64, 0xcbf29ce484222325u64);
        loop {
            let (a, t) = (ALLOCS.load(Ordering::Relaxed), thread_cpu_ns());
            let audio = decoder.decode_next().unwrap();
            spent += (thread_cpu_ns() - t) as f64 / 1e6;
            allocs += ALLOCS.load(Ordering::Relaxed) - a;
            let DecodedAudio::Pcm(pcm) = audio else { break };
            frames += pcm.len() as u64 / 2;
            for sample in pcm {
                hash = (hash ^ u64::from(sample.to_bits())).wrapping_mul(0x100000001b3);
            }
        }
        let minutes = frames as f64 / 48_000.0 / 60.0;
        let name = song.split('.').next().unwrap();
        let codec = if song.ends_with("m4a") { "aac" } else { "opus" };
        let name = format!("{codec}{}", if name.ends_with("-hi") { "_hi" } else { "" });
        metric(&format!("decode_cpu_ms_per_min_{name}"), spent / minutes);
        metric(&format!("decode_allocs_per_s_{name}"), allocs as f64 / minutes / 60.0);
        // Bit-exact output: compared between builds.
        println!("PCM {name} frames={frames} hash={hash:016x}");
    }
}

fn thread_cpu_ns() -> u64 {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// Many songs in one process with pauses and seeks between: what grows, and
/// where it stops. `BENCH_SESSION_SECONDS` long (900).
#[test]
#[ignore]
fn long_session() {
    let rig = Rig::new(true);
    rig.to_sound(false, || rig.open("s0"));
    for i in 1..500 {
        rig.queue(&format!("s{i}"));
    }
    let began = Instant::now();
    let length = Duration::from_secs(env("BENCH_SESSION_SECONDS", 900));
    let (mut songs, mut step) = (0u64, 0u64);
    let mut next_line = Duration::ZERO;
    while began.elapsed() < length {
        if began.elapsed() >= next_line {
            next_line += Duration::from_secs(60);
            let minute = began.elapsed().as_secs() / 60;
            rig.capture.clear();
            let threads = std::fs::read_dir("/proc/self/task").map_or(0, |d| d.count());
            println!(
                "METRIC session minute={minute} songs={songs} rss_mb={:.1} live_mb={:.1} threads={threads}",
                status_kb("VmRSS") / 1024.0,
                LIVE.load(Ordering::Relaxed) as f64 / 1e6,
            );
        }
        std::thread::sleep(Duration::from_secs(2));
        rig.capture.clear();
        step += 1;
        match step % 6 {
            2 => rig.run(Command::SeekTo(150.0)),
            3 => rig.run(Command::Pause),
            4 => rig.run(Command::Play),
            0 => {
                rig.run(Command::Next);
                songs += 1;
            }
            _ => {}
        }
    }
    println!("METRIC session underruns={}", rig.capture.underruns());
    // Idle: paused, nothing being fetched.
    rig.run(Command::Pause);
    std::thread::sleep(Duration::from_secs(5));
    let w = wakeups();
    std::thread::sleep(Duration::from_secs(20));
    for (tid, (name, count)) in wakeups() {
        let woke = count - w.get(&tid).map_or(0, |w| w.1);
        println!("METRIC paused_thread {name} wakeups_per_s={:.2}", woke as f64 / 20.0);
    }
    block_on(rig.backend.shutdown()).unwrap();
}

/// Wake-ups of the preload timer and the playback thread while a long song
/// waits for its end, and allocations while two songs cross-fade.
#[test]
#[ignore]
fn waiting_and_joining() {
    let server = Server::start();
    let capture = Capture::device(48_000, 960);
    let mut config = NativeAudioConfig::default();
    config.output = OutputConfig::TestCapture(capture.clone());
    config.api_base_url = server.url();
    config.allow_insecure_loopback_tests = true;
    config.politeness.preload_delay = Duration::from_millis(500);
    let resolver = Arc::new(InnerTubeResolver::new(server.url(), true, config.politeness.clone()));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    backend.set_transition(TransitionSetting::from_setting("crossfade", 6));
    let rig = Rig { server, backend, capture };
    rig.to_sound(false, || rig.open("a"));
    rig.queue("b");
    std::thread::sleep(Duration::from_secs(3));
    for state in ["playing", "paused"] {
        if state == "paused" {
            rig.run(Command::Pause);
            std::thread::sleep(Duration::from_secs(2));
        }
        let w = wakeups();
        std::thread::sleep(Duration::from_secs(20));
        for (tid, (name, count)) in wakeups() {
            if name.starts_with("ytm-native-p") {
                let woke = count - w.get(&tid).map_or(0, |w| w.1);
                println!("METRIC {state}_wakeups_per_s {name} {:.2}", woke as f64 / 20.0);
            }
        }
    }
    rig.run(Command::Play);
    rig.run(Command::SeekTo(180.0));
    let until = Instant::now() + Duration::from_secs(30);
    while rig.backend.preloaded_video_id().is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    // The songs are 200 s: the fade runs from about 194 s.
    while rig.backend.metrics().position_ms < 194_500 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    rig.capture.clear();
    let a = ALLOCS.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(3));
    metric("allocs_per_s_crossfade", (ALLOCS.load(Ordering::Relaxed) - a) as f64 / 3.0);
    block_on(rig.backend.shutdown()).unwrap();
}
