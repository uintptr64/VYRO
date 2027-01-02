//! Frame cost of scrolling into text that needs system fallback fonts for the
//! first time, with their files out of the page cache:
//! `cargo test -p ytm-ui --release --test font_scroll_bench -- --ignored --nocapture`
//!
//! Public API only, so the same file runs on an older checkout.

use std::time::{Duration, Instant};

use egui::{CentralPanel, Context, RawInput, Rect, ScrollArea, pos2, vec2};
use ytm_ui::widgets::fonts::{self, FontState};

const ROWS: usize = 900;
const LATIN: usize = 300;
const ROW_HEIGHT: f32 = 24.0;

fn row(index: usize) -> String {
    if index < LATIN {
        return format!("{index} Quiet Signals - Nova Vale");
    }
    let han: String =
        (0..8).filter_map(|c| char::from_u32(0x4E00 + (index * 8 + c) as u32 % 3000)).collect();
    let other = ["夜に駆ける", "밤편지", "🎵🔥✨", "שלום", "مرحبا", "เพลง", "नमस्ते"][index % 7];
    format!("{index} {han} {other}")
}

/// Puts the font files out of the page cache, as after a restart.
fn evict() {
    for file in [
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
        "/usr/share/fonts/truetype/freefont/FreeSerif.ttf",
    ] {
        let _ = std::process::Command::new("dd")
            .args([&format!("if={file}"), "iflag=nocache", "count=0"])
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[test]
#[ignore = "benchmark: run by hand in release"]
fn font_scroll() {
    evict();
    let ctx = Context::default();
    let mut state = FontState::default();
    let mut times = Vec::new();
    let mut first_foreign = None;
    for frame in 0..360 {
        let offset = frame as f32 * 60.0;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
            time: Some(frame as f64 / 60.0),
            max_texture_side: Some(16_384),
            ..Default::default()
        };
        let started = Instant::now();
        let mut seen = 0;
        let mut output = ctx.run_ui(input, |ui| {
            CentralPanel::default().show(ui, |ui| {
                ScrollArea::vertical().vertical_scroll_offset(offset).show_rows(
                    ui,
                    ROW_HEIGHT,
                    ROWS,
                    |ui, range| {
                        seen = range.end;
                        let texts: Vec<String> = range.map(row).collect();
                        fonts::ensure_for_texts(ui.ctx(), &mut state, &texts);
                        for text in texts {
                            ui.label(text);
                        }
                    },
                );
            });
        });
        let shapes = std::mem::take(&mut output.shapes);
        drop(ctx.tessellate(shapes, output.pixels_per_point));
        output.textures_delta.clear();
        let took = started.elapsed();
        if seen > LATIN && first_foreign.is_none() {
            first_foreign = Some(frame);
        }
        times.push(took.as_secs_f64() * 1000.0);
        std::thread::sleep(Duration::from_millis(16).saturating_sub(took));
    }
    let first = first_foreign.expect("reached the foreign rows");
    let worst = |v: &[f64]| v.iter().copied().fold(0.0, f64::max);
    let mut sorted = times[first + 60..].to_vec();
    sorted.sort_by(f64::total_cmp);
    println!(
        "font_scroll latin_worst={:.2} first_second_worst={:.2} later_median={:.2} later_worst={:.2} faces={} (ms)",
        worst(&times[3..first]),
        worst(&times[first..first + 60]),
        sorted[sorted.len() / 2],
        sorted[sorted.len() - 1],
        state.loaded_paths().len(),
    );
}
