//! Shared theme-aware controls: icon buttons, text buttons, chips and inputs.
//!
//! All custom-painted controls expose AccessKit names via `WidgetInfo`, paint a
//! visible 2 px focus ring when keyboard focused, and activate on Enter/Space.

use egui::{
    Align, Color32, CornerRadius, FontId, Key, Layout, Response, RichText, Sense, Stroke,
    StrokeKind, TextEdit, Ui, Vec2, WidgetInfo, accesskit::Role, vec2,
};

use crate::theme::ThemeTokens;
use crate::widgets::bidi::display_text;
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::paint;
use crate::widgets::style::{
    accent_text, accessible_fg, blend, focus_stroke, muted_text, on_fill, selection_fill,
    text_color,
};

/// `on_hover_text` for the widget under the pointer only.
///
/// egui's own runs for every widget that has a tip, and for half a second after
/// a scroll each of them asks for another frame before looking at the pointer.
pub trait HoverTip {
    /// Show `text` as a tooltip only when this widget is pointed at.
    fn hover_tip(self, text: impl Into<egui::WidgetText>) -> Self;
}

impl HoverTip for egui::Response {
    fn hover_tip(self, text: impl Into<egui::WidgetText>) -> Self {
        // A screen reader takes the tip as the widget's description.
        let read = self.ctx.has_accesskit_node(self.id);
        let pointed = (self.contains_pointer()
            || self.container_contains_pointer()
            || self.is_tooltip_open())
            && !self.ctx.input(|input| input.is_scrolling());
        if read || pointed { self.on_hover_text(text) } else { self }
    }
}

/// Visual emphasis of a text button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// Filled accent call-to-action ("Play all").
    Primary,
    /// Surface button with border ("Shuffle", "Save").
    Secondary,
    /// Text-only low-emphasis button.
    Ghost,
    /// Destructive action (delete/remove/sign out).
    Danger,
}

/// Response wrapper that also reports keyboard activation (Enter/Space).
#[derive(Debug, Clone)]
pub struct ControlResponse {
    /// The egui response for hover/focus/rect checks.
    pub response: Response,
    activated: bool,
}

impl ControlResponse {
    pub(crate) fn new(response: Response, activated: bool) -> Self {
        Self { response, activated }
    }

    /// True when clicked by pointer or activated by keyboard while focused.
    pub fn clicked(&self) -> bool {
        self.activated
    }

    /// True when the widget has keyboard focus.
    pub fn has_focus(&self) -> bool {
        self.response.has_focus()
    }

    /// The allocated rectangle.
    pub fn rect(&self) -> egui::Rect {
        self.response.rect
    }

    /// Appends an extra hover tooltip (used to explain disabled write actions).
    pub fn with_hover_hint(self, hint: Option<&str>) -> Self {
        let Self { response, activated } = self;
        let response = match hint {
            Some(hint) if !hint.is_empty() => response.hover_tip(hint),
            _ => response,
        };
        Self { response, activated }
    }
}

fn keyboard_activated(ui: &Ui, response: &Response) -> bool {
    response.has_focus()
        && ui.input(|input| input.key_pressed(Key::Enter) || input.key_pressed(Key::Space))
}

/// Paints a theme-aware icon button and returns its activation response.
pub fn icon_button(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    icon: Icon,
    label: &str,
    selected: bool,
    enabled: bool,
    size: f32,
) -> ControlResponse {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let id = ui.scope_id().with(("icon-button", label));
    icon_button_at(ui, rect, id, tokens, icon, label, selected, enabled)
}

/// Paints an icon button into an explicit rectangle with a caller-supplied id.
#[allow(clippy::too_many_arguments)]
pub fn icon_button_at(
    ui: &mut Ui,
    rect: egui::Rect,
    id: egui::Id,
    tokens: &ThemeTokens,
    icon: Icon,
    label: &str,
    selected: bool,
    enabled: bool,
) -> ControlResponse {
    let size = rect.width().min(rect.height());
    let response = ui.interact(rect, id, Sense::click());
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let bg = tokens.surface.to_color32();
    // A filled heart already reads as "liked" by its shape; a marker on every
    // liked row of a list would only add noise.
    let marked = selected && icon != Icon::HeartFilled;
    let painter = ui.painter().clone();
    let radius = CornerRadius::same((size * 0.5).min(18.0) as u8);
    let icon_color = if !enabled {
        muted_text(tokens, bg).gamma_multiply(0.55)
    } else if selected {
        accent_text(tokens, bg)
    } else if pressed {
        Color32::from_gray(0xC0)
    } else if hovered {
        Color32::WHITE
    } else {
        text_color(tokens, bg)
    };
    let beat = if matches!(icon, Icon::Heart | Icon::HeartFilled) {
        let t = crate::widgets::motion::changed(ui.ctx(), id.with("beat"), selected, 0.25);
        (t * std::f32::consts::PI).sin().max(0.0) * 0.25
    } else {
        0.0
    };
    let icon_rect =
        egui::Rect::from_center_size(rect.center(), Vec2::splat(size * 0.56 * (1.0 + beat)));
    paint_icon(&painter, icon_rect, icon, icon_color);
    if marked && enabled {
        // A shape as well as a colour marks the active state.
        let dot = egui::Rect::from_center_size(
            egui::pos2(rect.center().x, rect.bottom() - 2.5),
            vec2(10.0, 3.0),
        );
        paint::gradient_rect(&painter, dot, 1.5, paint::accent_stops(tokens));
    }
    if focused {
        crate::widgets::style::paint_focus_ring_radius(&painter, rect, radius.nw, tokens);
    }
    let response = if enabled { response.hover_tip(label) } else { response };
    response
        .widget_info(|| WidgetInfo::selected(Role::Button, enabled, selected, label.to_owned()));
    ControlResponse {
        activated: enabled && (response.clicked() || keyboard_activated(ui, &response)),
        response,
    }
}

/// Paints a themed text button with optional leading icon.
#[allow(clippy::too_many_arguments)]
pub fn button(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    text: &str,
    icon: Option<Icon>,
    kind: ButtonKind,
    selected: bool,
    enabled: bool,
    min_width: f32,
) -> ControlResponse {
    let font_id = FontId::proportional(14.5);
    let shown_text = display_text(text);
    let measure = ui.painter().layout_no_wrap(
        shown_text.as_ref().to_owned(),
        font_id.clone(),
        Color32::WHITE,
    );
    let icon_w = if icon.is_some() { 20.0 } else { 0.0 };
    let width = (measure.size().x + icon_w + 28.0).max(min_width);
    let height = 36.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let radio = CornerRadius::same(paint::RADIUS_FIELD);
    let hover = paint::transition(ui, response.id.with("hover"), hovered);

    let (fill, stroke_color, label_color) = match kind {
        ButtonKind::Primary => {
            let (fill, label) = if enabled {
                (Color32::TRANSPARENT, tokens.on_accent().to_color32())
            } else {
                let fill = tokens.surface_alt.to_color32();
                (fill, muted_text(tokens, fill))
            };
            (fill, Color32::TRANSPARENT, label)
        }
        ButtonKind::Secondary => {
            let fill = if !enabled {
                blend(paint::FIELD_FILL, tokens.surface.to_color32(), 0.5)
            } else if pressed {
                tokens.surface_alt.to_color32()
            } else {
                paint::mix(paint::FIELD_FILL, tokens.surface_raised.to_color32(), hover)
            };
            let border =
                if selected { tokens.text.to_color32() } else { tokens.border_strong.to_color32() };
            let label = if enabled {
                text_color(tokens, fill)
            } else {
                muted_text(tokens, fill).gamma_multiply(0.65)
            };
            (fill, border, label)
        }
        ButtonKind::Ghost => {
            let fill = if pressed {
                tokens.surface_alt.to_color32()
            } else if hovered {
                blend(tokens.surface_alt.to_color32(), tokens.surface.to_color32(), 0.4)
            } else {
                Color32::TRANSPARENT
            };
            let base =
                if fill == Color32::TRANSPARENT { tokens.surface.to_color32() } else { fill };
            let label = if enabled {
                text_color(tokens, base)
            } else {
                muted_text(tokens, base).gamma_multiply(0.6)
            };
            (fill, Color32::TRANSPARENT, label)
        }
        ButtonKind::Danger => {
            let danger = tokens.danger.to_color32();
            let fill = if pressed {
                blend(danger, Color32::BLACK, 0.18)
            } else if hovered {
                blend(danger, tokens.surface.to_color32(), 0.16)
            } else {
                blend(danger, tokens.surface.to_color32(), 0.10)
            };
            let label = crate::widgets::style::danger_text(tokens, fill);
            (fill, danger, label)
        }
    };

    let galley = ui.painter().layout_no_wrap(shown_text.as_ref().to_owned(), font_id, label_color);
    let painter = ui.painter().clone();
    if kind == ButtonKind::Primary && enabled {
        let stops = paint::primary_stops(tokens, hover, pressed);
        paint::gradient_rect(&painter, rect, f32::from(paint::RADIUS_FIELD), stops);
    }
    if fill != Color32::TRANSPARENT {
        paint::control(&painter, rect, f32::from(paint::RADIUS_FIELD), fill, tokens);
    }
    if focused {
        let line = Stroke::new(1.5, stroke_color);
        painter.rect_stroke(rect, radio, line, StrokeKind::Inside);
    }
    let content_w = galley.size().x + icon_w;
    let start_x = rect.center().x - content_w * 0.5;
    if let Some(icon) = icon {
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(start_x + 8.0, rect.center().y),
            Vec2::splat(17.0),
        );
        paint_icon(&painter, icon_rect, icon, label_color);
    }
    let text_pos = egui::pos2(start_x + icon_w, rect.center().y - galley.size().y * 0.5);
    painter.galley(text_pos, galley, label_color);
    if focused {
        crate::widgets::style::paint_focus_ring_radius(&painter, rect, radio.nw, tokens);
    }
    let response = if enabled { response.hover_tip(shown_text.as_ref()) } else { response };
    response.widget_info(|| WidgetInfo::selected(Role::Button, enabled, selected, text.to_owned()));
    ControlResponse {
        activated: enabled && (response.clicked() || keyboard_activated(ui, &response)),
        response,
    }
}

/// A compact selectable filter chip.
pub fn chip_button(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    label: &str,
    selected: bool,
    enabled: bool,
) -> ControlResponse {
    let font_id = FontId::proportional(14.0);
    let shown_label = display_text(label);
    let galley = ui.painter().layout_no_wrap(
        shown_label.as_ref().to_owned(),
        font_id.clone(),
        Color32::WHITE,
    );
    let width = galley.size().x + 26.0;
    let height = 30.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let mut fill = if selected {
        tokens.fill_start.to_color32()
    } else if hovered {
        tokens.surface_raised.to_color32()
    } else {
        tokens.surface_alt.to_color32().gamma_multiply(0.8)
    };
    if pressed {
        fill = blend(tokens.accent.to_color32(), fill, 0.18);
    }
    let color = if !enabled {
        muted_text(tokens, fill).gamma_multiply(0.55)
    } else if selected {
        tokens.on_accent().to_color32()
    } else {
        text_color(tokens, fill)
    };
    let painter = ui.painter().clone();
    paint::control(&painter, rect, f32::from(paint::RADIUS_FIELD), fill, tokens);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, shown_label.as_ref(), font_id, color);
    if focused {
        crate::widgets::style::paint_focus_ring_radius(&painter, rect, paint::RADIUS_FIELD, tokens);
    }
    response
        .widget_info(|| WidgetInfo::selected(Role::Button, enabled, selected, label.to_owned()));
    ControlResponse {
        activated: enabled && (response.clicked() || keyboard_activated(ui, &response)),
        response,
    }
}

/// A non-interactive badge (EXPLICIT, AD, count, etc.).
pub fn badge(ui: &mut Ui, tokens: &ThemeTokens, text: &str, tone: Option<Color32>) -> Response {
    let bg = tokens.surface_alt.to_color32();
    let fg = tone.map(|color| accessible_fg(color, bg)).unwrap_or_else(|| muted_text(tokens, bg));
    egui::Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .size(13.0)
                    .family(crate::widgets::fonts::face(
                        ui.ctx(),
                        crate::widgets::fonts::Weight::SemiBold,
                    ))
                    .color(fg),
            );
        })
        .response
}

/// A filled alert badge (e.g. AD) readable on any background.
pub fn alert_badge(ui: &mut Ui, tokens: &ThemeTokens, text: &str, color: Color32) -> Response {
    let fg = on_fill(color, tokens);
    egui::Frame::new()
        .fill(color)
        .corner_radius(CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .size(13.0)
                    .family(crate::widgets::fonts::face(
                        ui.ctx(),
                        crate::widgets::fonts::Weight::SemiBold,
                    ))
                    .color(fg),
            );
        })
        .response
}

/// A section heading with optional muted subtitle.
pub fn section_heading(ui: &mut Ui, tokens: &ThemeTokens, title: &str, subtitle: Option<&str>) {
    let bg = tokens.background.to_color32();
    ui.label(
        RichText::new(display_text(title).as_ref())
            .size(21.0)
            .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
            .color(text_color(tokens, bg)),
    );
    if let Some(subtitle) = subtitle {
        ui.label(
            RichText::new(display_text(subtitle).as_ref()).size(13.5).color(muted_text(tokens, bg)),
        );
    }
}

/// A section heading that also senses clicks across its row, for a shelf menu.
pub fn section_heading_response(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    title: &str,
    subtitle: Option<&str>,
) -> Response {
    let heading = ui.scope(|ui| section_heading(ui, tokens, title, subtitle)).response;
    let rect = egui::Rect::from_min_size(
        heading.rect.min,
        vec2(ui.available_width().max(heading.rect.width()), heading.rect.height()),
    );
    let response =
        ui.interact(rect, ui.scope_id().with(("section-heading-menu", title)), Sense::click());
    response.widget_info(|| {
        WidgetInfo::labeled(Role::Button, true, format!("More options for {title}"))
    });
    response
}

/// A single-line search input with a leading magnifier and themed surround.
pub fn search_field(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    id: egui::Id,
    text: &mut String,
    hint: &str,
    width: f32,
) -> Response {
    search_field_labeled(ui, tokens, id, text, hint, "Search YouTube Music", width)
}

/// A search input with an explicit AccessKit name (used for in-dialog filters).
pub fn search_field_labeled(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    id: egui::Id,
    text: &mut String,
    hint: &str,
    accessible_label: &str,
    width: f32,
) -> Response {
    let field_bg = paint::FIELD_FILL;
    let frame = egui::Frame::new()
        .fill(field_bg)
        .shadow(paint::soft_shadow(field_bg))
        .stroke(crate::widgets::paint::edge(tokens))
        .corner_radius(CornerRadius::same(paint::RADIUS_FIELD))
        .inner_margin(egui::Margin::symmetric(10, 7));
    let output = frame.show(ui, |ui| {
        // A fixed height: `horizontal_centered` would take all the height there is.
        let row = vec2(ui.available_width(), 18.0);
        ui.allocate_ui_with_layout(row, egui::Layout::left_to_right(egui::Align::Center), |ui| {
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
            paint_icon(ui.painter(), icon_rect, Icon::Search, muted_text(tokens, field_bg));
            let edit = TextEdit::singleline(text)
                .id(id)
                .hint_text(RichText::new(hint).color(muted_text(tokens, field_bg)))
                .frame(egui::Frame::NONE)
                .desired_width((width - 52.0).max(80.0))
                .text_color(text_color(tokens, field_bg));
            let edit_response = ui.add(edit);
            let label = accessible_label.to_owned();
            edit_response
                .widget_info(|| WidgetInfo::labeled(Role::SearchInput, true, label.clone()));
            edit_response
        })
        .inner
    });
    let frame_rect = output.response.rect;
    let response = output.inner;
    if response.has_focus() {
        ui.painter().rect_stroke(
            frame_rect.expand(1.0),
            CornerRadius::same(paint::RADIUS_FIELD + 1),
            focus_stroke(tokens),
            StrokeKind::Outside,
        );
    }
    response
}

/// Height of [`pill_field`].
pub(crate) const PILL_HEIGHT: f32 = 36.0;

/// The one search pill, used by the top bar and the sidebar filter: icon and
/// text share the centre line of `rect`. `trailing` points at the right are
/// left free for a hint or a clear button.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pill_field(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    rect: egui::Rect,
    id: egui::Id,
    text: &mut String,
    hint: &str,
    accessible_label: &str,
    trailing: f32,
) -> Response {
    let had_focus = ui.memory(|memory| memory.has_focus(id));
    // The padding focuses the field too; it is not a Tab stop.
    if ui.interact(rect, id.with("pill"), Sense::CLICK).clicked() {
        ui.memory_mut(|memory| memory.request_focus(id));
    }
    let fill = paint::FIELD_FILL;
    paint::control(ui.painter(), rect, f32::from(paint::RADIUS_FIELD), fill, tokens);
    if had_focus {
        let corner = CornerRadius::same(paint::RADIUS_FIELD);
        let line = Stroke::new(1.5, tokens.accent.to_color32());
        ui.painter().rect_stroke(rect, corner, line, StrokeKind::Inside);
    }
    let muted = muted_text(tokens, fill);
    paint_icon(
        ui.painter(),
        egui::Rect::from_center_size(
            egui::pos2(rect.left() + 20.0, rect.center().y),
            Vec2::splat(18.0),
        ),
        Icon::Search,
        muted,
    );
    // A box exactly one text row high, centred, shares the icon's centre.
    let font = FontId::proportional(15.0);
    let line = ui.ctx().fonts_mut(|fonts| fonts.row_height(&font));
    let width = (rect.width() - 36.0 - trailing).max(0.0);
    let at = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 36.0, rect.center().y - line * 0.5),
        vec2(width, line),
    );
    // `place`, not `put`: `put` would move the cursor up into the pill.
    let response = ui.place(
        at,
        TextEdit::singleline(text)
            .id(id)
            .font(font)
            .margin(egui::Margin::ZERO)
            .hint_text(RichText::new(hint).size(15.0).color(muted))
            .desired_width(width)
            .frame(egui::Frame::NONE)
            .text_color(text_color(tokens, fill)),
    );
    response.widget_info(|| WidgetInfo {
        label: Some(accessible_label.to_owned()),
        ..WidgetInfo::text_edit(true, "", text.clone(), hint)
    });
    response
}

/// Draws a visible focus outline around `rect` when `response` has keyboard focus.
pub fn focus_outline(ui: &Ui, tokens: &ThemeTokens, response: &Response, radius: u8) {
    if response.has_focus() {
        let painter = ui.painter().clone();
        painter.rect_stroke(
            response.rect.expand(1.5),
            CornerRadius::same(radius + 1),
            focus_stroke(tokens),
            StrokeKind::Outside,
        );
    }
}

/// A simple horizontal divider with theme colour.
pub fn divider(ui: &mut Ui, tokens: &ThemeTokens) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    ui.painter().rect_filled(
        rect,
        CornerRadius::ZERO,
        tokens.border.to_color32().gamma_multiply(0.75),
    );
}

pub(crate) fn fit_text(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    max_width: f32,
) -> String {
    if max_width <= 0.0 {
        return String::new();
    }
    if painter.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE).size().x <= max_width {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let mut candidate: String = chars.iter().copied().collect();
        candidate.push('…');
        if painter.layout_no_wrap(candidate.clone(), font.clone(), Color32::WHITE).size().x
            <= max_width
        {
            return candidate;
        }
    }
    "…".to_owned()
}

/// Vertical spacing shared by all menus so rows stay compact.
pub const MENU_ITEM_SPACING: f32 = 2.0;

/// Applies the shared compact menu spacing to a menu container.
pub fn compact_menu(ui: &mut Ui) {
    ui.spacing_mut().item_spacing.y = MENU_ITEM_SPACING;
}

/// Two-line selectable list entry used in menus.
pub fn menu_entry(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    icon: Option<Icon>,
    title: &str,
    detail: Option<&str>,
    danger: bool,
) -> ControlResponse {
    menu_entry_state(ui, tokens, icon, title, detail, danger, true, None)
}

/// A menu row that can be disabled with an explanatory hover tooltip.
#[allow(clippy::too_many_arguments)]
pub fn menu_entry_state(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    icon: Option<Icon>,
    title: &str,
    detail: Option<&str>,
    danger: bool,
    enabled: bool,
    disabled_reason: Option<&str>,
) -> ControlResponse {
    let bg = tokens.surface.to_color32();
    let width = ui.available_width().max(180.0);
    let height = if detail.is_some() { 44.0 } else { 36.0 };
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), sense);
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let focused = enabled && response.has_focus();
    let fill = if pressed {
        selection_fill(tokens, tokens.surface_alt.to_color32())
    } else if focused && !hovered {
        selection_fill(tokens, bg)
    } else {
        Color32::TRANSPARENT
    };
    let painter = ui.painter().clone();
    if fill != Color32::TRANSPARENT {
        painter.rect_filled(rect, CornerRadius::same(6), fill);
    } else {
        let hover = paint::transition(ui, response.id.with("hover"), hovered);
        paint::hover_fill(&painter, rect, 6.0, tokens, hover);
    }
    let text_bg = if fill == Color32::TRANSPARENT { bg } else { fill };
    let title_color = if !enabled {
        muted_text(tokens, text_bg).gamma_multiply(0.55)
    } else if danger {
        crate::widgets::style::danger_text(tokens, text_bg)
    } else if hovered {
        Color32::WHITE
    } else {
        text_color(tokens, text_bg)
    };
    let mut text_left = rect.left() + 10.0;
    if let Some(icon) = icon {
        let icon_rect = egui::Rect::from_min_size(
            egui::pos2(text_left, rect.center().y - 9.0),
            Vec2::splat(18.0),
        );
        paint_icon(&painter, icon_rect, icon, title_color);
        text_left += 26.0;
    }
    let max_text_width = (rect.right() - 10.0 - text_left).max(20.0);
    let title_font = FontId::proportional(14.5);
    let shown_title = display_text(title);
    let title_text = fit_text(&painter, shown_title.as_ref(), title_font.clone(), max_text_width);
    let mut truncated = title_text != shown_title.as_ref();
    let shown_detail = detail.map(display_text);
    if let Some(detail_text_src) = shown_detail.as_deref() {
        painter.text(
            egui::pos2(text_left, rect.top() + 5.0),
            egui::Align2::LEFT_TOP,
            title_text,
            title_font,
            title_color,
        );
        let detail_font = FontId::proportional(13.0);
        let detail_text = fit_text(&painter, detail_text_src, detail_font.clone(), max_text_width);
        truncated |= detail_text != detail_text_src;
        painter.text(
            egui::pos2(text_left, rect.top() + 22.0),
            egui::Align2::LEFT_TOP,
            detail_text,
            detail_font,
            muted_text(tokens, text_bg),
        );
    } else {
        painter.text(
            egui::pos2(text_left, rect.center().y),
            egui::Align2::LEFT_CENTER,
            title_text,
            title_font,
            title_color,
        );
    }
    if focused {
        crate::widgets::style::paint_focus_ring(&painter, rect, tokens);
    }
    let accessible = match detail {
        Some(detail) => format!("{title} — {detail}"),
        None => title.to_owned(),
    };
    let shown_accessible = match detail {
        Some(detail) => format!("{} — {}", shown_title.as_ref(), display_text(detail).as_ref()),
        None => shown_title.clone().into_owned(),
    };
    response.widget_info(|| WidgetInfo::labeled(Role::MenuItem, enabled, accessible.clone()));
    let response = if !enabled {
        match disabled_reason {
            Some(reason) => response.hover_tip(reason),
            None => response,
        }
    } else if truncated {
        response.hover_tip(shown_accessible)
    } else {
        response
    };
    let activated = enabled && (response.clicked() || keyboard_activated(ui, &response));
    ControlResponse { activated, response }
}

/// Lays out children in a wrapping horizontal flow (used by chip rows).
pub fn wrap_row<R>(ui: &mut Ui, spacing: Vec2, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.with_layout(Layout::left_to_right(Align::Center).with_main_wrap(true), |ui| {
        ui.spacing_mut().item_spacing = spacing;
        add(ui)
    })
    .inner
}

#[cfg(test)]
mod hover_tip_tests {
    use super::HoverTip as _;

    #[test]
    fn a_widget_nobody_points_at_asks_for_nothing_after_a_scroll() {
        let ctx = egui::Context::default();
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, -1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [vec![wheel], Vec::new()] {
            let input = egui::RawInput { events, ..Default::default() };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = ui.button("row").hover_tip("tip");
            });
            output.textures_delta.clear();
        }
        let causes = ctx.repaint_causes();
        assert!(causes.iter().all(|cause| !cause.file.ends_with("tooltip.rs")), "{causes:?}");
    }
}
