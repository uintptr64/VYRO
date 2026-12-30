//! What the volume controls of the player bar, the shell and the miniplayer
//! share: the value shown above the knob and the wheel steps.

use egui::{Align2, Color32, FontId, LayerId, Order, Rect, Ui, pos2, vec2};
use ytm_core::volume::VOLUME_WHEEL_STEP;

use crate::theme::ThemeTokens;

/// How long the value stays after the last change, and how long it takes to go.
const HOLD_SECONDS: f64 = 0.8;
const FADE_SECONDS: f64 = 0.3;

#[derive(Clone, Copy)]
struct Seen {
    volume: u8,
    changed_at: Option<f64>,
}

/// Shows "64 %" above the knob of the slider over `rail` while it is dragged
/// and after any change (keys, wheel, media keys, remote), then fades it out.
pub fn value_hint(ui: &Ui, rail: Rect, volume: u8, dragging: bool, tokens: &ThemeTokens) {
    let id = ui.scope_id().with("volume-hint");
    let now = ui.input(|input| input.time);
    let seen = ui.data(|data| data.get_temp::<Seen>(id));
    let mut seen = seen.unwrap_or(Seen { volume, changed_at: None });
    if dragging || seen.volume != volume {
        seen = Seen { volume, changed_at: Some(now) };
    }
    ui.data_mut(|data| data.insert_temp(id, seen));
    let Some(changed_at) = seen.changed_at else { return };
    let age = now - changed_at;
    let alpha = (1.0 - (age - HOLD_SECONDS) / FADE_SECONDS).clamp(0.0, 1.0) as f32;
    if alpha == 0.0 {
        return;
    }
    if age < HOLD_SECONDS {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(HOLD_SECONDS - age));
    } else {
        ui.ctx().request_repaint();
    }
    let painter = ui.ctx().layer_painter(LayerId::new(Order::Tooltip, id));
    let fade = |color: Color32| color.gamma_multiply(alpha);
    let text = painter.layout_no_wrap(
        format!("{volume} %"),
        FontId::proportional(12.0),
        fade(tokens.text.to_color32()),
    );
    let knob = rail.left() + rail.width() * f32::from(volume.min(100)) / 100.0;
    let size = text.size() + vec2(10.0, 4.0);
    let chip = Align2::CENTER_BOTTOM.anchor_size(pos2(knob, rail.center().y - 11.0), size);
    painter.rect_filled(chip, 4.0, fade(tokens.surface_raised.to_color32()));
    painter.galley(chip.min + vec2(5.0, 2.0), text, Color32::WHITE);
}

/// The volume after the wheel turns of this frame over `area`, if it changes.
pub fn wheel(ui: &Ui, area: Rect, volume: u8) -> Option<u8> {
    let turned: f32 = ui.input(|input| {
        if !input.pointer.hover_pos().is_some_and(|pos| area.contains(pos)) {
            return 0.0;
        }
        input
            .events
            .iter()
            .filter_map(|event| match event {
                egui::Event::MouseWheel { delta, .. } => Some(delta.y),
                _ => None,
            })
            .sum()
    });
    if turned == 0.0 {
        return None;
    }
    let notches = (turned.abs() / 50.0).ceil().max(1.0) as i32;
    let step = i32::from(VOLUME_WHEEL_STEP) * notches * if turned > 0.0 { 1 } else { -1 };
    let new = (i32::from(volume) + step).clamp(0, 100) as u8;
    (new != volume).then_some(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texts painted in one frame at `time` with the slider at `volume`.
    fn frame(ctx: &egui::Context, time: f64, volume: u8) -> Vec<String> {
        let tokens = ThemeTokens::dark();
        let input = egui::RawInput { time: Some(time), ..Default::default() };
        let mut out = ctx.run_ui(input, |ui| {
            let rail = Rect::from_min_size(pos2(100.0, 100.0), vec2(100.0, 4.0));
            value_hint(ui, rail, volume, false, &tokens);
        });
        out.textures_delta.clear();
        out.shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_value_shows_after_a_change_and_goes_away() {
        let ctx = egui::Context::default();
        assert!(frame(&ctx, 0.0, 70).is_empty(), "nothing before a change");
        assert_eq!(frame(&ctx, 1.0, 64), ["64 %"]);
        assert_eq!(frame(&ctx, 1.5, 64), ["64 %"]);
        assert!(frame(&ctx, 3.0, 64).is_empty());
    }
}
