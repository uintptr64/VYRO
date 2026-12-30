//! The small round buttons that sit on a card or tile while it is in use, and
//! when a card counts as in use.

use crate::widgets::controls::HoverTip as _;
use egui::{
    Color32, CornerRadius, Event, Id, Key, Rect, Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo,
    accesskit::Role,
};

use crate::theme::ThemeTokens;
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::style::{accent_text, text_color};

/// Side of one button on a tile.
pub const GLYPH: f32 = 32.0;
/// Whether keyboard focus should show: the last thing that moved it was Tab or
/// an arrow key. A pointer press, or the pointer leaving, clears that, so focus
/// left by a mouse click shows nothing. Safe to call many times a frame; call it
/// before anything consumes those keys.
pub fn keyboard_focus(ui: &Ui) -> bool {
    let key = Id::unique("judge-keyboard-focus");
    let was: bool = ui.data(|data| data.get_temp(key)).unwrap_or(false);
    let now = ui.input(|input| {
        input.events.iter().fold(was, |keyboard, event| match event {
            Event::Key {
                key: Key::Tab | Key::ArrowLeft | Key::ArrowRight | Key::ArrowUp | Key::ArrowDown,
                pressed: true,
                ..
            } => true,
            Event::PointerButton { pressed: true, .. } | Event::PointerGone => false,
            _ => keyboard,
        })
    });
    if now != was {
        ui.data_mut(|data| data.insert_temp(key, now));
    }
    now
}

/// Shift+Tab was pressed this frame. Buttons that exist only while their tile is
/// in use are then all registered, unseen, so focus can step back onto the ones
/// of the tile before.
pub fn tabbing_back(ui: &Ui) -> bool {
    ui.input(|input| {
        input.events.iter().any(|event| {
            matches!(event, Event::Key { key: Key::Tab, pressed: true, modifiers, .. } if modifiers.shift)
        })
    })
}

/// Whether a tile shows its buttons: under the pointer, or holding focus that
/// came from the keyboard.
pub fn in_use(ui: &Ui, tile: Id, hovered: bool, focused: bool) -> bool {
    let key = tile.with("pointer-over");
    let was: bool = ui.data(|data| data.get_temp(key)).unwrap_or(false);
    if was != hovered {
        ui.data_mut(|data| data.insert_temp(key, hovered));
    }
    // Not when the page only scrolled under a resting pointer.
    let moved = ui
        .input(|input| input.pointer.delta() != Vec2::ZERO || input.pointer.latest_pos().is_none());
    if was && !hovered && moved {
        // The pointer left this tile.
        ui.data_mut(|data| data.insert_temp(Id::unique("judge-keyboard-focus"), false));
        return false;
    }
    hovered || (focused && keyboard_focus(ui))
}

/// The colours of a tile's buttons, which depend on what is under them.
#[derive(Debug, Clone, Copy)]
pub struct Look {
    /// Heart and add.
    pub plain: Color32,
    /// Disc behind each button.
    pub disc: Color32,
    /// Keyboard focus ring.
    pub ring: Color32,
}

impl Look {
    /// Over artwork, on a dark shade: the same in every theme.
    pub fn on_art(tokens: &ThemeTokens) -> Self {
        let _ = tokens;
        Self { plain: Color32::WHITE, disc: Color32::from_black_alpha(170), ring: Color32::WHITE }
    }

    /// On a tile's own hover fill, with nothing darker behind.
    pub fn on_tile(tokens: &ThemeTokens, fill: Color32) -> Self {
        Self {
            plain: text_color(tokens, fill),
            disc: tokens.surface_alt.to_color32(),
            ring: accent_text(tokens, fill),
        }
    }
}

/// The dark shade under buttons that lie over artwork.
pub fn scrim(tokens: &ThemeTokens, fade: f32) -> Color32 {
    let alpha = if tokens.high_contrast { 255 } else { 215 };
    Color32::from_black_alpha(alpha).gamma_multiply(fade)
}

/// One round button. While `active` is false (fading out) it is only
/// painted and cannot be clicked or focused.
#[allow(clippy::too_many_arguments)]
pub fn glyph(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    icon: Icon,
    color: Color32,
    look: Look,
    name: &str,
    tooltip: &str,
    enabled: bool,
    active: bool,
    fade: f32,
) -> bool {
    // Sensing drags too keeps a press on the button from dragging what is below.
    let response = active.then(|| ui.interact(rect, id, Sense::click_and_drag()));
    let focused = response.as_ref().is_some_and(egui::Response::has_focus);
    let hot = enabled && (focused || response.as_ref().is_some_and(egui::Response::hovered));
    let color = if enabled { color } else { color.gamma_multiply(0.4) };
    let painter = ui.painter().clone();
    let radius = rect.width() * 0.5;
    painter.circle_filled(rect.center(), radius - 1.0, look.disc.gamma_multiply(fade));
    // Pointed at: the glyph itself gets whiter, never thicker.
    let at = Rect::from_center_size(rect.center(), Vec2::splat(rect.width() * 0.52));
    let ink = if hot { if color == look.plain { Color32::WHITE } else { color } } else { color };
    paint_icon(&painter, at, icon, ink.gamma_multiply(fade));
    if focused {
        painter.rect_stroke(
            rect,
            CornerRadius::same(radius as u8),
            Stroke::new(2.0, look.ring),
            StrokeKind::Outside,
        );
    }
    let Some(response) = response else { return false };
    let response = response.hover_tip(tooltip);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, name.to_owned()));
    enabled && response.clicked()
}
