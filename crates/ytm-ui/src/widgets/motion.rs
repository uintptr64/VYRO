//! The one set of durations and curves. Every motion is driven by the input
//! clock, can be turned round midway, asks for no frame after it ends and is
//! off when the animation time is zero (reduced motion).

use egui::{Context, Id};

/// Hover fills, lifts and the play disc.
pub const HOVER: f32 = 0.12;
/// A page coming in.
pub const PAGE: f32 = 0.15;
/// Sliding selections and the sidebar.
pub const SLIDE: f32 = 0.16;
/// Dialogs, menus and toasts.
pub const POP: f32 = 0.14;
/// The cover and title of a new song, and a cover that has just loaded.
pub const FADE: f32 = 0.2;

/// True when the desktop asks for reduced motion.
pub fn still(ctx: &Context) -> bool {
    ctx.global_style().animation_time <= 0.0
}

/// Fast at first, settling at the end.
pub fn ease_out(t: f32) -> f32 {
    let left = 1.0 - t.clamp(0.0, 1.0);
    1.0 - left * left * left
}

#[derive(Clone, Copy)]
struct Since {
    key: u64,
    start: f64,
    seen: u64,
}

fn run(ctx: &Context, id: Id, key: u64, secs: f32, fresh: bool) -> f32 {
    // One lock at a time: the context cannot be asked from inside `input`.
    let pass = ctx.cumulative_pass_nr();
    let now = ctx.input(|input| input.time);
    let mut since = ctx.data_mut(|data| data.get_temp::<Since>(id)).unwrap_or(Since {
        key,
        // Nothing moves in the first frames of a window.
        start: if fresh && pass > 2 { now } else { f64::NEG_INFINITY },
        seen: pass,
    });
    let reopened = fresh && pass > since.seen + 1;
    if since.key != key || reopened {
        since.key = key;
        since.start = now;
    }
    since.seen = pass;
    ctx.data_mut(|data| data.insert_temp(id, since));
    let t = ((now - since.start) / f64::from(secs)) as f32;
    if still(ctx) || t >= 1.0 {
        return 1.0;
    }
    ctx.request_repaint();
    ease_out(t)
}

/// 0 to 1 after `key` changes; 1 while it stays.
pub fn changed(ctx: &Context, id: Id, key: impl std::hash::Hash, secs: f32) -> f32 {
    run(ctx, id, egui::util::hash(key), secs, false)
}

/// Marks `key` as already arrived for [`changed`], with no animation.
pub fn snap(ctx: &Context, id: Id, key: impl std::hash::Hash) {
    let pass = ctx.cumulative_pass_nr();
    let key = egui::util::hash(key);
    let mut since = ctx.data_mut(|data| data.get_temp::<Since>(id)).unwrap_or(Since {
        key,
        start: f64::NEG_INFINITY,
        seen: pass,
    });
    since.key = key;
    since.start = f64::NEG_INFINITY;
    since.seen = pass;
    ctx.data_mut(|data| data.insert_temp(id, since));
}

/// 0 to 1 after something starts being shown; 1 while it stays shown.
pub fn appear(ctx: &Context, id: Id, secs: f32) -> f32 {
    run(ctx, id, 0, secs, true)
}

/// `value`, gliding to each new target.
pub fn glide(ctx: &Context, id: Id, value: f32, secs: f32) -> f32 {
    let secs = if still(ctx) { 0.0 } else { secs };
    ctx.animate_value_with_time(id, value, secs)
}

/// Sets a glide straight to `value`, with no animation.
pub fn glide_snap(ctx: &Context, id: Id, value: f32) {
    ctx.animate_value_with_time(id, value, 0.0);
}

/// Grows the shapes of `layer` from a little smaller round `centre`.
pub fn pop(ctx: &Context, layer: egui::LayerId, centre: egui::Pos2, t: f32) {
    if t < 1.0 {
        let scale = 0.96 + 0.04 * t;
        let transform = egui::emath::TSTransform::new(centre.to_vec2() * (1.0 - scale), scale);
        ctx.graphics_mut(|graphics| graphics.entry(layer).transform(transform));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_curve_starts_and_ends_exactly() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert!(ease_out(0.5) > 0.5);
    }
}
