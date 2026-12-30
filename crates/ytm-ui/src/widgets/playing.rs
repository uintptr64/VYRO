//! The three bars that mark the playing song.
//!
//! All of them follow one clock and move together: each height is a sum of two
//! slow sines, and only the top edge lies between pixels. Their static geometry
//! is laid out once and the host animates them at a smooth display-paced
//! cadence ([`STEP`], 60 pictures a second by default, rounded to display
//! refreshes), so a tiny glyph never drives a whole UI frame.
//!
//! Under a host that can redraw them by itself ([`host_animates`]) they are a
//! paint callback instead, which [`animate`] turns into shapes without running
//! the UI. Other renderers redraw the whole UI at a calmer fallback cadence
//! ([`UI_STEP`], 30 pictures a second).
//!
//! They only ask for frames while music plays and at least one of them is
//! really on screen and the window is visible.

use std::f64::consts::TAU;
use std::sync::Arc;
use std::time::Duration;

use egui::{
    Color32, Context, CornerRadius, Id, PaintCallback, Painter, Rect, Shape, ViewportId,
    epaint::RectShape, pos2,
};

/// Wanted seconds between two pictures when the host moves the bars by itself.
/// Sixty a second is smooth; the host rounds it to display refresh multiples
/// (60 Hz runs at 60 fps, 144 Hz at 72 fps) and only redraws the glyph.
pub const STEP: f64 = 1.0 / 60.0;
/// The same when every picture costs a whole UI frame (OpenGL fallback, or a
/// host without partial animation); 30 a second is smooth enough there.
pub const UI_STEP: f64 = 1.0 / 30.0;
/// How long the bars take to rise or to settle.
const EASE: f64 = 0.25;
/// Heights at rest, as fractions of the full height.
const REST: [f32; 3] = [0.4, 0.65, 0.5];
/// `(seconds per cycle, phase)` of the main and the second sine of each bar.
const WAVE: [[(f64, f64); 2]; 3] =
    [[(1.45, 0.0), (3.3, 1.0)], [(1.75, 2.1), (2.6, 4.0)], [(1.25, 4.2), (2.9, 2.5)]];

#[derive(Debug, Clone, Copy)]
struct Music {
    playing: bool,
    since: f64,
}

fn id() -> Id {
    Id::unique("ytm-playing-bars")
}

fn host_id() -> Id {
    Id::unique("ytm-playing-bars-host")
}

/// Static geometry of one glyph, laid out once so animation ticks only evaluate
/// the moving heights.
#[derive(Debug, Clone, Copy)]
struct Glyph {
    left: f32,
    width: f32,
    gap: f32,
    bottom: f32,
    full: f32,
    radius: u8,
}

impl Glyph {
    fn new(rect: Rect, pixels_per_point: f32) -> Self {
        let side = rect.width().min(rect.height());
        // Sides and base on whole pixels stay sharp; only the top moves between them.
        let snap = |v: f32| (v * pixels_per_point).round() / pixels_per_point;
        let width = snap(side * 0.16).max(1.0 / pixels_per_point);
        let full = side * 0.7;
        let gap = snap(side * 0.11);
        let left = snap(rect.center().x - (3.0 * width + 2.0 * gap) * 0.5);
        let bottom = snap(rect.center().y + full * 0.5);
        let radius = (width * 0.5).round() as u8;
        Self { left, width, gap, bottom, full, radius }
    }
}

/// What one set of bars needs to be drawn again later.
#[derive(Debug, Clone, Copy)]
struct Bars {
    color: Color32,
    music: Music,
    still: bool,
    glyph: Glyph,
}

/// Says that the host of the root window calls [`animate`] for its paint
/// callbacks: the bars then ask egui for no frames of their own.
pub fn host_animates(ctx: &Context) {
    ctx.data_mut(|data| data.insert_temp(host_id(), true));
}

/// Tells the bars whether music is playing. Call once a frame.
pub fn set_playing(ctx: &Context, playing: bool) {
    let now = ctx.input(|input| input.time);
    ctx.data_mut(|data| {
        let music = data.get_temp::<Music>(id());
        if music.is_none_or(|m| m.playing != playing) {
            // Already playing when first seen: nothing to ease from.
            let since = if music.is_some() { now } else { f64::NEG_INFINITY };
            data.insert_temp(id(), Music { playing, since });
        }
    });
}

/// Bar heights as fractions of the full height, `level` 0 at rest and 1 moving.
fn heights(time: f64, level: f32) -> [f32; 3] {
    std::array::from_fn(|bar| {
        let sine = |(period, phase): (f64, f64)| (TAU * time / period + phase).sin() as f32;
        let [main, second] = WAVE[bar];
        let moving = 0.62 + 0.26 * sine(main) + 0.12 * sine(second);
        REST[bar] + (moving - REST[bar]) * level
    })
}

/// Paints the bars inside `rect`.
pub fn paint_playing(painter: &Painter, rect: Rect, color: Color32) {
    let ctx = painter.ctx();
    // Nothing told yet: at rest, not easing there.
    let rest = Music { playing: false, since: f64::NEG_INFINITY };
    let music = ctx.data(|data| data.get_temp::<Music>(id())).unwrap_or(rest);
    let (now, hidden) = ctx.input(|input| {
        let view = input.viewport();
        // `visible` also covers a window the platform reports as occluded.
        (input.time, view.minimized == Some(true) || view.visible() == Some(false))
    });
    // The theme sets no animation time when the system asks for less motion.
    let still = ctx.global_style().animation_time == 0.0;
    let pixels_per_point = painter.pixels_per_point();
    let glyph = Glyph::new(rect, pixels_per_point);
    let color_hosted = color.gamma_multiply(painter.opacity());
    let bars = Bars { color: color_hosted, music, still, glyph };
    let hosted = ctx.viewport_id() == ViewportId::ROOT
        && ctx.data(|data| data.get_temp::<bool>(host_id())) == Some(true);
    let seen = painter.clip_rect().intersects(rect);

    if hosted && !still && !hidden {
        if seen {
            painter.add(PaintCallback { rect, callback: Arc::new(bars) });
        }
        return;
    }
    let (shapes, moving) = shapes(Bars { color, ..bars }, now);
    painter.extend(shapes);
    if moving && !hidden && seen {
        ctx.request_repaint_after(Duration::from_secs_f64(UI_STEP));
    }
}

/// The three bars at `time`, and whether they look different later.
fn shapes(bars: Bars, time: f64) -> (Vec<Shape>, bool) {
    let Bars { color, music, still, glyph } = bars;
    let eased = ((time - music.since) / EASE).clamp(0.0, 1.0) as f32;
    let eased = eased * eased * (3.0 - 2.0 * eased);
    let level = if music.playing { eased } else { 1.0 - eased };
    let level = if still { 0.0 } else { level };

    let shapes = heights(time, level)
        .into_iter()
        .enumerate()
        .map(|(bar, height)| {
            let x = glyph.left + bar as f32 * (glyph.width + glyph.gap);
            let bar = Rect::from_min_max(
                pos2(x, glyph.bottom - glyph.full * height),
                pos2(x + glyph.width, glyph.bottom),
            );
            let radius = CornerRadius::same(glyph.radius);
            Shape::Rect(RectShape::filled(bar, radius, color).with_round_to_pixels(false))
        })
        .collect();
    (shapes, !still && (music.playing || level > 0.0))
}

/// The shapes of a bars callback at `time` (seconds on egui's input clock) and
/// how long until they change; `None` for any other callback.
pub fn animate(callback: &PaintCallback, time: f64) -> Option<(Vec<Shape>, Option<Duration>)> {
    let bars = *callback.callback.downcast_ref::<Bars>()?;
    let (shapes, moving) = shapes(bars, time);
    let again = moving.then(|| Duration::from_secs_f64(STEP));
    Some((shapes, again))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{RawInput, Vec2};

    /// Frames a second the bars ask for, run as the host would run them.
    fn frames(
        playing: bool,
        on_screen: bool,
        minimized: bool,
        occluded: bool,
        reduced: bool,
    ) -> usize {
        let ctx = Context::default();
        if reduced {
            ctx.all_styles_mut(|style| style.animation_time = 0.0);
        }
        let mut time = 0.0;
        let mut count = 0;
        while time < 11.0 {
            let mut input = RawInput { time: Some(time), ..Default::default() };
            let viewport = input.viewports.entry(egui::ViewportId::ROOT).or_default();
            viewport.minimized = Some(minimized);
            viewport.occluded = Some(occluded);
            let mut output = ctx.run_ui(input, |ui| {
                set_playing(ui.ctx(), playing);
                let at = if on_screen { 10.0 } else { -500.0 };
                let rect = Rect::from_min_size(pos2(at, at), Vec2::splat(20.0));
                paint_playing(ui.painter(), rect, Color32::WHITE);
            });
            output.textures_delta.clear();
            let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            // Skip the first second: egui settles with a few extra frames.
            if time >= 1.0 {
                count += 1;
            }
            time += delay.as_secs_f64().clamp(1.0 / 144.0, 20.0);
        }
        count / 10
    }

    #[test]
    fn bars_ask_for_about_thirty_ui_frames_and_only_when_seen_moving() {
        let playing = frames(true, true, false, false, false);
        assert!((25..=36).contains(&playing), "{playing}");
        assert_eq!(frames(false, true, false, false, false), 0, "paused");
        assert_eq!(frames(true, false, false, false, false), 0, "off screen");
        assert_eq!(frames(true, true, true, false, false), 0, "minimized");
        assert_eq!(frames(true, true, false, true, false), 0, "occluded");
        assert_eq!(frames(true, true, false, false, true), 0, "reduced motion");
    }

    /// Runs one hosted frame and returns its bars callback, if any.
    fn hosted_frame(
        ctx: &Context,
        time: f64,
        playing: bool,
        occluded: bool,
    ) -> (Option<PaintCallback>, egui::FullOutput) {
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), Vec2::splat(100.0))),
            time: Some(time),
            ..Default::default()
        };
        input.viewports.entry(egui::ViewportId::ROOT).or_default().occluded = Some(occluded);
        let mut output = ctx.run_ui(input, |ui| {
            set_playing(ui.ctx(), playing);
            let rect = Rect::from_min_size(pos2(20.0, 20.0), Vec2::splat(20.0));
            paint_playing(ui.painter(), rect, Color32::WHITE);
        });
        output.textures_delta.clear();
        let callback = output.shapes.iter().find_map(|clipped| match &clipped.shape {
            Shape::Callback(callback) => Some(callback.clone()),
            _ => None,
        });
        (callback, output)
    }

    #[test]
    fn hosted_bars_use_no_ui_repaints_and_ask_for_a_smooth_cadence() {
        let ctx = Context::default();
        host_animates(&ctx);
        let (mut callback, mut output) = (None, None);
        for step in 0..4 {
            let (next, out) = hosted_frame(&ctx, f64::from(step) * 0.1, true, false);
            callback = next;
            output = Some(out);
        }
        let callback = callback.expect("host callback");
        let output = output.expect("frame");
        let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        assert!(delay > Duration::from_secs(60), "hosted bars requested UI repaint in {delay:?}");
        let (_, next) = animate(&callback, 1.0).expect("bars callback");
        assert_eq!(next, Some(Duration::from_secs_f64(STEP)));
        assert!((STEP - 1.0 / 60.0).abs() < 1e-12, "hosted cadence is sixty a second");

        let (hidden, out) = hosted_frame(&ctx, 1.0, true, true);
        assert!(hidden.is_none(), "occluded window needs no animation callback");
        let delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        assert!(delay > Duration::from_secs(60), "occluded bars requested UI repaint in {delay:?}");
    }

    #[test]
    fn hosted_bars_ease_to_rest_and_then_stop_asking_for_frames() {
        let ctx = Context::default();
        host_animates(&ctx);
        let _ = hosted_frame(&ctx, 0.0, true, false);
        let (callback, _) = hosted_frame(&ctx, 1.0, false, false);
        let callback = callback.expect("bars callback while easing");
        let (_, next) = animate(&callback, 1.0).expect("bars callback");
        assert_eq!(next, Some(Duration::from_secs_f64(STEP)), "easing out still moves");
        let (_, next) = animate(&callback, 1.0 + EASE + 0.01).expect("bars callback");
        assert!(next.is_none(), "bars keep asking for frames after settling");
    }

    #[test]
    fn bars_move_out_of_phase_and_rest_when_paused() {
        let a = heights(0.0, 1.0);
        let b = heights(0.25, 1.0);
        assert!(a != b && a[0] != a[1] && a[1] != a[2]);
        let next = heights(STEP, 1.0);
        let largest = a.iter().zip(&next).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(largest > 0.005, "a step moves: {largest}");
        assert_eq!(heights(0.3, 0.0), REST);
    }

    #[test]
    fn bars_move_smoothly_without_jumps_and_stay_in_range() {
        // The curve itself is continuous; the cadence only samples it.
        const SAMPLE: f64 = 1.0 / 240.0;
        let mut last = heights(0.0, 1.0);
        let mut travel = 0.0f32;
        for step in 1..=14_400 {
            let now = heights(f64::from(step) * SAMPLE, 1.0);
            for bar in 0..3 {
                assert!((0.2..=1.0).contains(&now[bar]), "{now:?}");
                let moved = (now[bar] - last[bar]).abs();
                // A third of a pixel a sample for bars 28 pixels high.
                assert!(moved < 0.035, "bar {bar} step {step}: {moved}");
                travel += moved;
            }
            last = now;
        }
        assert!(travel > 60.0, "it does move: {travel}");
    }

    #[test]
    fn sixty_hertz_steps_change_bar_heights_only_slightly() {
        // Before, at eight steps a second, a bar jumped by up to a fifth of its
        // height per picture; at the host's smooth cadence it glides.
        let mut last = heights(0.0, 1.0);
        let mut travel = 0.0f32;
        let mut largest = 0.0f32;
        for step in 1..=3_600 {
            let now = heights(f64::from(step) * STEP, 1.0);
            for bar in 0..3 {
                let moved = (now[bar] - last[bar]).abs();
                largest = largest.max(moved);
                travel += moved;
            }
            last = now;
        }
        assert!(largest < 0.03, "largest bar height step {largest} of full height");
        assert!(travel > 60.0, "it still travels: {travel}");
    }
}
