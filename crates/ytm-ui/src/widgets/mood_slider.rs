//! The library sidebar's "Chill | Focus" sliding switch and its collapsed
//! icon-button form.

use egui::{Align2, FontId, Rect, Sense, Ui, WidgetInfo, accesskit::Role, pos2, vec2};

use crate::theme::ThemeTokens;
use crate::view_model::Mood;
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{HoverTip as _, icon_button};
use crate::widgets::icons::Icon;
use crate::widgets::style::{muted_text, paint_focus_ring_radius};

const HEIGHT: f32 = 32.0;
const KNOB_INSET: f32 = 3.0;

/// The expanded two-position switch. Returns the newly chosen mood when changed.
pub fn show(ui: &mut Ui, tokens: &ThemeTokens, mood: Mood) -> Option<Mood> {
    let width = ui.available_width().max(120.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::hover());
    let half = rect.width() * 0.5;
    let left_rect = Rect::from_min_size(rect.min, vec2(half, rect.height()));
    let right_rect =
        Rect::from_min_size(pos2(rect.left() + half, rect.top()), vec2(half, rect.height()));
    let id = ui.scope_id().with("mood-slider");
    let left = ui.interact(left_rect, id.with("chill"), Sense::click());
    let right = ui.interact(right_rect, id.with("focus"), Sense::click());
    let focused_left = left.has_focus();
    let focused_right = right.has_focus();
    crate::probe_record!(ui.ctx(), "main", "mood.chill", left_rect, focused_left);
    crate::probe_record!(ui.ctx(), "main", "mood.focus", right_rect, focused_right);
    let reduced = ui.style().animation_time <= 0.0 || ytm_os::prefers_reduced_motion();
    let progress = if reduced {
        if mood == Mood::Focus { 1.0 } else { 0.0 }
    } else {
        ui.ctx().animate_bool_with_time(
            id.with("knob"),
            mood == Mood::Focus,
            crate::widgets::motion::SLIDE,
        )
    };
    let track_fill = crate::widgets::paint::FIELD_FILL;
    let painter = ui.painter().clone();
    let radius = f32::from(crate::widgets::paint::RADIUS_FIELD);
    crate::widgets::paint::control(&painter, rect, radius, track_fill, tokens);
    let knob_w = ((rect.width() - KNOB_INSET * 2.0) * 0.5).max(0.0);
    let knob_x = rect.left() + KNOB_INSET + progress * knob_w;
    let knob = Rect::from_min_size(
        pos2(knob_x, rect.top() + KNOB_INSET),
        vec2(knob_w, rect.height() - KNOB_INSET * 2.0),
    );
    crate::widgets::paint::gradient_rect(
        &painter,
        knob,
        radius - 1.0,
        crate::widgets::paint::fill_stops(tokens),
    );
    let active = tokens.on_accent().to_color32();
    let inactive = muted_text(tokens, track_fill);
    let font = FontId::proportional(12.5);
    // Each word is cut at the knob's edges, dark on it and light beside it, so
    // it reads at every moment of the slide.
    let left_of = Rect::from_min_max(rect.min, pos2(knob.left(), rect.bottom()));
    let right_of = Rect::from_min_max(pos2(knob.right(), rect.top()), rect.max);
    let under_knob = Rect::from_x_y_ranges(knob.x_range(), rect.y_range());
    for (piece, color) in [(left_of, inactive), (under_knob, active), (right_of, inactive)] {
        let painter = painter.with_clip_rect(piece.intersect(painter.clip_rect()));
        for (word, half_rect) in [("Chill", left_rect), ("Focus", right_rect)] {
            if half_rect.intersects(piece) {
                painter.text(
                    half_rect.center(),
                    Align2::CENTER_CENTER,
                    display_text(word).as_ref(),
                    font.clone(),
                    color,
                );
            }
        }
    }
    if focused_left {
        paint_focus_ring_radius(&painter, left_rect, 15, tokens);
    }
    if focused_right {
        paint_focus_ring_radius(&painter, right_rect, 15, tokens);
    }
    left.widget_info(|| {
        WidgetInfo::selected(Role::RadioButton, true, mood == Mood::Chill, "Chill")
    });
    right.widget_info(|| {
        WidgetInfo::selected(Role::RadioButton, true, mood == Mood::Focus, "Focus")
    });
    let _left_tip = left.clone().hover_tip("Show your library");
    let _right_tip = right.clone().hover_tip("Focus playlists for work and study");

    let mut chosen = None;
    let mut click = |response: &egui::Response, target: Mood| {
        let keyboard = response.has_focus()
            && ui.input(|input| {
                input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
            });
        if response.clicked() || keyboard {
            chosen = Some(target);
        }
    };
    click(&left, Mood::Chill);
    click(&right, Mood::Focus);
    if focused_left || focused_right {
        let key = |key: egui::Key| ui.input(|input| input.key_pressed(key));
        if key(egui::Key::ArrowRight) || key(egui::Key::End) {
            chosen = Some(Mood::Focus);
        } else if key(egui::Key::ArrowLeft) || key(egui::Key::Home) {
            chosen = Some(Mood::Chill);
        }
    }
    chosen.filter(|next| *next != mood)
}

/// The collapsed sidebar's one small icon button.
pub fn collapsed(ui: &mut Ui, tokens: &ThemeTokens, mood: Mood) -> Option<Mood> {
    let (icon, label) = match mood {
        Mood::Chill => (Icon::Moon, "Switch to Focus"),
        Mood::Focus => (Icon::Preview, "Switch to Chill"),
    };
    let response = icon_button(ui, tokens, icon, label, mood == Mood::Focus, true, 34.0);
    crate::probe_record!(ui.ctx(), "main", "mood.toggle", response.rect(), response.has_focus());
    response.clicked().then(|| mood.other())
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, Event, Key, Modifiers, RawInput, pos2, vec2};

    fn frame(ctx: &Context, mood: Mood, time: f64, events: Vec<Event>) -> Option<Mood> {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(320.0, 80.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let tokens = ThemeTokens::dark();
        let mut out = None;
        let mut output = ctx.run_ui(input, |ui| {
            egui::Area::new(egui::Id::unique("mood-test")).fixed_pos(pos2(0.0, 0.0)).show(
                ui.ctx(),
                |ui| {
                    ui.set_width(300.0);
                    out = show(ui, &tokens, mood);
                },
            );
        });
        output.textures_delta.clear();
        out
    }

    fn key(key: Key, pressed: bool) -> Event {
        Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE }
    }

    #[test]
    fn keyboard_switches_mood() {
        let ctx = Context::default();
        let _ = frame(&ctx, Mood::Chill, 0.0, vec![]);
        let _ = frame(&ctx, Mood::Chill, 0.1, vec![key(Key::Tab, true), key(Key::Tab, false)]);
        let _ = frame(&ctx, Mood::Chill, 0.2, vec![]);
        let chosen = frame(
            &ctx,
            Mood::Chill,
            0.3,
            vec![key(Key::ArrowRight, true), key(Key::ArrowRight, false)],
        );
        assert_eq!(chosen, Some(Mood::Focus));
        let chosen = frame(
            &ctx,
            Mood::Focus,
            0.4,
            vec![key(Key::ArrowLeft, true), key(Key::ArrowLeft, false)],
        );
        assert_eq!(chosen, Some(Mood::Chill));
    }

    #[test]
    fn collapsed_button_toggles_with_a_tooltip_label() {
        let ctx = Context::default();
        let tokens = ThemeTokens::dark();
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(120.0, 80.0))),
            time: Some(0.0),
            ..Default::default()
        };
        let mut out = None;
        let mut output = ctx.run_ui(input, |ui| {
            egui::Area::new(egui::Id::unique("collapsed-test")).fixed_pos(pos2(0.0, 0.0)).show(
                ui.ctx(),
                |ui| {
                    out = collapsed(ui, &tokens, Mood::Chill);
                },
            );
        });
        output.textures_delta.clear();
        assert_eq!(out, None);
    }
}
