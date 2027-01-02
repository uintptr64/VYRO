//! Click to first sound against a local server that is as slow as a real
//! connection. Run by hand:
//! `cargo test --release -p ytm-native-audio --test start_times -- --ignored --nocapture`

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget};
use ytm_core::testing::block_on;
use ytm_native_audio::NativeAudioBackend;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::resolver::InnerTubeResolver;

const TONE: &[u8] = include_bytes!("fixtures/tone_1s_streaming.webm");
const STARTS: u64 = 24;

/// The owner's player requests took 320 to 705 ms, mostly about 450.
fn player_delay(n: u64) -> u64 {
    [450, 380, 450, 520, 705, 320, 450, 430][(n % 8) as usize]
}

/// Media headers took 123 to 334 ms on a new connection.
fn media_delay(n: u64) -> u64 {
    [180, 123, 210, 334, 150, 250][(n % 6) as usize]
}

fn serve(mut stream: TcpStream, addr: String, count: &Counts) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let (mut length, mut from) = (0usize, 0usize);
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 2 {
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
        if let Some(value) = lower.strip_prefix("range: bytes=") {
            from = value.split('-').next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }
        line.clear();
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let json = |stream: &mut TcpStream, text: String| {
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
    };
    if first.contains("/youtubei/v1/visitor_id") {
        json(&mut stream, r#"{"responseContext":{"visitorData":"test"}}"#.to_owned());
    } else if first.contains("/youtubei/v1/player") {
        let n = count.players.fetch_add(1, Ordering::SeqCst) as u64;
        std::thread::sleep(Duration::from_millis(player_delay(n)));
        json(
            &mut stream,
            format!(
                r#"{{"playabilityStatus":{{"status":"OK"}},"videoDetails":{{}},"streamingData":{{"adaptiveFormats":[{{"itag":251,"mimeType":"audio/webm; codecs=\"opus\"","url":"http://{addr}/media.webm","contentLength":"{}","approxDurationMs":"200000"}}]}}}}"#,
                TONE.len()
            ),
        );
    } else if first.contains("/media.webm") {
        let n = count.media.fetch_add(1, Ordering::SeqCst) as u64;
        std::thread::sleep(Duration::from_millis(media_delay(n)));
        let body = &TONE[from.min(TONE.len() - 1)..];
        let _ = write!(
            stream,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            TONE.len() - 1,
            TONE.len(),
            body.len()
        );
        // The first third at once, the rest at a song's download speed.
        let third = body.len() / 3;
        let _ = stream.write_all(&body[..third]);
        let _ = stream.flush();
        for piece in body[third..].chunks((body.len() / 12).max(1)) {
            std::thread::sleep(Duration::from_millis(30));
            if stream.write_all(piece).is_err() {
                return;
            }
        }
    }
}

#[derive(Default)]
struct Counts {
    players: AtomicUsize,
    media: AtomicUsize,
}

fn server() -> (String, Arc<Counts>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let counts = Arc::new(Counts::default());
    let (host, shared) = (addr.clone(), Arc::clone(&counts));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (host, counts) = (host.clone(), Arc::clone(&shared));
            std::thread::spawn(move || serve(stream, host, &counts));
        }
    });
    (format!("http://{addr}"), counts)
}

pub fn measure(label: &str, before_click: impl Fn(&NativeAudioBackend, &str)) {
    let (base, counts) = server();
    let politeness = PolitenessConfig::for_tests();
    let config = NativeAudioConfig {
        output: OutputConfig::Null,
        politeness: politeness.clone(),
        api_base_url: base.clone(),
        allow_insecure_loopback_tests: true,
        ..Default::default()
    };
    let resolver = Arc::new(InnerTubeResolver::new(base, true, politeness));
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    let mut times = Vec::new();
    for n in 0..STARTS {
        let id = format!("song{n}");
        before_click(&backend, &id);
        block_on(backend.execute(Command::Navigate(NavigateTarget::video(&id)))).unwrap();
        block_on(backend.execute(Command::Play)).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        std::thread::sleep(Duration::from_millis(20));
        let sound = loop {
            if let Some(ms) = backend.metrics().first_sound_ms {
                break ms;
            }
            assert!(Instant::now() < until, "no sound: {:?}", backend.last_failure());
            std::thread::sleep(Duration::from_millis(5));
        };
        times.push(sound);
        std::thread::sleep(Duration::from_millis(1300));
    }
    times.sort_unstable();
    println!(
        "{label}: starts={} median_ms={} worst_ms={} player_requests={}",
        times.len(),
        times[times.len() / 2],
        times[times.len() - 1],
        counts.players.load(Ordering::SeqCst)
    );
    block_on(backend.shutdown()).unwrap();
}

#[test]
#[ignore = "measurement, run by hand"]
fn click_to_first_sound() {
    measure("click", |_, _| {});
}

#[test]
#[ignore = "measurement, run by hand"]
fn click_to_first_sound_when_prepared() {
    // The pointer rests 200 ms, then the click comes 150 ms or a second later.
    for (label, lead) in [("hover then click after 150 ms", 150), ("hover, click after 1 s", 1000)]
    {
        measure(label, |backend, id| {
            // Resting prepares at most once in 5 s.
            std::thread::sleep(Duration::from_millis(3600));
            backend.prepare(id, true);
            std::thread::sleep(Duration::from_millis(lead));
        });
    }
}
