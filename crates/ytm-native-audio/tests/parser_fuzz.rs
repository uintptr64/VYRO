//! Deterministic hostile/truncated container parser fuzz-style tests. Local
//! loopback bytes only; no network.

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ytm_native_audio::decode::StreamDecoder;
use ytm_native_audio::http::Http;
use ytm_native_audio::source::RangedSource;

const TONE_WEBM: &[u8] = include_bytes!("fixtures/tone_1s.webm");
const TONE_M4A: &[u8] = include_bytes!("fixtures/tone_1s.m4a");

struct ByteServer {
    addr: SocketAddr,
    payload: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ByteServer {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_payload = Arc::clone(&payload);
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let payload = Arc::clone(&thread_payload);
                        std::thread::spawn(move || {
                            let _ = serve(stream, payload);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { addr, payload, stop, handle: Some(handle) }
    }

    fn set(&self, data: &[u8]) {
        *self.payload.lock().unwrap() = data.to_vec();
    }
}

impl Drop for ByteServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(mut stream: TcpStream, payload: Arc<Mutex<Vec<u8>>>) -> std::io::Result<()> {
    use std::io::Write;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut start = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        let lower = header.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("range: bytes=") {
            start =
                rest.trim().split('-').next().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
        }
    }
    let data = payload.lock().unwrap().clone();
    if data.is_empty() || start >= data.len() {
        let response =
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(response.as_bytes())?;
        return Ok(());
    }
    let body = &data[start..];
    let header = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        data.len() - 1,
        data.len(),
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)
}

fn decode_bounded(port: u16, mime: &str, max_packets: usize) {
    let http = Http::new(Duration::from_secs(1), 64 * 1024);
    let stop = Arc::new(AtomicBool::new(false));
    let (source, failure, stats) = RangedSource::new(
        http,
        format!("http://127.0.0.1:{port}/media"),
        "fuzz-test".to_owned(),
        None,
        stop,
    );
    if let Ok(mut decoder) = StreamDecoder::open(source, failure, stats, Some(mime)) {
        for _ in 0..max_packets {
            match decoder.decode_next() {
                Ok(ytm_native_audio::decode::DecodedAudio::Pcm(samples)) => {
                    assert_eq!(samples.len() % 2, 0);
                    assert!(samples.iter().all(|sample| sample.is_finite()));
                }
                Ok(ytm_native_audio::decode::DecodedAudio::EndOfStream) => break,
                Err(_) => break,
            }
        }
    }
}

fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

#[test]
fn truncated_and_mutated_containers_never_panic_or_hang() {
    let server = ByteServer::start();
    let port = server.addr.port();
    let started = Instant::now();
    for (mime, base) in [("audio/webm", TONE_WEBM), ("audio/mp4", TONE_M4A)] {
        for length in
            [0usize, 1, 2, 4, 8, 16, 32, 64, 128, 512, 2048, base.len() / 2, base.len() - 1]
        {
            server.set(&base[..length.min(base.len())]);
            decode_bounded(port, mime, 500);
        }
        let mut state = 0x9e3779b97f4a7c15u64;
        for variant in 0..80 {
            let mut data = base.to_vec();
            let mutations = 1 + (variant % 8);
            for _ in 0..mutations {
                let index = (xorshift(&mut state) as usize) % data.len();
                data[index] = (xorshift(&mut state) & 0xff) as u8;
            }
            server.set(&data);
            decode_bounded(port, mime, 500);
        }
    }
    assert!(started.elapsed() < Duration::from_secs(60), "fuzz cases took {:?}", started.elapsed());
}
