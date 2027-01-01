//! CPU-bound, display-free microbenchmarks used to choose the release profile.
//!
//! Run in release mode: `cargo run --release -p ytm-ui --example ytm-speed-bench`.
//! Every figure is a development figure on the current server; relative values only.

use std::hint::black_box;
use std::io::Cursor;
use std::time::Instant;

use egui::{CentralPanel, Context, Pos2, RawInput, Rect, vec2};
use ytm_api::{
    AlbumPage, ArtistRef, Artwork, HomePage, ItemKind, LikeState, MediaItem, Shelf, Track,
};
use ytm_ui::images::{DecodeLimits, decode_artwork};
use ytm_ui::pages::{self, PagesState};
use ytm_ui::route::{LoadedPage, Route};
use ytm_ui::shell::Shell;
use ytm_ui::theme::ThemeTokens;
use ytm_ui::view_model::ViewModel;

fn input(time: f64) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))),
        time: Some(time),
        ..Default::default()
    }
}

fn make_jpeg(width: u32, height: u32) -> Vec<u8> {
    let mut image = image::RgbImage::new(width, height);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        *pixel = image::Rgb([
            ((x * 255) / width) as u8,
            ((y * 255) / height) as u8,
            (((x + y) * 7) % 256) as u8,
        ]);
    }
    let mut bytes = Vec::new();
    let mut cursor = Cursor::new(&mut bytes);
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 85);
    encoder.encode_image(&image::DynamicImage::ImageRgb8(image)).expect("encode synthetic jpeg");
    bytes
}

fn bench_decode_scale() {
    let jpeg = make_jpeg(544, 544);
    let limits = DecodeLimits::default();
    for _ in 0..3 {
        let _ = decode_artwork(&jpeg, [160, 160], &limits).expect("warmup decode");
    }
    let iterations = 40u32;
    let started = Instant::now();
    let mut checksum = 0u64;
    for _ in 0..iterations {
        let image = decode_artwork(black_box(&jpeg), [160, 160], &limits).expect("decode");
        checksum = checksum.wrapping_add(u64::from(image.pixels()[0].r()));
        black_box(image);
    }
    let elapsed = started.elapsed();
    println!(
        "BENCH decode_scale {} {} {}",
        iterations,
        elapsed.as_nanos(),
        elapsed.as_nanos() / u128::from(iterations)
    );
    black_box(checksum);
}

fn bench_long_list_layout() {
    let ctx = Context::default();
    ctx.set_pixels_per_point(1.0);
    let mut vm = ViewModel::new(ThemeTokens::dark());
    let tracks: Vec<Track> = (0..5000usize)
        .map(|index| Track {
            video_id: format!("long_{index:05}"),
            title: format!("Track {:04} Long Title", index + 1),
            artists: vec![ArtistRef { id: None, name: "Demo Artist".to_owned() }],
            album: None,
            duration_secs: Some(180),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        })
        .collect();
    let album = AlbumPage {
        id: "long".to_owned(),
        title: "Long Album".to_owned(),
        artists: vec![ArtistRef { id: None, name: "Demo Artist".to_owned() }],
        year: Some(2026),
        description: None,
        artwork: None,
        track_count: 5000,
        duration_secs: 900_000,
        like: LikeState::Indifferent,
        in_library: false,
        tracks,
        continuation: None,
        play_count: None,
    };
    let route = Route::Album { id: "long".to_owned() };
    vm.navigate(route.clone());
    vm.set_page(route, LoadedPage::Album(album));
    let mut state = PagesState::new();
    let mut time = 0.0f64;
    for _ in 0..3 {
        time += 0.01;
        let _ = ctx.run_ui(input(time), |ui| {
            CentralPanel::default().show(ui, |ui| {
                black_box(pages::render(ui, &vm, &mut state));
            });
        });
    }
    let iterations = 20u32;
    let started = Instant::now();
    let mut checksum = 0u64;
    for _ in 0..iterations {
        time += 0.01;
        let output = ctx.run_ui(input(time), |ui| {
            CentralPanel::default().show(ui, |ui| {
                black_box(pages::render(ui, &vm, &mut state));
            });
        });
        checksum = checksum.wrapping_add(output.shapes.len() as u64);
        black_box(output);
    }
    let elapsed = started.elapsed();
    println!(
        "BENCH long_list_layout {} {} {}",
        iterations,
        elapsed.as_nanos(),
        elapsed.as_nanos() / u128::from(iterations)
    );
    black_box(checksum);
}

fn bench_home_tessellation() {
    let ctx = Context::default();
    ctx.set_pixels_per_point(1.0);
    let shelves: Vec<Shelf> = (0..5usize)
        .map(|shelf| Shelf {
            title: format!("Shelf {shelf}"),
            subtitle: Some("Picks for you".to_owned()),
            items: (0..10usize)
                .map(|item| MediaItem {
                    id: format!("item-{shelf}-{item}"),
                    title: format!("Track {shelf}-{item}"),
                    subtitle: "Demo Artist • 2026".to_owned(),
                    kind: ItemKind::Album,
                    artwork: Some(Artwork::generated((shelf * 10 + item) as u64 + 1, 256)),
                    duration_secs: None,
                    video_id: None,
                    browse_id: None,
                    playlist_id: None,
                    explicit: false,
                    play_count: None,
                })
                .collect(),
            continuation: None,
        })
        .collect();
    let home = HomePage { shelves, continuation: None };
    let mut vm = ViewModel::new(ThemeTokens::dark());
    vm.set_page(Route::Home, LoadedPage::Home(home));
    let mut state = PagesState::new();
    let mut time = 0.0f64;
    for _ in 0..3 {
        time += 0.01;
        let output = ctx.run_ui(input(time), |ui| {
            CentralPanel::default().show(ui, |ui| {
                black_box(pages::render(ui, &vm, &mut state));
            });
        });
        let _ = ctx.tessellate(output.shapes, 1.0);
    }
    let iterations = 25u32;
    let started = Instant::now();
    let mut checksum = 0u64;
    for _ in 0..iterations {
        time += 0.01;
        let output = ctx.run_ui(input(time), |ui| {
            CentralPanel::default().show(ui, |ui| {
                black_box(pages::render(ui, &vm, &mut state));
            });
        });
        let primitives = ctx.tessellate(output.shapes, 1.0);
        checksum = checksum.wrapping_add(primitives.len() as u64);
        black_box(primitives);
        let _ = black_box(output.textures_delta);
    }
    let elapsed = started.elapsed();
    println!(
        "BENCH home_tessellation {} {} {}",
        iterations,
        elapsed.as_nanos(),
        elapsed.as_nanos() / u128::from(iterations)
    );
    black_box(checksum);
}

/// One full shell frame (chrome, player bar, demo home) laid out and tessellated.
fn bench_shell_frame() {
    let ctx = Context::default();
    ctx.set_pixels_per_point(1.0);
    let mut shell = Shell::new(ThemeTokens::dark());
    let mut time = 0.0f64;
    let frame = |shell: &mut Shell, time: f64| {
        let output = ctx.run_ui(input(time), |ui| {
            black_box(shell.show(ui));
        });
        let primitives = ctx.tessellate(output.shapes, 1.0);
        let vertices: usize = primitives
            .iter()
            .map(|clipped| match &clipped.primitive {
                egui::epaint::Primitive::Mesh(mesh) => mesh.vertices.len(),
                _ => 0,
            })
            .sum();
        let mut textures = output.textures_delta;
        textures.clear();
        vertices
    };
    for _ in 0..3 {
        time += 0.01;
        let _ = frame(&mut shell, time);
    }
    let iterations = 60u32;
    let started = Instant::now();
    let mut vertices = 0usize;
    for _ in 0..iterations {
        time += 0.01;
        vertices = frame(&mut shell, time);
    }
    let elapsed = started.elapsed();
    println!(
        "BENCH shell_frame {} {} {} vertices={vertices}",
        iterations,
        elapsed.as_nanos(),
        elapsed.as_nanos() / u128::from(iterations)
    );
}

fn bench_parse_browse() {
    let fixture = include_bytes!("../../ytm-api/tests/fixtures/live/home.json");
    for _ in 0..5 {
        let _ = ytm_api::client::parse_home_response_for_bench(fixture).expect("warmup parse");
    }
    let iterations = 200u32;
    let started = Instant::now();
    let mut checksum = 0u64;
    for _ in 0..iterations {
        let page =
            ytm_api::client::parse_home_response_for_bench(black_box(fixture)).expect("parse home");
        checksum = checksum.wrapping_add(page.shelves.len() as u64);
        black_box(page);
    }
    let elapsed = started.elapsed();
    println!(
        "BENCH parse_browse {} {} {}",
        iterations,
        elapsed.as_nanos(),
        elapsed.as_nanos() / u128::from(iterations)
    );
    black_box(checksum);
}

fn main() {
    bench_shell_frame();
    bench_decode_scale();
    bench_long_list_layout();
    bench_home_tessellation();
    bench_parse_browse();
}
