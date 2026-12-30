//! The Miniplayer window (spec §26.4): pinned above other windows, art background,
//! seek bar, transport controls, volume and repeat.

use crate::widgets::controls::HoverTip as _;
use crate::widgets::volume;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::Duration;

use egui::{
    Align, Color32, CornerRadius, FontId, Layout, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2,
    WidgetInfo, accesskit::Role, pos2,
};

use super::components::{self, Icon};
use super::model::{MiniplayerView, PlaybackStateView, RepeatModeView};
use crate::images::{ArtworkState, ArtworkStore};
use crate::theme::ThemeTokens;
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::bidi::display_text;

const MARQUEE_PERIOD_SECS: f64 = 16.0;
const MARQUEE_REPAINT_MS: u64 = 50;

#[derive(Debug, Clone, Copy, Default)]
struct MarqueeState {
    text_hash: u64,
    available: f32,
    started_at: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct SeekDrag {
    track_hash: u64,
    progress: f64,
}

fn text_hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// A long title scrolls only under the pointer: an endless animation would keep
/// the window repainting for as long as it is open.
fn marquee_should_animate(
    overflow: bool,
    reduced_motion: bool,
    visible: bool,
    hover: bool,
) -> bool {
    overflow && !reduced_motion && visible && hover
}

fn panel_scrim() -> Color32 {
    Color32::from_rgba_unmultiplied(0, 0, 0, 205)
}
fn top_scrim_dark() -> Color32 {
    Color32::from_rgba_unmultiplied(0, 0, 0, 150)
}
fn disc_scrim() -> Color32 {
    Color32::from_rgba_unmultiplied(10, 10, 14, 170)
}
fn disc_ring() -> Color32 {
    Color32::from_rgba_unmultiplied(255, 255, 255, 130)
}

/// Actions emitted by the miniplayer window.
#[derive(Debug, Clone, PartialEq)]
pub enum MiniplayerAction {
    /// Close the miniplayer (the app shows and focuses the main window).
    Close,
    /// Pin or unpin the window above others.
    SetPinned(bool),
    /// Seek to `seconds` in the current track.
    SeekTo(f64),
    /// Set output volume `0..=100`.
    SetVolume(u8),
    /// Toggle mute.
    ToggleMute,
    /// Previous track.
    Previous,
    /// Play or pause.
    PlayPause,
    /// Next track.
    Next,
    /// Cycle repeat mode (NONE → ALL → ONE → NONE).
    CycleRepeat,
}

/// Renders the miniplayer into `ui` without an artwork store (generated
/// fallback backdrop; used by previews and tests that do not decode images).
pub fn show_miniplayer(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &MiniplayerView,
) -> Vec<MiniplayerAction> {
    show_miniplayer_inner(ui, tokens, view, None, ytm_os::prefers_reduced_motion())
}

/// Renders the miniplayer using the shared artwork store for its real
/// thumbnail backdrop. An already-decoded texture for the same URL is reused
/// instead of decoding a second copy.
pub fn show_miniplayer_with_artwork(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &MiniplayerView,
    images: &mut ArtworkStore,
) -> Vec<MiniplayerAction> {
    show_miniplayer_inner(ui, tokens, view, Some(images), ytm_os::prefers_reduced_motion())
}

fn show_miniplayer_inner(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &MiniplayerView,
    mut images: Option<&mut ArtworkStore>,
    reduced_motion: bool,
) -> Vec<MiniplayerAction> {
    components::install_system_fallback_fonts(ui.ctx());
    let mut actions = Vec::new();
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        actions.push(MiniplayerAction::Close);
    }
    let full = ui.max_rect();
    // Mouse wheel anywhere over the miniplayer changes the volume (F424).
    if let Some(volume) = volume::wheel(ui, full, view.volume) {
        actions.push(MiniplayerAction::SetVolume(volume));
    }
    let backdrop = controls_tokens(tokens).background.to_color32();
    ui.painter().rect_filled(full, CornerRadius::ZERO, backdrop);
    let controls = controls_tokens(tokens);
    let title = view.title.clone().unwrap_or_default();
    let has_track = !title.trim().is_empty();

    // Real thumbnail when a track and shared artwork store are present; plain
    // clear backdrop when the track has no thumbnail; generated preview art
    // only when no store was passed.
    if has_track {
        paint_backdrop(ui, view, tokens, images.as_deref_mut());
    }

    let width = ui.available_width();
    let (top_rect, top_response) = ui.allocate_exact_size(
        Vec2::new(width, components::TITLE_BAR_HEIGHT),
        Sense::click_and_drag(),
    );
    if top_response.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    let top_bg =
        if tokens.high_contrast { controls.background.to_color32() } else { top_scrim_dark() };
    ui.painter().rect_filled(top_rect, CornerRadius::ZERO, top_bg);
    outline_in_high_contrast(ui, &controls, top_rect);
    let mut top = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(top_rect.shrink2(Vec2::new(6.0, 0.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    top.spacing_mut().item_spacing.x = 2.0;
    let avail = top.available_width();
    top.add_space((avail - 66.0).max(0.0));
    let pin_label = if view.wayland {
        "Use your window manager to pin the miniplayer"
    } else if view.pinned {
        "Unpin miniplayer"
    } else {
        "Pin miniplayer"
    };
    let pin_enabled = !view.wayland;
    let pin = components::icon_button(
        &mut top,
        &controls,
        if view.pinned { Icon::Pin } else { Icon::PinOff },
        pin_label,
        Vec2::new(32.0, 30.0),
        pin_enabled,
    );
    crate::probe_record!(top.ctx(), "miniplayer", "miniplayer.pin", pin.rect, pin.has_focus());
    if pin.clicked() && pin_enabled {
        actions.push(MiniplayerAction::SetPinned(!view.pinned));
    }
    let close = components::icon_button(
        &mut top,
        &controls,
        Icon::PipExit,
        "Close miniplayer",
        Vec2::new(32.0, 30.0),
        true,
    );
    crate::probe_record!(
        top.ctx(),
        "miniplayer",
        "miniplayer.close",
        close.rect,
        close.has_focus()
    );
    if close.clicked() {
        actions.push(MiniplayerAction::Close);
    }

    let body =
        Rect::from_min_max(Pos2::new(ui.max_rect().left(), top_rect.bottom()), ui.max_rect().max);
    let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body));
    if !has_track {
        let mut fallback = ArtworkStore::default();
        let store = match images {
            Some(store) => store,
            None => &mut fallback,
        };
        let side = (body.width().min(body.height()) * 0.44).clamp(64.0, 160.0);
        let gap = 14.0;
        let label_height = 18.0;
        let top = body.top() + ((body.height() - side - gap - label_height) * 0.5).max(8.0);
        let tile =
            Rect::from_min_size(Pos2::new(body.center().x - side * 0.5, top), Vec2::splat(side));
        let painter = body_ui.painter().clone();
        paint_artwork(&painter, tile, store, body_ui.ctx(), None, &controls, ArtworkShape::Square);
        body_ui.allocate_ui_with_layout(body.size(), Layout::top_down(Align::Center), |ui| {
            let label = "Video is still loading or no video loaded";
            ui.add_space(top - body.top() + side + gap);
            ui.label(RichText::new(label).size(14.5).color(controls.text.to_color32()));
        });
        resize_edges(ui);
        return actions;
    }
    let compact = body.width() < 360.0 || body.height() < 250.0;
    // A dark panel behind the bottom content keeps text contrast >= 4.5:1 on any art.
    let panel_height = if compact { 150.0 } else { 128.0 };
    let panel_top = (body.bottom() - panel_height).max(body.top());
    let panel_rect = Rect::from_min_max(Pos2::new(body.left(), panel_top), body.max);
    let panel_bg =
        if controls.high_contrast { controls.background.to_color32() } else { panel_scrim() };
    ui.painter().rect_filled(panel_rect, CornerRadius::ZERO, panel_bg);
    outline_in_high_contrast(ui, &controls, panel_rect);

    let content_rect = Rect::from_min_max(
        Pos2::new(body.left() + 12.0, panel_top + 4.0),
        Pos2::new(body.right() - 12.0, body.bottom() - 6.0),
    );
    let mut content = body_ui.new_child(
        egui::UiBuilder::new().max_rect(content_rect).layout(Layout::top_down(Align::Center)),
    );
    content.spacing_mut().item_spacing =
        Vec2::new(if compact { 2.0 } else { 4.0 }, if compact { 2.0 } else { 4.0 });
    let author = view.author.clone().unwrap_or_default();
    let title_line = if author.is_empty() { title } else { format!("{title} • {author}") };
    let shown_title_line = display_text(&title_line);
    crate::widgets::fonts::ensure_system_fallback_for_texts(
        content.ctx(),
        [shown_title_line.as_ref()],
    );
    draw_title(&mut content, &controls, shown_title_line.as_ref(), reduced_motion);
    let duration = view.duration_secs.max(0.0);
    let progress = if duration > 0.0 { view.progress_secs.clamp(0.0, duration) } else { 0.0 };
    let shown_progress = draw_seek_bar(
        &mut content,
        &controls,
        text_hash(shown_title_line.as_ref()),
        duration,
        progress,
        &mut actions,
    );
    content.horizontal(|ui| {
        ui.label(
            RichText::new(components::format_duration(shown_progress))
                .size(13.0)
                .color(controls.text_muted.to_color32()),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(components::format_duration(duration))
                    .size(13.0)
                    .color(controls.text_muted.to_color32()),
            );
        });
    });
    content.add_space(2.0);
    if compact {
        transport_row(&mut content, &controls, view, &mut actions);
        secondary_row(&mut content, &controls, view, &mut actions);
    } else {
        content.horizontal(|ui| {
            ui.set_width(ui.available_width());
            let total = ui.available_width();
            ui.allocate_ui_with_layout(
                Vec2::new(total, 40.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    // Center transport in the full row while keeping right controls flush right.
                    let controls_width = 120.0;
                    let left_pad = ((total - controls_width) / 2.0).max(0.0);
                    ui.add_space(left_pad);
                    transport_buttons(ui, &controls, view, &mut actions);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        right_controls(ui, &controls, view, &mut actions);
                    });
                },
            );
        });
    }
    resize_edges(ui);
    actions
}

/// Gives a miniplayer panel the same clear edge the pages have in High Contrast.
fn outline_in_high_contrast(ui: &Ui, tokens: &ThemeTokens, rect: Rect) {
    if tokens.high_contrast {
        let stroke = egui::Stroke::new(1.0, tokens.border.to_color32());
        ui.painter().rect_stroke(rect, CornerRadius::ZERO, stroke, egui::StrokeKind::Inside);
    }
}

fn draw_title(ui: &mut Ui, tokens: &ThemeTokens, text: &str, reduced_motion: bool) {
    let width = ui.available_width().max(40.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, text.to_owned()));
    let color = tokens.text.to_color32();
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(15.0), color);
    let text_width = galley.size().x;
    let overflow = text_width > rect.width() + 0.5;
    let response = if overflow { response.hover_tip(text) } else { response };
    let visible = ui.ctx().input(|input| {
        input.viewport().visible().unwrap_or(true) && !input.viewport().minimized.unwrap_or(false)
    });
    let animate = marquee_should_animate(overflow, reduced_motion, visible, response.hovered());
    let state_id = egui::Id::unique("ytm-miniplayer-marquee");
    let x = if animate {
        let now = ui.ctx().input(|input| input.time);
        let hash = text_hash(text);
        let started_at = ui.ctx().data_mut(|data| {
            if let Some(state) = data.get_temp::<MarqueeState>(state_id)
                && state.text_hash == hash
                && (state.available - rect.width()).abs() <= 0.5
            {
                return state.started_at;
            }
            data.insert_temp(
                state_id,
                MarqueeState { text_hash: hash, available: rect.width(), started_at: now },
            );
            now
        });
        let elapsed = (now - started_at).max(0.0) % MARQUEE_PERIOD_SECS;
        let phase = (elapsed / MARQUEE_PERIOD_SECS) as f32;
        ui.ctx().request_repaint_after(Duration::from_millis(MARQUEE_REPAINT_MS));
        rect.center().x - text_width / 2.0 + text_width * (1.0 - 2.0 * phase)
    } else {
        // At rest the title starts over on the next hover.
        if visible {
            ui.ctx().data_mut(|data| {
                data.remove_temp::<MarqueeState>(state_id);
            });
        }
        rect.center().x - text_width / 2.0
    };
    let _ = response;
    let painter = ui.painter().with_clip_rect(rect);
    if animate {
        painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, color);
    } else if overflow {
        // At rest (and with reduced motion) the title is a static ellipsized
        // line rather than cut at both ends; hovering still scrolls it.
        let shown = crate::widgets::tile::elided(ui, text, 15.0, color, rect.width(), 1);
        painter.galley(pos2(rect.left(), rect.center().y - shown.size().y / 2.0), shown, color);
    } else {
        painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, color);
    }
}

fn draw_seek_bar(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    track_hash: u64,
    duration: f64,
    progress: f64,
    actions: &mut Vec<MiniplayerAction>,
) -> f64 {
    let width = ui.available_width().max(80.0);
    let (area, response) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click_and_drag());
    let seek_id = egui::Id::unique("ytm-miniplayer-seek-drag");
    let stored = ui
        .ctx()
        .data(|data| data.get_temp::<SeekDrag>(seek_id))
        .filter(|state| state.track_hash == track_hash);
    let pointer_down = response.is_pointer_button_down_on() || response.dragged();
    let holding = pointer_down || response.clicked();
    let mut shown = stored.map(|state| state.progress).unwrap_or(progress);
    if holding {
        response.request_focus();
        if let Some(pos) = response.interact_pointer_pos() {
            let frac = ((pos.x - area.left()) / area.width()).clamp(0.0, 1.0) as f64;
            let value = if duration > 0.0 {
                ((frac * duration * 4.0).round() / 4.0).clamp(0.0, duration)
            } else {
                0.0
            };
            let previous = stored.map(|state| state.progress).unwrap_or(progress);
            if (value - previous).abs() > 0.01 {
                actions.push(MiniplayerAction::SeekTo(value));
            }
            shown = value;
            ui.ctx().data_mut(|data| {
                data.insert_temp(seek_id, SeekDrag { track_hash, progress: value });
            });
        }
    } else if stored.is_some() {
        ui.ctx().data_mut(|data| {
            data.remove_temp::<SeekDrag>(seek_id);
        });
        shown = progress;
    }
    if !holding && response.has_focus() && duration > 0.0 {
        let mut delta = 0.0;
        ui.input(|input| {
            if input.key_pressed(egui::Key::ArrowRight) || input.key_pressed(egui::Key::ArrowUp) {
                delta += 5.0;
            }
            if input.key_pressed(egui::Key::ArrowLeft) || input.key_pressed(egui::Key::ArrowDown) {
                delta -= 5.0;
            }
        });
        if delta != 0.0 {
            shown = (progress + delta).clamp(0.0, duration);
            actions.push(MiniplayerAction::SeekTo(shown));
        }
    }
    response.widget_info(|| WidgetInfo::slider(true, shown, "Seek"));
    if response.hovered() || holding {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let frac = if duration > 0.0 { (shown / duration).clamp(0.0, 1.0) as f32 } else { 0.0 };
    let track = Rect::from_min_max(
        pos2(area.left(), area.center().y - 2.0),
        pos2(area.right(), area.center().y + 2.0),
    );
    // `tokens` here are the dark control tokens: the bar sits on a dark scrim.
    ui.painter().rect_filled(track, CornerRadius::ZERO, tokens.surface_raised.to_color32());
    let filled =
        Rect::from_min_max(track.min, pos2(track.left() + track.width() * frac, track.bottom()));
    let stops = crate::widgets::paint::accent_stops(tokens);
    crate::widgets::paint::gradient_rect(ui.painter(), filled, 0.0, stops);
    if response.hovered() || holding {
        let handle = pos2(track.left() + track.width() * frac, track.center().y);
        crate::widgets::paint::gradient_circle(ui.painter(), handle, 8.0, stops);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            area.shrink(2.0),
            CornerRadius::same(4),
            Stroke::new(2.0, tokens.text.to_color32()),
            egui::StrokeKind::Inside,
        );
    }
    shown
}

fn resize_edges(ui: &mut Ui) {
    let screen = ui.max_rect();
    let edge = 6.0;
    let corner = 12.0;
    let edges: [(Rect, egui::ResizeDirection, egui::CursorIcon); 8] = [
        (
            Rect::from_min_max(screen.min, Pos2::new(screen.right(), screen.top() + edge)),
            egui::ResizeDirection::North,
            egui::CursorIcon::ResizeNorth,
        ),
        (
            Rect::from_min_max(Pos2::new(screen.left(), screen.bottom() - edge), screen.max),
            egui::ResizeDirection::South,
            egui::CursorIcon::ResizeSouth,
        ),
        (
            Rect::from_min_max(screen.min, Pos2::new(screen.left() + edge, screen.bottom())),
            egui::ResizeDirection::West,
            egui::CursorIcon::ResizeWest,
        ),
        (
            Rect::from_min_max(Pos2::new(screen.right() - edge, screen.top()), screen.max),
            egui::ResizeDirection::East,
            egui::CursorIcon::ResizeEast,
        ),
        (
            Rect::from_min_max(
                screen.min,
                Pos2::new(screen.left() + corner, screen.top() + corner),
            ),
            egui::ResizeDirection::NorthWest,
            egui::CursorIcon::ResizeNorthWest,
        ),
        (
            Rect::from_min_max(
                Pos2::new(screen.right() - corner, screen.top()),
                Pos2::new(screen.right(), screen.top() + corner),
            ),
            egui::ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNorthEast,
        ),
        (
            Rect::from_min_max(
                Pos2::new(screen.left(), screen.bottom() - corner),
                Pos2::new(screen.left() + corner, screen.bottom()),
            ),
            egui::ResizeDirection::SouthWest,
            egui::CursorIcon::ResizeSouthWest,
        ),
        (
            Rect::from_min_max(
                Pos2::new(screen.right() - corner, screen.bottom() - corner),
                screen.max,
            ),
            egui::ResizeDirection::SouthEast,
            egui::CursorIcon::ResizeSouthEast,
        ),
    ];
    for (i, (rect, direction, cursor)) in edges.into_iter().enumerate() {
        let response =
            ui.interact(rect, egui::Id::unique(("ytm-miniplayer-resize", i)), Sense::drag());
        if response.hovered() || response.dragged() {
            ui.ctx().set_cursor_icon(cursor);
        }
        if response.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
        }
    }
}

fn paint_backdrop(
    ui: &Ui,
    view: &MiniplayerView,
    tokens: &ThemeTokens,
    images: Option<&mut ArtworkStore>,
) {
    let rect = ui.max_rect();
    if let Some(images) = images {
        let fallback = ytm_api::CoverFallback::from_seed(
            view.art_seed,
            view.title.clone().unwrap_or_default(),
        );
        if let Some(url) = view.thumbnail_url.as_deref() {
            if let ArtworkState::Ready { id, width, height } =
                images.texture_reusing_cached(ui.ctx(), url, [rect.width(), rect.height()])
            {
                paint_cover_texture(ui.painter(), rect, id, width, height);
                // Soft dark wash keeps the overlaid controls and title readable.
                ui.painter().rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(48));
                return;
            }
            let artwork = ytm_api::Artwork::url(url, 512, 512).with_fallback(fallback);
            let controls = controls_tokens(tokens);
            let painter = ui.painter().clone();
            paint_artwork(
                &painter,
                rect,
                images,
                ui.ctx(),
                Some(&artwork),
                &controls,
                ArtworkShape::Square,
            );
            return;
        }
        let artwork = ytm_api::Artwork::fallback(fallback);
        let controls = controls_tokens(tokens);
        let painter = ui.painter().clone();
        paint_artwork(
            &painter,
            rect,
            images,
            ui.ctx(),
            Some(&artwork),
            &controls,
            ArtworkShape::Square,
        );
        return;
    }
    paint_generated_art_backdrop(ui, view);
}

fn paint_cover_texture(
    painter: &egui::Painter,
    rect: Rect,
    id: egui::TextureId,
    width: u32,
    height: u32,
) {
    let target_ratio = if rect.height() > 0.0 { rect.width() / rect.height() } else { 1.0 };
    let tex_ratio = if height > 0 { width as f32 / height as f32 } else { 1.0 };
    let uv = if tex_ratio > target_ratio {
        let span = (target_ratio / tex_ratio).clamp(0.001, 1.0);
        let min = (1.0 - span) * 0.5;
        Rect::from_min_max(pos2(min, 0.0), pos2(min + span, 1.0))
    } else {
        let span = (tex_ratio / target_ratio).clamp(0.001, 1.0);
        let min = (1.0 - span) * 0.5;
        Rect::from_min_max(pos2(0.0, min), pos2(1.0, min + span))
    };
    let rect = crate::widgets::artwork::snap_to_pixels(rect, painter.ctx().pixels_per_point());
    painter.image(id, rect, uv, Color32::WHITE);
}

fn paint_generated_art_backdrop(ui: &Ui, view: &MiniplayerView) {
    let rect = ui.max_rect();
    let painter = ui.painter();
    let hue = (view.art_seed % 360) as f32;
    let base = hsl(hue, 0.42, 0.24);
    let alt = hsl((hue + 120.0) % 360.0, 0.48, 0.34);
    painter.rect_filled(rect, CornerRadius::ZERO, base);
    painter.circle_filled(
        Pos2::new(rect.left() + rect.width() * 0.78, rect.top() + rect.height() * 0.30),
        rect.width().min(rect.height()) * 0.44,
        alt,
    );
    painter.circle_filled(
        Pos2::new(rect.left() + rect.width() * 0.24, rect.top() + rect.height() * 0.62),
        rect.width().min(rect.height()) * 0.34,
        components::blend(base, Color32::WHITE, 0.16),
    );
    let disc = Rect::from_center_size(
        Pos2::new(rect.left() + rect.width() * 0.5, rect.top() + rect.height() * 0.42),
        Vec2::splat((rect.width().min(rect.height()) * 0.42).max(40.0)),
    );
    painter.circle_filled(disc.center(), disc.width() * 0.5, disc_scrim());
    painter.circle_stroke(disc.center(), disc.width() * 0.20, Stroke::new(2.0, disc_ring()));
}

fn hsl(hue: f32, saturation: f32, lightness: f32) -> Color32 {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let h = hue / 60.0;
    let x = chroma * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as i32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = lightness - chroma / 2.0;
    let channel = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgb(channel(r), channel(g), channel(b))
}

fn controls_tokens(tokens: &ThemeTokens) -> ThemeTokens {
    // The miniplayer draws over a dark scrim.
    ThemeTokens::dark().with_high_contrast(tokens.high_contrast)
}

fn transport_buttons(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &MiniplayerView,
    actions: &mut Vec<MiniplayerAction>,
) {
    let mut button = |icon: Icon, label: &str| -> bool {
        let response =
            components::icon_button(ui, tokens, icon, label, Vec2::new(40.0, 36.0), true);
        response.clicked()
    };
    if button(Icon::Prev, "Previous") {
        actions.push(MiniplayerAction::Previous);
    }
    let state_icon = match view.track_state {
        PlaybackStateView::Playing => Icon::Pause,
        PlaybackStateView::Buffering => Icon::Spinner,
        PlaybackStateView::Paused | PlaybackStateView::Unknown => Icon::Play,
    };
    let state_label = match view.track_state {
        PlaybackStateView::Playing => "Pause",
        PlaybackStateView::Buffering => "Buffering",
        PlaybackStateView::Paused | PlaybackStateView::Unknown => "Play",
    };
    if button(state_icon, state_label) {
        actions.push(MiniplayerAction::PlayPause);
    }
    if button(Icon::Next, "Next") {
        actions.push(MiniplayerAction::Next);
    }
}

fn transport_row(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &MiniplayerView,
    actions: &mut Vec<MiniplayerAction>,
) {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, 36.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add_space(((width - 120.0) / 2.0).max(0.0));
            transport_buttons(ui, tokens, view, actions);
        },
    );
}

fn right_controls(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &MiniplayerView,
    actions: &mut Vec<MiniplayerAction>,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(140.0, 30.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if let Some(volume) = components::volume_slider(ui, tokens, view.volume, 64.0) {
                actions.push(MiniplayerAction::SetVolume(volume));
            }
            let mute_icon = if view.muted || view.volume == 0 {
                Icon::Mute
            } else if view.volume <= 50 {
                Icon::VolumeLow
            } else {
                Icon::VolumeHigh
            };
            let mute_label = if view.muted { "Unmute" } else { "Mute" };
            let mute = components::icon_button(
                ui,
                tokens,
                mute_icon,
                mute_label,
                Vec2::new(32.0, 30.0),
                true,
            );
            if mute.clicked() {
                actions.push(MiniplayerAction::ToggleMute);
            }
            let repeat_icon = if view.repeat_mode == RepeatModeView::One {
                Icon::RepeatOne
            } else {
                Icon::Repeat
            };
            let repeat_label = match view.repeat_mode {
                RepeatModeView::None => "Repeat off (cycle)",
                RepeatModeView::All => "Repeat all (cycle)",
                RepeatModeView::One => "Repeat one (cycle)",
            };
            let repeat = components::icon_button(
                ui,
                tokens,
                repeat_icon,
                repeat_label,
                Vec2::new(32.0, 30.0),
                true,
            );
            if repeat.clicked() {
                actions.push(MiniplayerAction::CycleRepeat);
            }
        },
    );
}

fn secondary_row(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &MiniplayerView,
    actions: &mut Vec<MiniplayerAction>,
) {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, 30.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add_space((width - 140.0).max(0.0));
            right_controls(ui, tokens, view, actions);
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, Event, Modifiers, PointerButton, Pos2, RawInput, Rect};

    fn dark_tokens() -> ThemeTokens {
        ThemeTokens::dark()
    }

    fn mini_input(time: f64, size: Vec2, events: Vec<Event>) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(time),
            events,
            ..Default::default()
        }
    }

    fn run_frame(
        ctx: &Context,
        tokens: &ThemeTokens,
        view: &MiniplayerView,
        input: RawInput,
        reduced_motion: bool,
    ) -> egui::FullOutput {
        let mut out = ctx.run_ui(input, |ui| {
            let _ = show_miniplayer_inner(ui, tokens, view, None, reduced_motion);
        });
        out.textures_delta.clear();
        out
    }

    #[test]
    fn generated_backdrop_colours_differ_by_hue() {
        assert_ne!(hsl(0.0, 0.4, 0.3), hsl(120.0, 0.4, 0.3));
    }

    #[test]
    fn marquee_animation_requires_overflow_visibility_and_motion_allowed() {
        assert!(marquee_should_animate(true, false, true, true));
        assert!(!marquee_should_animate(false, false, true, true));
        assert!(!marquee_should_animate(true, true, true, true));
        assert!(!marquee_should_animate(true, false, false, true));
        assert!(!marquee_should_animate(true, false, true, false));
    }

    #[test]
    fn short_title_does_not_request_idle_repaints() {
        let ctx = Context::default();
        let tokens = dark_tokens();
        let view = MiniplayerView {
            title: Some("Midnight City".into()),
            author: Some("M83".into()),
            ..MiniplayerView::default()
        };
        let mut last = None;
        for step in 0..4 {
            last = Some(run_frame(
                &ctx,
                &tokens,
                &view,
                mini_input(step as f64, egui::vec2(600.0, 400.0), vec![]),
                false,
            ));
        }
        let last = last.unwrap();
        let root = last.viewport_output.values().next().expect("root viewport output");
        assert!(
            root.repaint_delay > Duration::from_secs(60),
            "short title requested repaint in {:?}",
            root.repaint_delay
        );
    }

    #[test]
    fn overflowing_title_marquee_repaints_at_modest_rate_only_while_visible() {
        let ctx = Context::default();
        let tokens = dark_tokens();
        // ASCII on purpose: loading a system font requests its own repaints.
        let view = MiniplayerView {
            title: Some("A Very Long Song Title That Keeps Going And Going (Extended Mix)".into()),
            author: Some("Super Long Artist Collective And Friends".into()),
            ..MiniplayerView::default()
        };
        ctx.enable_accesskit();
        let mut last = None;
        let mut pointer = None;
        for step in 0..5 {
            // Rest the pointer on the title once its place is known.
            let events = pointer.take().map(Event::PointerMoved).into_iter().collect();
            let output = run_frame(
                &ctx,
                &tokens,
                &view,
                mini_input(step as f64, egui::vec2(320.0, 320.0), events),
                false,
            );
            if step == 1 {
                let update = output.platform_output.accesskit_update.as_ref().unwrap();
                let title = view.title.as_deref().unwrap();
                let bounds = update
                    .nodes
                    .iter()
                    .find(|(_, node)| {
                        node.label()
                            .or_else(|| node.value())
                            .is_some_and(|label| label.contains(title))
                    })
                    .and_then(|(_, node)| node.bounds())
                    .expect("title node");
                pointer = Some(egui::pos2(
                    ((bounds.x0 + bounds.x1) * 0.5) as f32,
                    ((bounds.y0 + bounds.y1) * 0.5) as f32,
                ));
            }
            last = Some(output);
        }
        // Fallback fonts are read on a background thread and ask for immediate
        // frames until installed, so wait for that to settle first.
        let mut root = last.unwrap().viewport_output.values().next().unwrap().clone();
        for step in 5..500 {
            if !root.repaint_delay.is_zero() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            let input = mini_input(f64::from(step) * 0.01 + 5.0, egui::vec2(320.0, 320.0), vec![]);
            let output = run_frame(&ctx, &tokens, &view, input, false);
            root = output.viewport_output.values().next().unwrap().clone();
        }
        assert!(
            root.repaint_delay > Duration::from_millis(20)
                && root.repaint_delay <= Duration::from_millis(80),
            "marquee should request a modest ~50 ms repaint, got {:?}",
            root.repaint_delay
        );

        // Hidden/minimized: the marquee must not schedule frames. Reuse the
        // warmed context so one-time font installation is already done.
        let mut hidden_input = mini_input(11.0, egui::vec2(320.0, 320.0), vec![]);
        hidden_input.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo { minimized: Some(true), ..Default::default() },
        );
        let hidden = run_frame(&ctx, &tokens, &view, hidden_input, false);
        let root = hidden.viewport_output.values().next().unwrap();
        assert!(
            root.repaint_delay > Duration::from_secs(60),
            "minimized marquee requested repaint in {:?}: {:?}",
            root.repaint_delay,
            ctx.repaint_causes()
        );

        // Reduced motion: static ellipsized title, no marquee repaints.
        let reduced_ctx = Context::default();
        let mut reduced_root_delay = Duration::ZERO;
        let mut reduced = None;
        for step in 0..5 {
            let output = run_frame(
                &reduced_ctx,
                &tokens,
                &view,
                mini_input(step as f64, egui::vec2(320.0, 320.0), vec![]),
                true,
            );
            reduced_root_delay = output.viewport_output.values().next().unwrap().repaint_delay;
            reduced = Some(output);
        }
        assert!(
            reduced_root_delay > Duration::from_secs(60),
            "reduced-motion miniplayer requested repaint in {reduced_root_delay:?}: {:?}",
            reduced_ctx.repaint_causes()
        );
        fn shown_rows(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => {
                    out.push(text.galley.rows.iter().map(|row| row.text()).collect());
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        shown_rows(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut rows = Vec::new();
        for clipped in &reduced.unwrap().shapes {
            shown_rows(&clipped.shape, &mut rows);
        }
        assert!(
            rows.iter().any(|row| row.starts_with("A Very Long Song") && row.ends_with('…')),
            "reduced-motion title should end in an ellipsis: {rows:?}"
        );
    }

    #[test]
    fn backdrop_reuses_decoded_thumbnail_texture() {
        let ctx = Context::default();
        let tokens = dark_tokens();
        let url = "https://i.ytimg.com/vi/abc/hqdefault.jpg";
        let mut store = ArtworkStore::default();
        let image = egui::ColorImage::filled([600, 600], Color32::from_rgb(0x30, 0x80, 0xC0));
        let (texture_id, _, _) = store.preload(&ctx, url, image).expect("preloaded thumbnail");
        assert_eq!(store.stats().decoded, 1);
        let view =
            MiniplayerView { thumbnail_url: Some(url.to_owned()), ..MiniplayerView::default() };
        let mut output = None;
        for step in 0..3 {
            let mut out =
                ctx.run_ui(mini_input(step as f64, egui::vec2(600.0, 400.0), vec![]), |ui| {
                    let _ = show_miniplayer_with_artwork(ui, &tokens, &view, &mut store);
                });
            out.textures_delta.clear();
            output = Some(out);
        }
        let stats = store.stats();
        assert_eq!(stats.decoded, 1, "backdrop must reuse the decoded texture");
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.pending, 0);
        let debug = format!("{:?}", output.unwrap().shapes);
        assert!(
            debug.contains(&format!("{texture_id:?}")),
            "backdrop texture not painted: {debug}"
        );
    }

    #[test]
    fn missing_thumbnail_uses_the_cached_fallback_cover() {
        let ctx = Context::default();
        let tokens = dark_tokens();
        let mut store = ArtworkStore::default();
        let view = MiniplayerView {
            title: Some("2026 Recap".into()),
            thumbnail_url: None,
            art_seed: 42,
            ..MiniplayerView::default()
        };
        for step in 0..2 {
            let mut out =
                ctx.run_ui(mini_input(step as f64, egui::vec2(600.0, 400.0), vec![]), |ui| {
                    let _ = show_miniplayer_with_artwork(ui, &tokens, &view, &mut store);
                });
            out.textures_delta.clear();
        }
        assert_eq!(store.stats().cover_draws, 1);
        assert!(store.stats().entries >= 1);
    }

    #[test]
    fn seek_drag_sets_value_immediately_and_ignores_progress_while_held() {
        let ctx = Context::default();
        ctx.enable_accesskit();
        let tokens = dark_tokens();
        let mut view = MiniplayerView {
            title: Some("Midnight City".into()),
            author: Some("M83".into()),
            duration_secs: 200.0,
            progress_secs: 40.0,
            ..MiniplayerView::default()
        };
        let mut out = ctx.run_ui(mini_input(0.0, egui::vec2(600.0, 400.0), vec![]), |ui| {
            let _ = show_miniplayer_inner(ui, &tokens, &view, None, false);
        });
        let seek_rect = out
            .platform_output
            .accesskit_update
            .as_ref()
            .and_then(|update| {
                update.nodes.iter().find_map(|(_, node)| {
                    (node.label() == Some("Seek")).then(|| node.bounds()).flatten()
                })
            })
            .expect("seek slider bounds");
        out.textures_delta.clear();
        let rect = Rect::from_min_max(
            Pos2::new(seek_rect.x0 as f32, seek_rect.y0 as f32),
            Pos2::new(seek_rect.x1 as f32, seek_rect.y1 as f32),
        );
        let y = rect.center().y;
        let press = Pos2::new(rect.left() + rect.width() * 0.25, y);
        let run_frame = |time: f64, events: Vec<Event>, view: &MiniplayerView| {
            let mut actions = Vec::new();
            let mut out = ctx.run_ui(mini_input(time, egui::vec2(600.0, 400.0), events), |ui| {
                actions = show_miniplayer_inner(ui, &tokens, view, None, false);
            });
            out.textures_delta.clear();
            actions
        };
        let actions = run_frame(
            0.1,
            vec![
                Event::PointerMoved(press),
                Event::PointerButton {
                    pos: press,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            &view,
        );
        assert!(
            matches!(actions.as_slice(), [MiniplayerAction::SeekTo(seconds)] if (*seconds - 50.0).abs() < 1.0),
            "press should seek immediately: {actions:?}"
        );
        view.progress_secs = 120.0;
        let actions = run_frame(0.2, vec![], &view);
        assert!(actions.is_empty(), "held drag emitted {actions:?}");
        let stored = ctx
            .data(|data| data.get_temp::<SeekDrag>(egui::Id::unique("ytm-miniplayer-seek-drag")))
            .expect("drag lock state");
        assert!(
            (stored.progress - 50.0).abs() < 1.0,
            "lock should keep 50 s, got {}",
            stored.progress
        );
        let moved = Pos2::new(rect.left() + rect.width() * 0.75, y);
        let actions = run_frame(0.3, vec![Event::PointerMoved(moved)], &view);
        assert!(
            matches!(actions.as_slice(), [MiniplayerAction::SeekTo(seconds)] if (*seconds - 150.0).abs() < 1.0),
            "drag should seek: {actions:?}"
        );
        let _ = run_frame(
            0.4,
            vec![Event::PointerButton {
                pos: moved,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            &view,
        );
        let _ = run_frame(0.5, vec![], &view);
        assert!(
            ctx.data(|data| data.get_temp::<SeekDrag>(egui::Id::unique("ytm-miniplayer-seek-drag")))
                .is_none(),
            "release should clear the drag lock"
        );
    }

    #[test]
    fn escape_closes_the_miniplayer() {
        let ctx = Context::default();
        let tokens = dark_tokens();
        let view = MiniplayerView::default();
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(600.0, 400.0))),
            events: vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::default(),
            }],
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut out = ctx.run_ui(input, |ui| {
            actions = show_miniplayer(ui, &tokens, &view);
        });
        out.textures_delta.clear();
        assert!(actions.contains(&MiniplayerAction::Close));
    }

    #[test]
    fn wheel_over_miniplayer_changes_volume_in_two_percent_steps() {
        let ctx = Context::default();
        let tokens = dark_tokens();
        let view = MiniplayerView { volume: 60, ..MiniplayerView::default() };
        let pos = Pos2::new(200.0, 200.0);
        let event = |delta_y: f32| Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, delta_y),
            modifiers: Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        };
        let up_events = vec![Event::PointerMoved(pos), event(50.0)];
        let mut actions = Vec::new();
        let mut out = ctx.run_ui(mini_input(0.0, egui::vec2(600.0, 400.0), up_events), |ui| {
            actions = show_miniplayer_inner(ui, &tokens, &view, None, false);
        });
        out.textures_delta.clear();
        assert_eq!(actions, vec![MiniplayerAction::SetVolume(62)]);
        let down_events = vec![Event::PointerMoved(pos), event(-50.0)];
        let mut out = ctx.run_ui(mini_input(0.1, egui::vec2(600.0, 400.0), down_events), |ui| {
            actions = show_miniplayer_inner(ui, &tokens, &view, None, false);
        });
        out.textures_delta.clear();
        assert_eq!(actions, vec![MiniplayerAction::SetVolume(58)]);
        // Clamped at the ends.
        let loud = MiniplayerView { volume: 99, ..MiniplayerView::default() };
        let mut out = ctx.run_ui(
            mini_input(0.2, egui::vec2(600.0, 400.0), vec![Event::PointerMoved(pos), event(50.0)]),
            |ui| {
                actions = show_miniplayer_inner(ui, &tokens, &loud, None, false);
            },
        );
        out.textures_delta.clear();
        assert_eq!(actions, vec![MiniplayerAction::SetVolume(100)]);
    }

    #[test]
    fn empty_state_uses_the_original_loading_message() {
        let ctx = Context::default();
        ctx.enable_accesskit();
        let tokens = dark_tokens();
        let view = MiniplayerView { title: None, author: None, ..MiniplayerView::default() };
        let mut out = ctx.run_ui(mini_input(0.0, egui::vec2(600.0, 400.0), vec![]), |ui| {
            let _ = show_miniplayer_inner(ui, &tokens, &view, None, false);
        });
        out.textures_delta.clear();
        let labels: Vec<String> = out
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| node.label().or_else(|| node.value()))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            labels.iter().any(|label| label == "Video is still loading or no video loaded"),
            "missing original empty-state copy: {labels:?}"
        );
    }
}
