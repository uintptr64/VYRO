//! Shared visual components for the native shell and every window.
//!
//! Everything is painted from [`ThemeTokens`]; no widget carries a hard-coded theme
//! colour. The only hard-coded colours are the brand mark's and the neutral
//! black/white used by the contrast helper to pick readable ink on accent fills.

use crate::widgets::controls::HoverTip as _;
use crate::widgets::volume;
use ytm_core::volume::VOLUME_KEY_STEP;

use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Layout, Pos2, Rect, Response, RichText, Sense,
    Shape, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, accesskit::Role,
};

use crate::theme::{RADIUS_CONTROL, ThemeTokens};
use crate::widgets::paint;

/// Fully rounded ends (egui clamps the radius to half the height).
const PILL: u8 = paint::RADIUS_FIELD;
use crate::widgets::bidi::display_text;

pub(crate) const TITLE_BAR_HEIGHT: f32 = 36.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Icon {
    Minimize,
    Maximize,
    Restore,
    Close,
    Settings,
    Miniplayer,
    Update,
    SignIn,
    MusicNote,
    Play,
    Pause,
    Next,
    Prev,
    Shuffle,
    Repeat,
    RepeatOne,
    Mute,
    VolumeHigh,
    VolumeLow,
    Warning,
    Info,
    Trash,
    Pin,
    PinOff,
    PipExit,
    Keyboard,
    Wifi,
    Check,
    Spinner,
}

pub(crate) fn luma(color: Color32) -> f32 {
    fn channel(c: u8) -> f32 {
        let c = f32::from(c) / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    }
    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

pub(crate) fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let la = luma(a);
    let lb = luma(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Picks black or white ink, whichever contrasts more with `bg`.
pub(crate) fn readable_on(bg: Color32) -> Color32 {
    let dark = Color32::from_rgb(16, 16, 18);
    let light = Color32::from_rgb(255, 255, 255);
    if contrast_ratio(dark, bg) >= contrast_ratio(light, bg) { dark } else { light }
}

/// Returns a colour at least as legible as 4.5:1 against `bg`, moving `desired` toward
/// the theme's text colour only as far as needed.
pub(crate) fn ensure_contrast(desired: Color32, bg: Color32, tokens: &ThemeTokens) -> Color32 {
    if contrast_ratio(desired, bg) >= 4.5 {
        return desired;
    }
    let target = tokens.text.to_color32();
    for step in 1..=20 {
        let t = step as f32 / 20.0;
        let mixed = blend(desired, target, t);
        if contrast_ratio(mixed, bg) >= 4.5 {
            return mixed;
        }
    }
    if contrast_ratio(target, bg) >= 4.5 { target } else { readable_on(bg) }
}

pub(crate) fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (f32::from(x) * (1.0 - t) + f32::from(y) * t).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

pub(crate) fn muted_on(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    ensure_contrast(tokens.text_muted.to_color32(), bg, tokens)
}

/// Text in the danger colour, adjusted to meet 4.5:1 on `bg`.
pub(crate) fn danger_on(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    ensure_contrast(tokens.danger.to_color32(), bg, tokens)
}

/// Text in the success colour, adjusted to meet 4.5:1 on `bg`.
pub(crate) fn success_on(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    ensure_contrast(tokens.success.to_color32(), bg, tokens)
}

/// Text in the warning colour, adjusted to meet 4.5:1 on `bg`.
pub(crate) fn warning_on(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    ensure_contrast(tokens.warning.to_color32(), bg, tokens)
}

pub(crate) fn fill_background(ui: &Ui, tokens: &ThemeTokens) {
    let rect = ui.max_rect();
    ui.painter().rect_filled(rect, CornerRadius::ZERO, tokens.background.to_color32());
}

/// Registers the bundled app fonts (Inter body, Open Sans title bars) once per
/// egui context. System CJK/Arabic/Hebrew/emoji fallbacks are
/// looked up lazily for text that needs them (see `widgets::fonts`), so this no
/// longer loads every fallback face on startup.
pub(crate) fn install_system_fallback_fonts(ctx: &egui::Context) {
    crate::widgets::fonts::install_app_fonts(ctx);
    crate::widgets::fonts::settle_glyphs(ctx);
}

impl Icon {
    fn material(self) -> (crate::widgets::icons::MaterialSymbol, bool) {
        use crate::widgets::icons::MaterialSymbol as S;
        let symbol = match self {
            Self::Minimize => S::Remove,
            Self::Maximize => S::CropSquare,
            Self::Restore => S::FilterNone,
            Self::Close => S::Close,
            Self::Settings => S::Settings,
            Self::Miniplayer => S::PictureInPictureAlt,
            Self::Update => S::ArrowCircleUp,
            Self::SignIn => S::Login,
            Self::MusicNote => S::MusicNote,
            Self::Play => S::PlayArrow,
            Self::Pause => S::Pause,
            Self::Next => S::SkipNext,
            Self::Prev => S::SkipPrevious,
            Self::Shuffle => S::Shuffle,
            Self::Repeat => S::Repeat,
            Self::RepeatOne => S::RepeatOne,
            Self::Mute => S::VolumeOff,
            Self::VolumeHigh => S::VolumeUp,
            Self::VolumeLow => S::VolumeDown,
            Self::Warning => S::Warning,
            Self::Info => S::Info,
            Self::Trash => S::Delete,
            Self::Pin => S::PushPin,
            Self::PinOff => S::KeepOff,
            Self::PipExit => S::PipExit,
            Self::Keyboard => S::Keyboard,
            Self::Wifi => S::Wifi,
            Self::Check => S::Check,
            Self::Spinner => S::ProgressActivity,
        };
        (symbol, symbol.filled())
    }
}

pub(crate) fn draw_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let (symbol, filled) = icon.material();
    crate::widgets::icons::paint_glyph(painter, rect, symbol, filled, color);
}

use std::sync::{Arc, OnceLock};

const LOGO_PNG: &[u8] = include_bytes!("../../../../assets/icons/vyro.png");
/// The mark without the logo's margin, as large as the icons beside it.
const WINDOW_PNG: &[u8] = include_bytes!("../../../../assets/icons/vyro-window.png");

/// The Vyro mark: white on a transparent ground, black on a light theme (no wordmark;
/// "Vyro" is UI text where appropriate). Decoded once per pixel size and resampled to
/// the requested square.
pub(crate) fn draw_logo(painter: &egui::Painter, rect: Rect) {
    let pixels_per_point = painter.ctx().pixels_per_point();
    let pixels = (rect.width() * pixels_per_point).round().max(1.0) as u32;
    if let Some(texture) = logo_texture(painter.ctx(), pixels) {
        let min = (rect.min.to_vec2() * pixels_per_point).round() / pixels_per_point;
        let size = Vec2::splat(pixels as f32 / pixels_per_point);
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let target = Rect::from_min_size(min.to_pos2(), size);
        let tint = if painter.ctx().global_style().visuals.dark_mode {
            Color32::WHITE
        } else {
            Color32::BLACK
        };
        painter.image(texture.id(), target, uv, tint);
    }
}

/// The mark as a window's icon (taskbar, Alt-Tab): white, or black for a light taskbar.
/// Made once, so a window that is described every frame costs nothing.
pub fn window_icon(light: bool) -> Arc<egui::IconData> {
    static ICONS: [OnceLock<Arc<egui::IconData>>; 2] = [OnceLock::new(), OnceLock::new()];
    ICONS[usize::from(light)].get_or_init(|| Arc::new(decode_window_icon(light))).clone()
}

fn decode_window_icon(light: bool) -> egui::IconData {
    let Ok(mark) = image::load_from_memory(WINDOW_PNG) else { return egui::IconData::default() };
    let mut rgba = mark.to_rgba8().into_raw();
    if light {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[..3].fill(0);
        }
    }
    egui::IconData { rgba, width: 256, height: 256 }
}

/// The Vyro mark at `pixels` square, decoded once per size.
fn logo_texture(ctx: &egui::Context, pixels: u32) -> Option<egui::TextureHandle> {
    let id = egui::Id::unique(("vyro-logo", pixels));
    if let Some(texture) = ctx.data(|data| data.get_temp::<egui::TextureHandle>(id)) {
        return Some(texture);
    }
    let mark = image::load_from_memory(LOGO_PNG).ok()?;
    let mark = mark.resize_exact(pixels, pixels, image::imageops::FilterType::Lanczos3).to_rgba8();
    let size = [pixels as usize; 2];
    let mark = egui::ColorImage::from_rgba_unmultiplied(size, mark.as_raw());
    let texture = ctx.load_texture("vyro-logo", mark, egui::TextureOptions::LINEAR);
    ctx.data_mut(|data| data.insert_temp(id, texture.clone()));
    Some(texture)
}

pub(crate) fn icon_button(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    icon: Icon,
    accessible_name: &str,
    size: Vec2,
    enabled: bool,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let response = response.hover_tip(accessible_name);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, accessible_name));
    let hovered = enabled && response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let pressed = enabled && response.is_pointer_button_down_on();
    // Only the square title-bar buttons light up behind; elsewhere the glyph
    // itself answers.
    let title_bar = size.y >= crate::shell::TITLE_BAR_HEIGHT;
    let radius = if title_bar { 0 } else { RADIUS_CONTROL };
    if title_bar && (pressed || hovered) {
        let fill = if pressed { tokens.selection } else { tokens.surface_raised };
        ui.painter().rect_filled(rect, CornerRadius::ZERO, fill.to_color32());
    }
    if response.has_focus() && enabled {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            CornerRadius::same(radius),
            Stroke::new(1.5, tokens.accent.to_color32()),
            StrokeKind::Inside,
        );
    }
    let icon_size = (size.x.min(size.y) * 0.55).min(22.0);
    let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(icon_size));
    let color = if !enabled {
        muted_on(tokens, tokens.surface.to_color32())
    } else if pressed {
        Color32::from_gray(0xC0)
    } else if hovered {
        Color32::WHITE
    } else {
        tokens.text.to_color32()
    };
    draw_icon(ui.painter(), icon_rect, icon, color);
    if enabled && response.clicked() {
        // The caller decides what the click means; keep the response clickable.
    }
    response
}

/// Returns true when a click or keyboard activation happened on this response.
pub(crate) fn activated(ui: &Ui, response: &Response) -> bool {
    if response.clicked() {
        return true;
    }
    if response.has_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space))
    {
        return true;
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ButtonKind {
    Secondary,
    Primary,
    Danger,
    Ghost,
}

pub(crate) fn button(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    text: &str,
    kind: ButtonKind,
    enabled: bool,
) -> Response {
    let (fill, ink, stroke) = match kind {
        ButtonKind::Secondary => (
            tokens.surface_raised.to_color32(),
            tokens.text.to_color32(),
            crate::widgets::paint::edge(tokens),
        ),
        ButtonKind::Primary => {
            let fill = tokens.fill_end.to_color32();
            (fill, tokens.on_accent().to_color32(), Stroke::NONE)
        }
        ButtonKind::Danger => {
            let fill = tokens.danger.to_color32();
            (fill, readable_on(fill), Stroke::NONE)
        }
        ButtonKind::Ghost => {
            (Color32::TRANSPARENT, tokens.text.to_color32(), crate::widgets::paint::edge(tokens))
        }
    };
    let fill = if enabled { fill } else { tokens.surface_alt.to_color32() };
    let ink = if enabled { ink } else { muted_on(tokens, fill) };
    let gradient = enabled && kind == ButtonKind::Primary;
    let stroke = if enabled { stroke } else { paint::edge(tokens) };
    // The surface is painted underneath once the button's rectangle is known.
    let under = ui.painter().add(Shape::Noop);
    let widget = egui::Button::new(RichText::new(text).size(15.0).color(ink))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(PILL))
        .min_size(Vec2::new(0.0, 30.0));
    let response = ui.add_enabled(enabled, widget);
    let hover = paint::transition(ui, response.id.with("hover"), enabled && response.hovered());
    let rect = response.rect;
    let radius = f32::from(PILL);
    if gradient {
        let pressed = response.is_pointer_button_down_on();
        let stops = paint::primary_stops(tokens, hover, pressed);
        let shape = paint::gradient_shape(ui.painter().pixels_per_point(), rect, radius, stops);
        ui.painter().set(under, shape);
    } else {
        let bg = if kind == ButtonKind::Danger {
            blend(fill, tokens.text.to_color32(), 0.08 * hover)
        } else {
            paint::mix(fill, tokens.surface_raised.to_color32(), hover)
        };
        let stroke = Stroke::new(stroke.width, stroke.color);
        ui.painter().set(
            under,
            egui::epaint::RectShape::new(
                rect,
                CornerRadius::same(PILL),
                bg,
                stroke,
                StrokeKind::Inside,
            ),
        );
    }
    if enabled && response.has_focus() {
        let ring = match kind {
            ButtonKind::Primary | ButtonKind::Danger => readable_on(fill),
            ButtonKind::Secondary => ensure_contrast(tokens.accent.to_color32(), fill, tokens),
            ButtonKind::Ghost => {
                ensure_contrast(tokens.accent.to_color32(), tokens.background.to_color32(), tokens)
            }
        };
        ui.painter().rect_stroke(
            response.rect.shrink(1.0),
            CornerRadius::same(PILL),
            Stroke::new(2.0, ring),
            StrokeKind::Inside,
        );
    }
    response
}

/// Approximate width of a [`button`] with `text`, for centring button groups.
pub(crate) fn button_width(ui: &Ui, text: &str) -> f32 {
    let galley =
        ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(15.0), Color32::WHITE);
    galley.size().x + ui.spacing().button_padding.x * 2.0
}

pub(crate) fn icon_text_button(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    icon: Icon,
    text: &str,
    kind: ButtonKind,
    enabled: bool,
) -> Response {
    let (fill, ink, stroke) = match kind {
        ButtonKind::Secondary => (
            tokens.surface_raised.to_color32(),
            tokens.text.to_color32(),
            crate::widgets::paint::edge(tokens),
        ),
        ButtonKind::Primary => {
            let fill = tokens.fill_end.to_color32();
            (fill, tokens.on_accent().to_color32(), Stroke::NONE)
        }
        ButtonKind::Danger => {
            let fill = tokens.danger.to_color32();
            (fill, readable_on(fill), Stroke::NONE)
        }
        ButtonKind::Ghost => {
            (Color32::TRANSPARENT, tokens.text.to_color32(), crate::widgets::paint::edge(tokens))
        }
    };
    let fill = if enabled { fill } else { tokens.surface_alt.to_color32() };
    let ink = if enabled { ink } else { muted_on(tokens, fill) };
    let text_width = text.chars().count() as f32 * 7.2;
    // Never narrower than the label: the estimate is short for wide letters.
    let label = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(14.5), ink);
    let width = (text_width + 42.0).max(label.size().x + 44.0).max(80.0);
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(width, 30.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, text));
    let hovered = enabled && response.hovered();
    let hover = paint::transition(ui, response.id.with("hover"), hovered);
    if enabled && kind == ButtonKind::Primary {
        let stops = paint::primary_stops(tokens, hover, response.is_pointer_button_down_on());
        paint::gradient_rect(ui.painter(), rect, f32::from(PILL), stops);
    } else {
        let bg = blend(fill, tokens.text.to_color32(), 0.08 * hover);
        let bg = if bg == Color32::TRANSPARENT { tokens.surface_alt.to_color32() } else { bg };
        paint::control(ui.painter(), rect, f32::from(PILL), bg, tokens);
        ui.painter().rect_stroke(rect, CornerRadius::same(PILL), stroke, StrokeKind::Inside);
    }
    let icon_rect =
        Rect::from_center_size(Pos2::new(rect.left() + 18.0, rect.center().y), Vec2::splat(15.0));
    draw_icon(ui.painter(), icon_rect, icon, ink);
    ui.painter().text(
        Pos2::new(rect.left() + 32.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(14.5),
        ink,
    );
    if response.has_focus() && enabled {
        let ring = match kind {
            ButtonKind::Primary | ButtonKind::Danger => readable_on(fill),
            ButtonKind::Secondary | ButtonKind::Ghost => {
                ensure_contrast(tokens.accent.to_color32(), fill, tokens)
            }
        };
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            CornerRadius::same(PILL),
            Stroke::new(2.0, ring),
            StrokeKind::Inside,
        );
    }
    response
}

pub(crate) fn link_button(ui: &mut Ui, tokens: &ThemeTokens, text: &str, url: &str) -> bool {
    let bg = tokens.background.to_color32();
    let base = ensure_contrast(tokens.accent.to_color32(), bg, tokens);
    let shown_text = display_text(text);
    let shown_url = display_text(url);
    let response = ui.add(
        egui::Label::new(RichText::new(shown_text.as_ref()).size(14.5).underline().color(base))
            .sense(Sense::click()),
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.expand(2.0),
            CornerRadius::same(3),
            Stroke::new(1.5, tokens.accent.to_color32()),
            StrokeKind::Inside,
        );
    }
    response.widget_info(|| WidgetInfo::labeled(Role::Link, true, shown_text.as_ref()));
    response.hover_tip(shown_url.as_ref()).clicked()
}

/// A settings group: an optional heading above a bordered card. With [`pill`] and
/// [`toggle`] (the switch) these are the shared building blocks of the settings pages.
pub(crate) fn group<R>(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    title: Option<&str>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    if let Some(title) = title {
        section_heading(ui, tokens, title);
    }
    let inner = egui::Frame::new()
        .fill(tokens.surface_alt.to_color32())
        .shadow(crate::widgets::paint::soft_shadow(tokens.surface_alt.to_color32()))
        .stroke(crate::widgets::paint::edge(tokens))
        .corner_radius(CornerRadius::same(crate::theme::RADIUS_PANEL))
        .inner_margin(egui::Margin { left: 16, right: 16, top: 14, bottom: 8 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner;
    ui.add_space(8.0);
    inner
}

/// One choice in a row of pills. The selected pill carries the gradient and a check
/// mark, so the choice does not depend on colour.
pub(crate) fn pill(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    label: &str,
    selected: bool,
    enabled: bool,
) -> Response {
    let font = FontId::proportional(14.5);
    let ink = if !enabled {
        tokens.text_disabled.to_color32()
    } else if selected {
        tokens.on_accent().to_color32()
    } else {
        tokens.text.to_color32()
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, ink);
    let mark = if selected { 18.0 } else { 0.0 };
    let size = Vec2::new(galley.size().x + mark + 28.0, 32.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, selected, label));
    let hover = paint::transition(ui, response.id.with("hover"), enabled && response.hovered());
    if selected && enabled {
        let pressed = response.is_pointer_button_down_on();
        let stops = paint::primary_stops(tokens, hover, pressed);
        paint::gradient_rect(ui.painter(), rect, f32::from(PILL), stops);
    } else {
        let fill = if selected {
            tokens.surface_raised.to_color32()
        } else {
            // Unselected choices need a visible surface on a card, not the card's own fill.
            paint::mix(paint::FIELD_FILL, tokens.surface_raised.to_color32(), hover)
        };
        paint::control(ui.painter(), rect, f32::from(PILL), fill, tokens);
    }
    let left = rect.left() + 14.0;
    if selected {
        let check =
            Rect::from_center_size(Pos2::new(left + 6.0, rect.center().y), Vec2::splat(13.0));
        draw_icon(ui.painter(), check, Icon::Check, ink);
    }
    ui.painter().galley(
        Pos2::new(left + mark, rect.center().y - galley.size().y * 0.5),
        galley,
        ink,
    );
    if response.has_focus() {
        crate::widgets::style::paint_focus_ring_radius(ui.painter(), rect, PILL, tokens);
    }
    response
}

/// Accessible iOS-style switch (original: 62×32 pill, accent on, 28 px knob).
pub(crate) fn toggle(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    value: &mut bool,
    enabled: bool,
    label: &str,
) -> bool {
    toggle_impl(ui, tokens, value, enabled, label).0
}

fn toggle_impl(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    value: &mut bool,
    enabled: bool,
    label: &str,
) -> (bool, Response) {
    let size = Vec2::new(52.0, 28.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, *value, label));
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("toggle.{label}"),
        response.rect,
        response.has_focus()
    );
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("toggle.{label}.{}", if enabled { "enabled" } else { "disabled" }),
        response.rect,
        response.has_focus()
    );
    let response = response.hover_tip(label);
    let changed = enabled && activated(ui, &response);
    if changed {
        *value = !*value;
    }
    let hovered = enabled && response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let pressed = enabled && response.is_pointer_button_down_on();
    let slide = paint::transition(ui, response.id.with("on"), *value);
    let track_rect = Rect::from_center_size(rect.center(), Vec2::new(50.0, 24.0));
    let track = if *value {
        if enabled {
            let hover = if hovered { 1.0 } else { 0.0 };
            let stops = paint::primary_stops(tokens, hover, pressed);
            paint::gradient_rect(ui.painter(), track_rect, 12.0, stops);
            stops[0]
        } else {
            let fill = blend(tokens.fill_end.to_color32(), tokens.surface.to_color32(), 0.55);
            ui.painter().rect_filled(track_rect, CornerRadius::same(12), fill);
            fill
        }
    } else {
        let fill = if enabled && (hovered || pressed) {
            Color32::from_gray(0x36)
        } else {
            Color32::from_gray(0x2A)
        };
        ui.painter().rect_filled(track_rect, CornerRadius::same(12), fill);
        ui.painter().rect_stroke(
            track_rect,
            CornerRadius::same(12),
            paint::edge(tokens),
            StrokeKind::Inside,
        );
        fill
    };
    let knob_r = 9.5;
    let (off_x, on_x) = (track_rect.left() + 2.0 + knob_r, track_rect.right() - 2.0 - knob_r);
    let knob = Pos2::new(egui::lerp(off_x..=on_x, slide), track_rect.center().y);
    let knob_color = if !enabled {
        tokens.text_disabled.to_color32()
    } else if *value {
        tokens.on_accent().to_color32()
    } else {
        tokens.text_muted.to_color32()
    };
    ui.painter().circle_filled(knob, knob_r, knob_color);
    if *value {
        let mark = readable_on(track);
        let c = Pos2::new(track_rect.left() + 17.0, track_rect.center().y);
        ui.painter().add(Shape::line(
            vec![c + Vec2::new(-4.5, 0.0), c + Vec2::new(-1.0, 3.5), c + Vec2::new(5.0, -4.0)],
            Stroke::new(1.8, mark),
        ));
    }
    if response.has_focus() && enabled {
        let ring = if *value {
            readable_on(track)
        } else {
            ensure_contrast(tokens.accent.to_color32(), tokens.background.to_color32(), tokens)
        };
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            CornerRadius::same(6),
            Stroke::new(2.0, ring),
            StrokeKind::Inside,
        );
    }
    (changed, response)
}

/// Integer slider with a numeric label on the left, like the original settings range.
#[allow(clippy::too_many_arguments)]
pub(crate) fn int_slider(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    value: &mut i64,
    min: i64,
    max: i64,
    step: i64,
    label: &str,
    track_width: f32,
    enabled: bool,
) -> bool {
    let value_text = value.to_string();
    let (outer, _) = ui.allocate_exact_size(Vec2::new(track_width + 46.0, 26.0), Sense::hover());
    let value_color = if enabled {
        tokens.text.to_color32()
    } else {
        muted_on(tokens, tokens.background.to_color32())
    };
    ui.painter().text(
        Pos2::new(outer.left() + 30.0, outer.center().y),
        Align2::RIGHT_CENTER,
        &value_text,
        FontId::proportional(14.5),
        value_color,
    );
    let track_rect = Rect::from_min_max(
        Pos2::new(outer.left() + 38.0, outer.center().y - 13.0),
        Pos2::new(outer.right(), outer.center().y + 13.0),
    );
    let (response, _) = slider_impl(
        ui,
        tokens,
        track_rect,
        *value as f64,
        min as f64,
        max as f64,
        step as f64,
        label,
        enabled,
    );
    if let Some(new_value) = response {
        let rounded = new_value.round() as i64;
        if rounded != *value {
            *value = rounded.clamp(min, max);
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn float_slider(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    value: &mut f64,
    min: f64,
    max: f64,
    step: f64,
    label: &str,
    track_width: f32,
    enabled: bool,
) -> bool {
    float_slider_response(ui, tokens, value, min, max, step, label, track_width, enabled).0
}

/// Like [`float_slider`], also returning the interaction response so callers can
/// keep a drag preview stable (e.g. the miniplayer ignoring incoming progress while
/// the user drags the seek rail).
#[allow(clippy::too_many_arguments)]
pub(crate) fn float_slider_response(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    value: &mut f64,
    min: f64,
    max: f64,
    step: f64,
    label: &str,
    track_width: f32,
    enabled: bool,
) -> (bool, Response) {
    let (track_rect, _) = ui.allocate_exact_size(Vec2::new(track_width, 26.0), Sense::hover());
    let (new_value, response) =
        slider_impl(ui, tokens, track_rect, *value, min, max, step, label, enabled);
    if let Some(new_value) = new_value {
        let clamped = new_value.clamp(min, max);
        if (clamped - *value).abs() > f64::EPSILON {
            *value = clamped;
            return (true, response);
        }
    }
    (false, response)
}

/// A volume slider: drag (heard at once), arrows in key steps, the wheel, and
/// the value above the knob. Returns the new volume.
pub(crate) fn volume_slider(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    volume: u8,
    track_width: f32,
) -> Option<u8> {
    let mut value = f64::from(volume);
    let (changed, response) =
        float_slider_response(ui, tokens, &mut value, 0.0, 100.0, 1.0, "Volume", track_width, true);
    // Asked outside `input`: both take the context's lock.
    let focused = response.has_focus();
    let key = ui.input(|input| {
        let pressed = |a, b| input.key_pressed(a) || input.key_pressed(b);
        if !focused {
            None
        } else if pressed(egui::Key::ArrowRight, egui::Key::ArrowUp) {
            Some(volume.saturating_add(VOLUME_KEY_STEP).min(100))
        } else if pressed(egui::Key::ArrowLeft, egui::Key::ArrowDown) {
            Some(volume.saturating_sub(VOLUME_KEY_STEP))
        } else {
            None
        }
    });
    let new = key
        .or_else(|| changed.then(|| value.round().clamp(0.0, 100.0) as u8))
        .or_else(|| volume::wheel(ui, response.rect, volume))
        .filter(|new| *new != volume);
    let shown = new.unwrap_or(volume);
    volume::value_hint(ui, response.rect, shown, response.dragged(), tokens);
    new
}

#[allow(clippy::too_many_arguments)]
fn slider_impl(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    area: Rect,
    value: f64,
    min: f64,
    max: f64,
    step: f64,
    label: &str,
    enabled: bool,
) -> (Option<f64>, Response) {
    let response = ui.interact(
        area,
        ui.scope_id().with(("slider", label)),
        if enabled { Sense::click_and_drag() } else { Sense::hover() },
    );
    let range = (max - min).max(f64::EPSILON);
    let mut new_value = None;
    if enabled {
        if response.clicked() || response.dragged() {
            if let Some(pos) = response.interact_pointer_pos() {
                let new_frac = ((pos.x - area.left()) / area.width()).clamp(0.0, 1.0) as f64;
                new_value = Some(snap(min + new_frac * range, min, max, step));
            }
        } else if response.has_focus() {
            let mut delta = 0.0;
            ui.input(|i| {
                if i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowUp) {
                    delta += step;
                }
                if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowDown) {
                    delta -= step;
                }
                if i.key_pressed(egui::Key::Home) {
                    delta = min - value;
                }
                if i.key_pressed(egui::Key::End) {
                    delta = max - value;
                }
            });
            if delta != 0.0 {
                new_value = Some(snap(value + delta, min, max, step));
            }
        }
        if response.clicked() || response.dragged() || response.has_focus() {
            response.request_focus();
        }
    }
    let shown = new_value.unwrap_or(value);
    response.widget_info(|| WidgetInfo::slider(enabled, shown, label));
    let frac = ((shown - min) / range).clamp(0.0, 1.0) as f32;
    let track = Rect::from_min_max(
        Pos2::new(area.left(), area.center().y - 3.0),
        Pos2::new(area.right(), area.center().y + 3.0),
    );
    ui.painter().rect_filled(track, CornerRadius::same(3), tokens.surface_raised.to_color32());
    let filled = Rect::from_min_max(
        track.min,
        Pos2::new(track.left() + track.width() * frac, track.bottom()),
    );
    let thumb = Pos2::new(track.left() + track.width() * frac, area.center().y);
    if enabled {
        let stops = paint::accent_stops(tokens);
        paint::gradient_rect(ui.painter(), filled, 3.0, stops);
        paint::gradient_circle(ui.painter(), thumb, 8.0, stops);
        ui.painter().circle_filled(thumb, 3.5, tokens.text.to_color32());
    } else {
        let flat = tokens.border_strong.to_color32();
        ui.painter().rect_filled(filled, CornerRadius::same(3), flat);
        ui.painter().circle_filled(thumb, 7.0, flat);
    }
    if response.has_focus() && enabled {
        ui.painter().circle_stroke(thumb, 10.0, Stroke::new(1.5, tokens.text.to_color32()));
    }
    let changed = new_value.filter(|new| (new - value).abs() > f64::EPSILON);
    (changed, response)
}

fn snap(value: f64, min: f64, max: f64, step: f64) -> f64 {
    if step <= 0.0 {
        return value.clamp(min, max);
    }
    let snapped = ((value - min) / step).round() * step + min;
    snapped.clamp(min, max)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn select_i64(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    id_source: &str,
    value: i64,
    options: &[(&str, i64)],
    label: &str,
    width: f32,
    enabled: bool,
) -> Option<i64> {
    let selected =
        options.iter().find(|(_, v)| *v == value).map(|(name, _)| *name).unwrap_or("Unknown");
    let mut chosen = None;
    let ink = if enabled { tokens.text.to_color32() } else { muted_on(tokens, paint::FIELD_FILL) };
    let response = ui
        .scope(|ui| {
            let style = ui.style_mut();
            let field = paint::FIELD_FILL;
            let raised = tokens.surface_raised.to_color32();
            let edge = paint::edge(tokens);
            let corner = CornerRadius::same(paint::RADIUS_FIELD);
            for widget in [
                &mut style.visuals.widgets.inactive,
                &mut style.visuals.widgets.hovered,
                &mut style.visuals.widgets.active,
                &mut style.visuals.widgets.open,
            ] {
                widget.corner_radius = corner;
            }
            style.visuals.widgets.inactive.bg_fill = field;
            style.visuals.widgets.inactive.weak_bg_fill = field;
            style.visuals.widgets.inactive.bg_stroke = edge;
            style.visuals.widgets.hovered.bg_fill = raised;
            style.visuals.widgets.hovered.weak_bg_fill = raised;
            style.visuals.widgets.hovered.bg_stroke = edge;
            style.visuals.widgets.active.bg_fill = raised;
            style.visuals.widgets.active.weak_bg_fill = raised;
            style.visuals.widgets.active.bg_stroke = edge;
            style.visuals.widgets.open.bg_fill = field;
            style.visuals.widgets.open.weak_bg_fill = field;
            style.visuals.widgets.open.bg_stroke = edge;
            ui.add_enabled_ui(enabled, |ui| {
                egui::ComboBox::from_id_salt(id_source)
                    .height(32.0)
                    .selected_text(RichText::new(selected).size(14.5).color(ink))
                    .width(width)
                    .show_ui(ui, |ui| {
                        for (name, option_value) in options {
                            if ui
                                .selectable_value(
                                    &mut Some(*option_value),
                                    Some(*option_value),
                                    *name,
                                )
                                .changed()
                            {
                                chosen = Some(*option_value);
                            }
                        }
                    })
                    .response
            })
            .inner
        })
        .inner;
    if enabled && response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.shrink(1.0),
            CornerRadius::same(paint::RADIUS_FIELD),
            crate::widgets::style::focus_stroke(tokens),
            StrokeKind::Inside,
        );
    }
    response.widget_info(|| WidgetInfo::labeled(Role::ComboBox, enabled, label));
    chosen.filter(|v| *v != value)
}

pub(crate) fn badge(ui: &mut Ui, tokens: &ThemeTokens, text: &str, color: Color32) {
    let fill = blend(tokens.surface_alt.to_color32(), color, 0.22);
    let ink = ensure_contrast(color, fill, tokens);
    let font = FontId::proportional(13.0);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, ink);
    let size = Vec2::new(galley.size().x + 16.0, galley.size().y + 4.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(10), fill);
    ui.painter().galley(
        Pos2::new(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0),
        galley,
        ink,
    );
}

const BADGE_TEXT: f32 = 12.0;
const BADGE_HEIGHT: f32 = 22.0;

fn badge_galley(ui: &Ui, text: &str, ink: Color32) -> std::sync::Arc<egui::Galley> {
    let weight = crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold);
    ui.painter().layout_no_wrap(text.to_owned(), FontId::new(BADGE_TEXT, weight), ink)
}

/// The width [`premium_badge`] takes: the word alone, with no pill around it.
pub(crate) fn premium_badge_width(ui: &Ui) -> f32 {
    badge_galley(ui, "Premium", Color32::WHITE).size().x.ceil()
}

/// The Premium badge: plain bold white "Premium", with no pill, fill or
/// outline. It never moves.
pub(crate) fn premium_badge(ui: &mut Ui, tokens: &ThemeTokens) {
    let ink = tokens.premium_ink.to_color32();
    let width = premium_badge_width(ui);
    let galley = badge_galley(ui, "Premium", ink);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, BADGE_HEIGHT), Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, "Premium"));
    let at = rect.center() - galley.size() * 0.5;
    ui.painter().galley(at, galley, ink);
}

pub(crate) fn section_heading(ui: &mut Ui, tokens: &ThemeTokens, text: &str) {
    ui.label(
        RichText::new(text)
            .size(13.0)
            .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::SemiBold))
            .color(muted_on(tokens, tokens.background.to_color32())),
    );
}

pub(crate) fn divider(ui: &mut Ui, tokens: &ThemeTokens) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, tokens.border.to_color32());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TitleBarEvent {
    None,
    Close,
    DragStarted,
    DoubleClicked,
}

pub(crate) struct TitleBarOptions<'a> {
    pub title: &'a str,
    pub icon: Option<Icon>,
    pub show_close: bool,
    pub drag: bool,
}

pub(crate) fn window_title_bar(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    options: TitleBarOptions<'_>,
) -> TitleBarEvent {
    let width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, TITLE_BAR_HEIGHT), Sense::click_and_drag());
    let fill = crate::widgets::paint::chrome_fill(tokens);
    ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
    let border = Rect::from_min_max(Pos2::new(rect.left(), rect.bottom() - 1.0), rect.max);
    ui.painter().rect_filled(border, CornerRadius::ZERO, tokens.border.to_color32());
    let mut event = TitleBarEvent::None;
    if options.drag {
        if response.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            event = TitleBarEvent::DragStarted;
        }
        if response.double_clicked() {
            event = TitleBarEvent::DoubleClicked;
        }
    }
    let inner = rect.shrink2(Vec2::new(10.0, 0.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 8.0;
    if let Some(icon) = options.icon {
        let (icon_rect, _) = child.allocate_exact_size(Vec2::new(18.0, 18.0), Sense::hover());
        draw_icon(child.painter(), icon_rect, icon, tokens.text.to_color32());
    }
    if !options.title.is_empty() {
        child.label(
            RichText::new(options.title)
                .font(crate::widgets::fonts::titlebar_font(15.0))
                .color(tokens.text.to_color32()),
        );
    }
    if options.show_close {
        child.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let close = icon_button(
                ui,
                tokens,
                Icon::Close,
                "Close",
                Vec2::new(34.0, TITLE_BAR_HEIGHT),
                true,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("window.{}.close", options.title),
                close.rect,
                close.has_focus()
            );
            if close.clicked() {
                event = TitleBarEvent::Close;
            }
        });
    }
    event
}

/// Formats an offset in the miniplayer/player bar as `m:ss` / `h:mm:ss`.
pub(crate) fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

pub(crate) fn draw_spinner(ui: &mut Ui, tokens: &ThemeTokens, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    draw_icon(ui.painter(), rect, Icon::Spinner, tokens.text.to_color32());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_text_pairs_meet_four_point_five_contrast() {
        let tokens = ThemeTokens::dark();
        for bg in [tokens.background, tokens.surface, tokens.surface_alt] {
            let bg = bg.to_color32();
            assert!(contrast_ratio(tokens.text.to_color32(), bg) >= 4.5);
            assert!(contrast_ratio(muted_on(&tokens, bg), bg) >= 4.5);
            assert!(contrast_ratio(danger_on(&tokens, bg), bg) >= 4.5);
            assert!(contrast_ratio(success_on(&tokens, bg), bg) >= 4.5);
            assert!(contrast_ratio(warning_on(&tokens, bg), bg) >= 4.5);
        }
        let accent_bg = tokens.accent.to_color32();
        let ink = readable_on(accent_bg);
        assert!(contrast_ratio(ink, accent_bg) >= 4.5, "ink {ink:?} on {accent_bg:?}");
        assert!(contrast_ratio(ink, accent_bg) >= 4.5);
        // Text on top of the selection-tinted surface also meets the target.
        let sel = blend(tokens.surface.to_color32(), accent_bg, 0.2);
        assert!(contrast_ratio(tokens.text.to_color32(), sel) >= 4.5);
    }

    #[test]
    fn settings_controls_stay_legible_on_cards() {
        for tokens in [ThemeTokens::dark(), ThemeTokens::dark().with_high_contrast(true)] {
            let card = tokens.surface_alt.to_color32();
            let field = paint::FIELD_FILL;
            assert_ne!(field, card, "settings fields must be visible on the card");
            assert!(contrast_ratio(tokens.text.to_color32(), field) >= 4.5);
            assert!(contrast_ratio(muted_on(&tokens, field), field) >= 4.5);
            let selected = tokens.fill_end.to_color32();
            assert!(contrast_ratio(tokens.on_accent().to_color32(), selected) >= 4.5);
            let bg = tokens.background.to_color32();
            assert!(contrast_ratio(danger_on(&tokens, bg), bg) >= 4.5);
            assert!(contrast_ratio(warning_on(&tokens, bg), bg) >= 4.5);
        }
    }

    #[test]
    fn dragging_a_slider_reports_the_pointer_value_immediately() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(260.0, 80.0));
        let slider_rect =
            egui::Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(200.0, 26.0));
        let mut value = 20.0_f64;
        let mut changed_any = false;
        for frame in 0..3 {
            let mut events = Vec::new();
            if frame == 1 {
                events.push(egui::Event::PointerMoved(egui::pos2(60.0, 23.0)));
                events.push(egui::Event::PointerButton {
                    pos: egui::pos2(60.0, 23.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                });
            } else if frame == 2 {
                events.push(egui::Event::PointerMoved(egui::pos2(160.0, 23.0)));
            }
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(frame as f64),
                events,
                ..Default::default()
            };
            let mut changed = false;
            let mut out = ctx.run_ui(input, |ui| {
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(slider_rect)
                        .layout(egui::Layout::top_down(egui::Align::LEFT)),
                );
                let (c, _) = float_slider_response(
                    &mut child, &tokens, &mut value, 0.0, 100.0, 1.0, "Seek", 200.0, true,
                );
                changed = c;
            });
            out.textures_delta.clear();
            changed_any |= changed;
        }
        assert!(changed_any);
        assert!((value - 75.0).abs() <= 2.0, "expected ~75, got {value}");
    }

    #[test]
    fn durations_format_like_the_original() {
        assert_eq!(format_duration(0.0), "0:00");
        assert_eq!(format_duration(59.6), "1:00");
        assert_eq!(format_duration(60.0), "1:00");
        assert_eq!(format_duration(3661.0), "1:01:01");
    }
}
