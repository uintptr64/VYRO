//! The round play button in the middle of a cover, and what it shows for the
//! playing song. The playing song never shows a play triangle while it plays:
//! the bars at rest, pause in use.

use egui::{Color32, Context, Id, Painter, Pos2, Rect, Stroke, Vec2};
use ytm_core::VideoState;

use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::playing::paint_playing;

fn state_id() -> Id {
    Id::unique("play-disc-state")
}

/// Tells the covers what the player is doing; once per frame.
pub fn set_state(ctx: &Context, state: VideoState) {
    ctx.data_mut(|data| data.insert_temp(state_id(), state));
}

fn state(ctx: &Context) -> VideoState {
    ctx.data(|data| data.get_temp(state_id())).unwrap_or(VideoState::Unknown)
}

/// What the middle of a cover shows, if anything. `current` is the playing (or
/// paused) song's cover, `in_use` one under the pointer or keyboard focus.
pub fn face(ctx: &Context, current: bool, in_use: bool) -> Option<Icon> {
    if !current {
        return in_use.then_some(Icon::Play);
    }
    Some(match state(ctx) {
        VideoState::Buffering => Icon::Spinner,
        VideoState::Playing if in_use => Icon::Pause,
        VideoState::Playing => Icon::Equalizer,
        _ => Icon::Play,
    })
}

/// What clicking the middle does, for tooltips and accessible names.
pub fn verb(ctx: &Context, current: bool) -> &'static str {
    if current && matches!(state(ctx), VideoState::Playing | VideoState::Buffering) {
        "Pause"
    } else {
        "Play"
    }
}

/// The disc's diameter on a cover of this side.
pub fn diameter(cover: f32) -> f32 {
    (cover * 0.28).clamp(30.0, 46.0).min(cover * 0.7)
}

/// A dark translucent disc with a white glyph.
pub fn paint(painter: &Painter, center: Pos2, diameter: f32, icon: Icon, hot: bool, fade: f32) {
    let back = Color32::from_black_alpha(if hot { 225 } else { 170 });
    painter.circle(center, diameter * 0.5, back.gamma_multiply(fade), Stroke::NONE);
    let mark = Rect::from_center_size(center, Vec2::splat(diameter * 0.56));
    let white = Color32::WHITE.gamma_multiply(fade);
    if icon == Icon::Equalizer {
        paint_playing(painter, mark, white);
    } else {
        paint_icon(painter, mark, icon, white);
    }
}
