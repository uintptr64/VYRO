//! Headless scrolling benchmark and the wheel repaint regression test.
//!
//! Uses only public API that already existed before the scrolling work, so the
//! same file can be dropped into an older checkout for a "before" run.
//! Artwork comes from a fake fetcher: nothing here touches the network.
//!
//! ```text
//! cargo test -p ytm-ui --release --test scroll_bench -- --ignored --nocapture
//! ```

use std::cell::RefCell;
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Context, Event, Modifiers, MouseWheelUnit, Pos2, RawInput, Rect, TouchPhase, Vec2, ViewportId,
    vec2,
};
use ytm_api::testing::block_on;
use ytm_api::{
    Artwork, Cancellation, DemoApi, LibrarySection, MusicApi, SearchFilter, Shelf, Track,
};
use ytm_ui::images::{ArtworkFetcher, ArtworkStore, ImageError};
use ytm_ui::pages::{self, PagesState};
use ytm_ui::shell::{PageSlot, PlayerBarSlot, Shell};
use ytm_ui::widgets::player_bar::{PlayerBarState, show_player_bar};
use ytm_ui::{LoadedPage, Route, ThemeTokens, UiAction, UiEvent, ViewModel};

const SIZE: Vec2 = vec2(1536.0, 864.0);
const PIXELS_PER_POINT: f32 = 1.25;
/// Where the pointer rests: over the page, or over the sidebar.
const OVER_PAGE: Pos2 = Pos2::new(900.0, 450.0);
const OVER_SIDEBAR: Pos2 = Pos2::new(110.0, 500.0);
const MEASURED: Duration = Duration::from_millis(2500);
const NOTCH_EVERY: f64 = 0.1;

struct FakeArt(Vec<u8>);

impl ArtworkFetcher for FakeArt {
    fn fetch(&self, _url: &str, _max_bytes: usize) -> Result<Vec<u8>, ImageError> {
        Ok(self.0.clone())
    }
}

fn fake_png() -> Vec<u8> {
    let image = image::RgbaImage::from_fn(544, 544, |x, y| {
        image::Rgba([(x / 3) as u8, (y / 3) as u8, ((x ^ y) / 3) as u8, 255])
    });
    let mut bytes = Vec::new();
    image.write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png).expect("png");
    bytes
}

fn art(index: usize) -> Option<Artwork> {
    Some(Artwork::url(format!("https://i.ytimg.com/vi/bench/{index}.jpg"), 544, 544))
}

/// The real page renderer; also records egui's per-frame wheel movement.
struct Pages {
    state: PagesState,
    moved: Rc<RefCell<Vec<f32>>>,
}

impl PageSlot for Pages {
    fn show(&mut self, ui: &mut egui::Ui, vm: &ViewModel, _: &ThemeTokens) -> Vec<UiAction> {
        self.moved.borrow_mut().push(ui.input(|input| input.smooth_scroll_delta().y));
        pages::render(ui, vm, &mut self.state)
    }
}

#[derive(Default)]
struct Bar(PlayerBarState);

impl PlayerBarSlot for Bar {
    fn show(&mut self, ui: &mut egui::Ui, vm: &ViewModel, tokens: &ThemeTokens) -> Vec<UiAction> {
        show_player_bar(ui, &vm.player, tokens, &mut self.0)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Home,
    Playlist,
    Library,
    Sidebar,
    Search,
    Queue,
}

fn tracks(mut base: Vec<Track>, count: usize) -> Vec<Track> {
    let seed = base.clone();
    base.clear();
    base.extend((0..count).map(|index| {
        let mut track = seed[index % seed.len()].clone();
        track.video_id = format!("bench_{index}");
        track.title = format!("{} {index}", track.title);
        track.artwork = art(index);
        track
    }));
    base
}

fn shelves(shelves: &mut [Shelf], per_shelf: usize) {
    let mut next = 0;
    for shelf in shelves {
        let seed = shelf.items.clone();
        if seed.is_empty() {
            continue;
        }
        shelf.items = (0..per_shelf)
            .map(|index| {
                let mut item = seed[index % seed.len()].clone();
                item.id = format!("bench_{next}");
                item.artwork = art(next);
                next += 1;
                item
            })
            .collect();
    }
}

fn page(which: Page) -> (Route, LoadedPage) {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    match which {
        Page::Home | Page::Sidebar => {
            let mut home = block_on(api.home(None, &cancel)).expect("home");
            shelves(&mut home.shelves, 20);
            (Route::Home, LoadedPage::Home(home))
        }
        Page::Playlist => {
            let mut list =
                block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).expect("playlist");
            list.tracks = tracks(std::mem::take(&mut list.tracks), 600);
            list.continuation = None;
            (Route::Playlist { id: "PLdemo_roadtrip".into() }, LoadedPage::Playlist(list))
        }
        Page::Library => {
            let section = LibrarySection::Playlists;
            let mut library = block_on(api.library(section, None, &cancel)).expect("library");
            let seed = library.items.clone();
            library.items = (0..500)
                .map(|index| {
                    let mut item = seed[index % seed.len()].clone();
                    item.id = format!("bench_{index}");
                    item.title = format!("{} {index}", item.title);
                    item.artwork = art(index);
                    item
                })
                .collect();
            library.continuation = None;
            (Route::Library { section }, LoadedPage::Library(library))
        }
        Page::Queue => {
            let mut queue =
                block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).expect("queue");
            let seed = queue.up_next.clone();
            queue.up_next = (0..100)
                .map(|index| {
                    let mut entry = seed[index % seed.len()].clone();
                    entry.track.video_id = format!("bench_{index}");
                    entry.track.title = format!("{} {index}", entry.track.title);
                    entry.track.artwork = art(index);
                    entry
                })
                .collect();
            queue.continuation = None;
            (Route::Queue, LoadedPage::Queue(queue))
        }
        Page::Search => {
            let filter = SearchFilter::All;
            let mut found = block_on(api.search("night", filter, None, &cancel)).expect("search");
            shelves(&mut found.shelves, 30);
            found.continuation = None;
            (Route::Search { query: found.query.clone(), filter }, LoadedPage::Search(found))
        }
    }
}

struct App {
    ctx: Context,
    shell: Shell,
    moved: Rc<RefCell<Vec<f32>>>,
    pointer: Pos2,
    dt: f64,
    frame: u64,
}

impl App {
    /// `fake` replaces the page artwork store; `None` keeps the demo's own
    /// generated art.
    fn new(which: Page, hz: f64, fake: Option<&[u8]>) -> Self {
        let tokens = ThemeTokens::dark();
        let mut shell = Shell::new(tokens);
        let api = DemoApi::new();
        let cancel = Cancellation::new();
        let account = block_on(api.account(&cancel)).expect("account");
        shell.vm.apply_event(UiEvent::Account(account));
        shell.vm.apply_event(UiEvent::PlayerState(Box::default()));
        let playlists = if which == Page::Sidebar { 500 } else { 20 };
        shell.vm.apply_event(UiEvent::LibrarySidebar(Box::new(ytm_ui::demo_library(playlists))));
        if which == Page::Home {
            let home_cards = ytm_ui::pages::home_demo::demo_home();
            shell.vm.apply_event(UiEvent::Home(Box::new(home_cards)));
        }
        let (route, mut loaded) = page(which);
        let mut state = PagesState::new();
        match fake {
            Some(png) => {
                state.images = ArtworkStore::with_fetcher(Arc::new(FakeArt(png.to_vec())), None);
            }
            // Without a fake fetcher the page must not ask for any URL.
            None => {
                if which == Page::Home {
                    loaded = LoadedPage::Home(
                        block_on(api.home(None, &cancel)).expect("generated home"),
                    );
                }
            }
        }
        shell.vm.navigate(route.clone());
        shell.vm.set_page(route, loaded);
        let moved = Rc::new(RefCell::new(Vec::new()));
        shell.set_page_slot(Box::new(Pages { state, moved: Rc::clone(&moved) }));
        shell.set_player_bar_slot(Box::<Bar>::default());
        let ctx = Context::default();
        ctx.set_pixels_per_point(PIXELS_PER_POINT);
        let pointer = if which == Page::Sidebar { OVER_SIDEBAR } else { OVER_PAGE };
        Self { ctx, shell, moved, pointer, dt: 1.0 / hz, frame: 0 }
    }

    /// Runs one frame; `lines` is a wheel movement in notches (negative: down).
    fn run(&mut self, lines: Option<f32>) -> egui::FullOutput {
        self.frame += 1;
        // The pointer rests where it is; sending a move every frame would make
        // egui request an immediate repaint for the input event itself.
        let mut events = Vec::new();
        if self.frame == 1 {
            events.push(Event::PointerMoved(self.pointer));
        }
        if let Some(lines) = lines {
            events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: vec2(0.0, lines),
                phase: TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Modifiers::NONE,
            });
        }
        self.frame_with(events)
    }

    fn frame_with(&mut self, events: Vec<Event>) -> egui::FullOutput {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SIZE)),
            time: Some(self.frame as f64 * self.dt),
            predicted_dt: self.dt as f32,
            events,
            ..Default::default()
        };
        let shell = &mut self.shell;
        self.ctx.run_ui(input, |ui| {
            shell.show(ui);
        })
    }

    /// Runs one frame and drops the texture deltas this headless test does not apply.
    fn run_cleared(&mut self, lines: Option<f32>) -> egui::FullOutput {
        let mut output = self.run(lines);
        output.textures_delta.clear();
        output
    }
}

#[derive(Default)]
struct Samples {
    ui_ms: Vec<f64>,
    tessellate_ms: Vec<f64>,
    total_ms: Vec<f64>,
    vertices: Vec<f64>,
    shapes: Vec<f64>,
    texture_bytes: Vec<f64>,
}

fn row(name: &str, values: &mut [f64]) {
    values.sort_by(f64::total_cmp);
    let at = |share: f64| values[((values.len() - 1) as f64 * share).round() as usize];
    println!(
        "  {name:<14} p50 {:>10.2}  p95 {:>10.2}  p99 {:>10.2}  max {:>10.2}",
        at(0.5),
        at(0.95),
        at(0.99),
        at(1.0)
    );
}

/// CPU milliseconds of each of `frames` frames at 144 Hz, fed by `events`.
/// A frame longer than a refresh cannot reach the screen on time.
fn interaction(
    label: &str,
    app: &mut App,
    frames: u32,
    mut drive: impl FnMut(&mut App, u32) -> Vec<Event>,
) {
    let mut times = Vec::new();
    for index in 0..frames {
        let events = drive(app, index);
        let started = Instant::now();
        app.frame += 1;
        let mut output = app.frame_with(events);
        output.textures_delta.clear();
        std::hint::black_box(app.ctx.tessellate(output.shapes, output.pixels_per_point));
        times.push(started.elapsed().as_secs_f64() * 1000.0);
        std::thread::sleep(Duration::from_secs_f64(app.dt).saturating_sub(started.elapsed()));
    }
    let over = times.iter().filter(|ms| **ms > app.dt * 1000.0).count();
    println!("{label} ({frames} frames, {over} longer than a refresh)");
    row("ui+tess ms", &mut times);
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn interaction_benchmark() {
    let png = fake_png();
    let ready = |page| {
        let mut app = App::new(page, 144.0, Some(&png));
        for _ in 0..2 {
            let _ = app.run_cleared(None);
        }
        app
    };
    let button = |pos, pressed| Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };

    interaction("home, covers arriving", &mut ready(Page::Home), 400, |_, _| Vec::new());
    interaction("hover sweep over cards", &mut ready(Page::Home), 600, |_, index| {
        let step = index as f32;
        vec![Event::PointerMoved(Pos2::new(
            300.0 + step * 17.0 % 1100.0,
            200.0 + step * 1.0 % 500.0,
        ))]
    });
    interaction("page change every 40 frames", &mut ready(Page::Home), 400, |app, index| {
        if index % 40 == 20 {
            let (route, loaded) =
                page(if (index / 40) % 2 == 0 { Page::Playlist } else { Page::Library });
            app.shell.vm.navigate(route.clone());
            app.shell.vm.set_page(route, loaded);
        }
        Vec::new()
    });
    let start = Pos2::new(600.0, 400.0);
    interaction("queue drag", &mut ready(Page::Queue), 600, |_, index| {
        let y = 400.0 + ((index as f32 / 40.0).sin() * 250.0);
        match index {
            0..=59 => Vec::new(),
            60 => vec![Event::PointerMoved(start)],
            61 => vec![button(start, true)],
            599 => vec![button(Pos2::new(start.x, y), false)],
            _ => vec![Event::PointerMoved(Pos2::new(start.x, y))],
        }
    });
}

/// Scrolls down for [`MEASURED`] at real speed, so pictures arrive as they would.
fn scroll(app: &mut App) -> Samples {
    let mut samples = Samples::default();
    let frames = (MEASURED.as_secs_f64() / app.dt) as u64;
    let every = (NOTCH_EVERY / app.dt).round() as u64;
    for index in 0..frames {
        let started = Instant::now();
        let mut output = app.run((index % every == 0).then_some(-1.0));
        let ui = started.elapsed();
        let bytes: usize = output
            .textures_delta
            .set
            .values()
            .flatten()
            .map(|delta| {
                let [width, height] = delta.image.resolution();
                width * height * 4
            })
            .sum();
        output.textures_delta.clear();
        samples.shapes.push(output.shapes.len() as f64);
        samples.texture_bytes.push(bytes as f64);
        let tessellating = Instant::now();
        let primitives = app.ctx.tessellate(output.shapes, output.pixels_per_point);
        let tessellate = tessellating.elapsed();
        let vertices: usize = primitives
            .iter()
            .map(|clipped| match &clipped.primitive {
                egui::epaint::Primitive::Mesh(mesh) => mesh.vertices.len(),
                egui::epaint::Primitive::Callback(_) => 0,
                egui::epaint::Primitive::Clear(_) => 0,
            })
            .sum();
        samples.vertices.push(vertices as f64);
        samples.ui_ms.push(ui.as_secs_f64() * 1000.0);
        samples.tessellate_ms.push(tessellate.as_secs_f64() * 1000.0);
        samples.total_ms.push((ui + tessellate).as_secs_f64() * 1000.0);
        std::thread::sleep(Duration::from_secs_f64(app.dt).saturating_sub(started.elapsed()));
    }
    samples
}

fn report(label: &str, mut samples: Samples) {
    println!("{label} ({} frames)", samples.total_ms.len());
    row("ui ms", &mut samples.ui_ms);
    row("tessellate ms", &mut samples.tessellate_ms);
    row("total ms", &mut samples.total_ms);
    row("vertices", &mut samples.vertices);
    row("shapes", &mut samples.shapes);
    row("texture bytes", &mut samples.texture_bytes);
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn scrolling_benchmark() {
    let png = fake_png();
    let pages = [
        ("home", Page::Home),
        ("playlist 600", Page::Playlist),
        ("library 500", Page::Library),
        ("sidebar 500", Page::Sidebar),
        ("search", Page::Search),
    ];
    for hz in [60.0, 144.0] {
        for (name, which) in pages {
            let mut app = App::new(which, hz, Some(&png));
            // Two frames for fonts and layout; no picture has arrived yet.
            for _ in 0..2 {
                let _ = app.run_cleared(None);
            }
            report(&format!("{name} {hz} Hz cold"), scroll(&mut app));
            // Back to the top and settle, then the same scroll again.
            let _ = app.run_cleared(Some(10_000.0));
            for _ in 0..90 {
                let _ = app.run_cleared(None);
                std::thread::sleep(Duration::from_millis(3));
            }
            report(&format!("{name} {hz} Hz warm"), scroll(&mut app));
        }
    }
}

fn repaints_at_once(output: &egui::FullOutput) -> bool {
    output
        .viewport_output
        .get(&ViewportId::ROOT)
        .is_some_and(|viewport| viewport.repaint_delay == Duration::ZERO)
}

#[test]
fn one_wheel_notch_repaints_every_frame_until_it_settles() {
    for hz in [60.0, 144.0] {
        let mut app = App::new(Page::Home, hz, None);
        let mut idle = 0;
        for _ in 0..600 {
            let output = app.run_cleared(None);
            idle = if repaints_at_once(&output) { 0 } else { idle + 1 };
            if idle == 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(idle, 3, "{hz} Hz: home never went idle");
        app.moved.borrow_mut().clear();

        let mut output = app.run_cleared(Some(-1.0));
        let mut frames = 1;
        while repaints_at_once(&output) {
            assert!(frames < 2 * hz as u32, "{hz} Hz: still repainting after {frames} frames");
            output = app.run_cleared(None);
            frames += 1;
        }
        // Every frame up to here was asked for at once, so the whole notch
        // must have been applied; a delayed frame would leave part of it over.
        let moved: f32 = app.moved.borrow().iter().sum();
        assert!(
            (moved + 40.0).abs() < 0.5,
            "{hz} Hz: one notch moved {moved} points in {frames} frames"
        );
        let _ = app.run_cleared(None);
        assert_eq!(app.moved.borrow().last().copied(), Some(0.0), "{hz} Hz: still moving");
    }
}

/// What a step of the playing-song bars costs on the CPU before the graphics
/// calls: a whole frame, or the host redrawing the bars by itself.
#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn bars_step_benchmark() {
    use ytm_host::animate as host;
    use ytm_host::frames::fingerprint;
    let png = fake_png();
    for (label, hosted) in [("whole frame per step", false), ("host tick", true)] {
        // The playlist's first row is the playing song, so it shows the bars.
        let mut app = App::new(Page::Playlist, 60.0, Some(&png));
        let mut track = ytm_core::Track::placeholder("bench_0");
        track.duration_seconds = 200;
        app.shell.vm.apply_event(UiEvent::PlayerState(Box::new(ytm_core::PlayerState {
            track_state: ytm_core::VideoState::Playing,
            track: Some(track),
            ..Default::default()
        })));
        if hosted {
            ytm_ui::widgets::playing::host_animates(&app.ctx);
        }
        for _ in 0..90 {
            let _ = app.run_cleared(None);
            std::thread::sleep(Duration::from_millis(5));
        }
        let size = [1920, 1080];
        let (mut ui_ms, mut tessellate_ms, mut step_ms) = (Vec::new(), Vec::new(), Vec::new());
        let output = app.run_cleared(None);
        let ppp = output.pixels_per_point;
        let mut kept = app.ctx.tessellate(output.shapes, ppp);
        let slots = host::take_slots(&kept);
        let mut time = app.frame as f64 * app.dt;
        for _ in 0..600 {
            let started = Instant::now();
            if hosted {
                time += ytm_ui::widgets::playing::STEP;
                let again = host::fill(&app.ctx, &mut kept, &slots, ppp, |callback| {
                    ytm_ui::widgets::playing::animate(callback, time)
                });
                assert!(again.is_some(), "the bars move");
                let _ = fingerprint(size, ppp, 0, slots.iter().map(|(at, _)| &kept[*at]));
            } else {
                let output = app.run_cleared(None);
                ui_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                let tessellating = Instant::now();
                let primitives = app.ctx.tessellate(output.shapes, ppp);
                tessellate_ms.push(tessellating.elapsed().as_secs_f64() * 1000.0);
                let _ = fingerprint(size, ppp, 0, &primitives);
            }
            step_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        println!("{label}: {} bar sets on screen", slots.len());
        if hosted {
            let damage = host::damage(&kept, &slots, ppp, size);
            let pixels: u32 = damage.iter().map(|[l, t, r, b]| (r - l) * (b - t)).sum();
            let changed: Vec<usize> = slots.iter().map(|(index, _)| *index).collect();
            let batch = ytm_host::batch::Batch::cook(&kept, ppp, size, &changed);
            let static_items: Vec<_> =
                batch.items.iter().filter(|item| !changed.contains(&item.primitive)).collect();
            let placeholders = batch.items.len() - static_items.len();
            let visible = static_items
                .iter()
                .filter(|item| ytm_host::batch::visible(item.bounds, &damage))
                .count();
            println!("  changed pixels {pixels} of {}", size[0] * size[1]);
            println!(
                "  batch items {} (static {}: visible {visible}, culled {}; changed placeholders {placeholders})",
                batch.items.len(),
                static_items.len(),
                static_items.len() - visible
            );
        } else {
            row("ui ms", &mut ui_ms);
            row("tessellate ms", &mut tessellate_ms);
        }
        row("step ms", &mut step_ms);
        let mean = step_ms.iter().sum::<f64>() / step_ms.len() as f64;
        let steps_per_min = 60.0 / ytm_ui::widgets::playing::STEP;
        println!(
            "  mean {mean:.4} ms; at {steps_per_min:.0} steps a minute {:.1} CPU ms/min",
            mean * steps_per_min
        );
    }
}
