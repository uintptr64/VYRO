//! Time from "page shown" to "every visible cover shown", frame by frame,
//! against a fake image host with a fixed delay. Run by hand:
//! `cargo test -p ytm-ui --release --test artwork_bench -- --ignored --nocapture`

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Context, RawInput};
use ytm_ui::images::{ArtworkFetcher, ArtworkRequest, ArtworkState, ArtworkStore, ImageError};

const FRAME: Duration = Duration::from_micros(16_667);

struct FakeHost {
    delay: Duration,
    bodies: Mutex<HashMap<u32, Arc<Vec<u8>>>>,
    calls: AtomicUsize,
}

fn jpeg(side: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(side, side, |x, y| {
        image::Rgb([(x * 7) as u8, (y * 5) as u8, ((x * y) % 251) as u8])
    });
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
        .expect("jpeg");
    bytes
}

impl ArtworkFetcher for FakeHost {
    fn fetch(&self, url: &str, _max: usize) -> Result<Vec<u8>, ImageError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let side = url
            .rsplit_once("=w")
            .and_then(|(_, rest)| rest.split('-').next())
            .and_then(|w| w.parse().ok())
            .unwrap_or(226);
        let body = Arc::clone(
            self.bodies.lock().expect("bodies").entry(side).or_insert_with(|| Arc::new(jpeg(side))),
        );
        std::thread::sleep(self.delay);
        Ok(body.to_vec())
    }
}

#[derive(Clone)]
struct Cover {
    url: String,
    side: f32,
}

fn covers(tag: &str, count: usize, side: f32) -> Vec<Cover> {
    (0..count)
        .map(|i| Cover {
            url: format!("https://lh3.googleusercontent.com/{tag}{i}=w544-h544-l90-rj"),
            side,
        })
        .collect()
}

struct Scene {
    name: &'static str,
    all: Vec<Cover>,
    visible: usize,
}

fn scenes() -> Vec<Scene> {
    let mut home = covers("quick", 12, 60.0);
    home.extend(covers("shelf", 30, 176.0));
    let mut playlist = covers("head", 1, 226.0);
    playlist.extend(covers("row", 100, 40.0));
    vec![
        Scene { name: "home", all: home, visible: 30 },
        Scene { name: "library", all: covers("lib", 60, 176.0), visible: 24 },
        Scene { name: "playlist", all: playlist, visible: 13 },
    ]
}

struct Run {
    first_frame: usize,
    all_shown: Duration,
    worst_ui: Duration,
    /// Of the worst frame: on a core, and waiting for one.
    worst_cpu: Duration,
    worst_wait: Duration,
    /// The worst of any frame: time not spent waiting for a core (work and
    /// blocking), and time waiting for one.
    max_work: Duration,
    max_wait: Duration,
    /// Frames whose artwork work alone passed a 144 Hz frame.
    over: usize,
}

/// Draws `window` of the covers each frame until all of them show.
fn frames(
    store: &mut ArtworkStore,
    ctx: &Context,
    mut window: impl FnMut(usize) -> (Vec<Cover>, bool, Vec<Cover>),
) -> (Run, usize, usize) {
    // A new context's pass 0 is not throttled; the app has painted by now.
    if ctx.cumulative_pass_nr() == 0 {
        ctx.run_ui(RawInput::default(), |_| {}).textures_delta.clear();
    }
    let started = Instant::now();
    let mut run = Run {
        first_frame: 0,
        all_shown: Duration::ZERO,
        worst_ui: Duration::ZERO,
        worst_cpu: Duration::ZERO,
        worst_wait: Duration::ZERO,
        over: 0,
        max_work: Duration::ZERO,
        max_wait: Duration::ZERO,
    };
    let (mut missing, mut drawn) = (0, 0);
    let mut stopped: Option<Instant> = None;
    for frame in 0.. {
        let before = scheduled();
        let begin = Instant::now();
        let (visible, moving, ahead) = window(frame);
        let mut ready = 0;
        let mut output = ctx.run_ui(RawInput::default(), |ui| {
            for cover in &visible {
                let state = store.texture(ui.ctx(), &cover.url, [cover.side, cover.side]);
                if matches!(state, ArtworkState::Ready { .. }) {
                    ready += 1;
                }
            }
        });
        // What the track list does after drawing its rows.
        ask(store, ctx, &ahead);
        output.textures_delta.clear();
        let took = begin.elapsed();
        let after = scheduled();
        let waited = Duration::from_nanos(after.1 - before.1);
        run.max_work = run.max_work.max(took.saturating_sub(waited));
        run.max_wait = run.max_wait.max(waited);
        run.over += usize::from(took > Duration::from_micros(6900));
        if took > run.worst_ui {
            run.worst_ui = took;
            run.worst_cpu = Duration::from_nanos(after.0 - before.0);
            run.worst_wait = Duration::from_nanos(after.1 - before.1);
        }
        if frame == 0 {
            run.first_frame = ready;
        }
        missing += visible.len() - ready;
        drawn += visible.len();
        if !moving {
            let since = *stopped.get_or_insert(begin);
            if ready == visible.len() {
                run.all_shown =
                    if since == begin && frame == 0 { Duration::ZERO } else { since.elapsed() };
                break;
            }
        }
        assert!(started.elapsed() < Duration::from_secs(30), "covers never arrived");
        std::thread::sleep(FRAME.saturating_sub(begin.elapsed()));
    }
    (run, missing, drawn)
}

fn new_store(host: &Arc<FakeHost>, root: &Path) -> ArtworkStore {
    let mut store = ArtworkStore::with_fetcher(host.clone(), Some(root.to_path_buf()));
    store.set_memory_budget_for_window(1280, 800);
    configure(&mut store);
    store
}

// <new>
type Scroll = ytm_ui::artwork_prefetch::ScrollSpeed;

fn configure(store: &mut ArtworkStore) {
    if let Some(count) = std::env::var("YTM_ART_FETCHERS").ok().and_then(|n| n.parse().ok()) {
        store.set_fetch_workers(count);
    }
}

/// What a scrolling list asks for after drawing `seen` of `rows`.
fn plan(scroll: &mut Scroll, seen: (usize, usize), rows: &[Cover], frame: usize) -> Vec<Cover> {
    let items = scroll.plan(seen, rows.len(), frame as f64 / 60.0).unwrap_or_default();
    items.into_iter().map(|row| rows[row].clone()).collect()
}

fn ask(store: &mut ArtworkStore, ctx: &Context, ahead: &[Cover]) {
    if !ahead.is_empty() {
        let requests: Vec<ArtworkRequest> =
            ahead.iter().map(|c| ArtworkRequest::new(c.url.clone(), [c.side, c.side])).collect();
        store.prefetch_ahead(ctx, 1, &requests);
    }
}

fn slow_disk(store: &mut ArtworkStore) -> bool {
    store.set_disk_read_delay(Duration::from_millis(20));
    true
}
// </new>

/// This thread's time on a core and waiting for one, in nanoseconds.
fn scheduled() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap_or_default();
    let mut fields = text.split_whitespace().map(|field| field.parse().unwrap_or(0));
    (fields.next().unwrap_or(0), fields.next().unwrap_or(0))
}

fn show(store: &mut ArtworkStore, ctx: &Context, scene: &Scene) -> Run {
    let requests: Vec<ArtworkRequest> = scene
        .all
        .iter()
        .take(32)
        .map(|c| ArtworkRequest::new(c.url.clone(), [c.side, c.side]))
        .collect();
    if ctx.cumulative_pass_nr() == 0 {
        ctx.run_ui(RawInput::default(), |_| {}).textures_delta.clear();
    }
    store.prefetch(ctx, &requests);
    frames(store, ctx, |_| (scene.all[..scene.visible].to_vec(), false, Vec::new())).0
}

fn settle(store: &mut ArtworkStore, ctx: &Context) {
    let until = Instant::now() + Duration::from_secs(10);
    while store.stats().pending > 0 && Instant::now() < until {
        store.pump(ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(150));
}

fn report(
    delay: u64,
    scene: &str,
    visit: &str,
    run: &Run,
    store: &ArtworkStore,
    before: [Duration; 5],
) {
    let t = store.timings();
    let now = [t.queue, t.disk, t.network, t.decode, t.upload_wait];
    let ms: Vec<u128> = now.iter().zip(before).map(|(a, b)| (*a - b).as_millis()).collect();
    println!(
        "worst {:.1} ms (cpu {:.1}, waiting for a core {:.1}) over={} | {delay} {scene} {visit}",
        run.worst_ui.as_secs_f64() * 1000.0,
        run.worst_cpu.as_secs_f64() * 1000.0,
        run.worst_wait.as_secs_f64() * 1000.0,
        run.over
    );
    println!(
        "split {:.2} {:.2} | {delay} {scene} {visit}",
        run.max_work.as_secs_f64() * 1000.0,
        run.max_wait.as_secs_f64() * 1000.0
    );
    println!(
        "| {delay} | {scene} | {visit} | {} | {} | {:.1} | {} | {} | {} | {} | {} |",
        run.all_shown.as_millis(),
        run.first_frame,
        run.worst_ui.as_secs_f64() * 1000.0,
        ms[0],
        ms[1],
        ms[2],
        ms[3],
        ms[4]
    );
}

fn stages(store: &ArtworkStore) -> [Duration; 5] {
    let t = store.timings();
    [t.queue, t.disk, t.network, t.decode, t.upload_wait]
}

/// Where a list is at each frame.
type Position = Box<dyn Fn(usize) -> usize>;

#[test]
#[ignore = "benchmark: run by hand in release"]
fn artwork_bench() {
    println!(
        "| delay ms | scene | visit | all shown ms | in frame 1 | worst UI ms | queue | disk | net | decode | upload wait |"
    );
    println!("|--|--|--|--|--|--|--|--|--|--|--|");
    for delay in [0u64, 50, 200] {
        let host = Arc::new(FakeHost {
            delay: Duration::from_millis(delay),
            bodies: Mutex::default(),
            calls: AtomicUsize::new(0),
        });
        for side in [60, 120, 226, 320, 480, 544] {
            host.bodies.lock().expect("bodies").insert(side, Arc::new(jpeg(side)));
        }
        for scene in scenes() {
            let root = std::env::temp_dir().join(format!(
                "ytm-bench-{}-{delay}-{}",
                std::process::id(),
                scene.name
            ));
            let ctx = Context::default();
            let mut store = new_store(&host, &root);
            let run = show(&mut store, &ctx, &scene);
            report(delay, scene.name, "first", &run, &store, Default::default());
            settle(&mut store, &ctx);
            // Second visit: another page pushed nothing out that it must not.
            let before = stages(&store);
            let run = show(&mut store, &ctx, &scene);
            report(delay, scene.name, "second", &run, &store, before);
            drop(store);
            let ctx = Context::default();
            let mut store = new_store(&host, &root);
            let calls = host.calls.load(Ordering::SeqCst);
            let run = show(&mut store, &ctx, &scene);
            report(delay, scene.name, "restart", &run, &store, Default::default());
            assert_eq!(host.calls.load(Ordering::SeqCst), calls, "cached covers fetched again");
            drop(store);
            let ctx = Context::default();
            let mut store = new_store(&host, &root);
            if slow_disk(&mut store) {
                let run = show(&mut store, &ctx, &scene);
                report(delay, scene.name, "20ms disk", &run, &store, Default::default());
            }
            let _ = std::fs::remove_dir_all(&root);
        }
        // Scrolling rows of 40 points: 1 and 3 rows a frame then a stop, and
        // a fling from 4 rows a frame that slows to a stop over 45 frames.
        let steady = |step: usize, length: usize| move |frame: usize| frame.min(length) * step;
        let fling = |frame: usize| {
            let t = frame.min(45) as f32;
            (4.0 * t - 4.0 * t * t / 90.0).round() as usize
        };
        let scrolls: [(&str, usize, Position); 3] = [
            ("scroll", 90, Box::new(steady(1, 90))),
            ("fast scroll", 30, Box::new(steady(3, 30))),
            ("slowing fling", 45, Box::new(fling)),
        ];
        for (name, length, position) in scrolls {
            let tag = name.replace(' ', "-");
            let root = std::env::temp_dir()
                .join(format!("ytm-bench-{}-{delay}-{tag}", std::process::id()));
            let ctx = Context::default();
            let mut store = new_store(&host, &root);
            let rows = covers(&tag, 400, 40.0);
            let mut scroll = Scroll::default();
            let (run, missing, drawn) = frames(&mut store, &ctx, |frame| {
                let first = position(frame);
                let ahead = plan(&mut scroll, (first, first + 14), &rows, frame);
                (rows[first..first + 14].to_vec(), frame < length, ahead)
            });
            report(delay, name, "first", &run, &store, Default::default());
            println!("{name} {delay} ms: placeholder cover-frames {missing}/{drawn}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
