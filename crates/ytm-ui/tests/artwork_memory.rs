//! Memory the artwork pipeline adds, with the real HTTP client against a local
//! server: `cargo test -p ytm-ui --release --test artwork_memory -- --ignored
//! --nocapture`.

use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Context, RawInput};
use ytm_ui::images::{ArtworkFetcher, ArtworkState, ArtworkStore, HttpArtworkFetcher, ImageError};

struct Local {
    http: HttpArtworkFetcher,
    base: String,
}

impl ArtworkFetcher for Local {
    fn fetch(&self, url: &str, max: usize) -> Result<Vec<u8>, ImageError> {
        let path = url.rsplit('/').next().unwrap_or_default();
        self.http.fetch(&format!("{}/{path}", self.base), max)
    }
}

/// A `Vm...:` line of this process, in KiB.
fn status(field: &str) -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix(field)?.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

fn serve() -> String {
    let image = image::RgbImage::from_fn(226, 226, |x, y| image::Rgb([x as u8, y as u8, 90]));
    let mut body = Vec::new();
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut Cursor::new(&mut body), image::ImageFormat::Jpeg)
        .expect("jpeg");
    let body = Arc::new(body);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let body = Arc::clone(&body);
            let serve = move || {
                let Ok(mut out) = stream.try_clone() else { return };
                let mut lines = BufReader::new(stream).lines();
                loop {
                    loop {
                        match lines.next() {
                            Some(Ok(line)) if line.is_empty() => break,
                            Some(Ok(_)) => {}
                            _ => return,
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                    if out.write_all(head.as_bytes()).and_then(|()| out.write_all(&body)).is_err() {
                        return;
                    }
                }
            };
            let _ = std::thread::Builder::new().stack_size(64 * 1024).spawn(serve);
        }
    });
    base
}

#[test]
#[ignore = "measurement: run by hand in release"]
fn artwork_memory() {
    let base = serve();
    let root = std::env::temp_dir().join(format!("ytm-mem-{}", std::process::id()));
    let ctx = Context::default();
    ctx.run_ui(RawInput::default(), |_| {}).textures_delta.clear();
    let (rss, threads) = (status("VmRSS:"), status("Threads:"));
    let fetcher = Arc::new(Local { http: HttpArtworkFetcher::new(), base });
    let mut store = ArtworkStore::with_fetcher(fetcher, Some(root.clone()));
    store.set_memory_budget_for_window(1280, 800);
    if let Some(count) = std::env::var("YTM_ART_FETCHERS").ok().and_then(|n| n.parse().ok()) {
        store.set_fetch_workers(count);
    }
    let (mut peak, mut most) = (rss, threads);
    let started = Instant::now();
    for page in 0..6 {
        let urls: Vec<String> = (0..40)
            .map(|i| format!("https://lh3.googleusercontent.com/p{page}c{i}=w544-h544-l90-rj"))
            .collect();
        loop {
            let mut ready = 0;
            let mut output = ctx.run_ui(RawInput::default(), |ui| {
                for url in &urls {
                    let state = store.texture(ui.ctx(), url, [176.0, 176.0]);
                    ready += usize::from(matches!(state, ArtworkState::Ready { .. }));
                }
            });
            output.textures_delta.clear();
            peak = peak.max(status("VmRSS:"));
            most = most.max(status("Threads:"));
            if ready == urls.len() {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "covers never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    println!(
        "memory fetchers={} peak_added_kib={} idle_added_kib={} extra_threads={} ms={}",
        std::env::var("YTM_ART_FETCHERS").unwrap_or_else(|_| "default".into()),
        peak - rss,
        status("VmRSS:") - rss,
        most - threads,
        started.elapsed().as_millis()
    );
    let _ = std::fs::remove_dir_all(&root);
}
