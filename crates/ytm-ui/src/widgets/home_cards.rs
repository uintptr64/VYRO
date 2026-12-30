//! The curated top of the Home page: a compact grid of things played often,
//! and shelves of new releases, genres and mixes.

use egui::{
    Color32, CornerRadius, Id, Rect, Response, ScrollArea, Sense, Stroke, Ui, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use crate::UiAction;
use crate::images::ArtworkStore;
use crate::route::Route;
use crate::theme::ThemeTokens;
use crate::view_model::{HomeCard, HomeOpen, home_shelf_key};
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::card::visible_card_range;
use crate::widgets::context_menu::{show_home_card_menu, show_home_shelf_menu};
use crate::widgets::controls::{HoverTip as _, section_heading_response};
use crate::widgets::fonts::Weight;
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::intent::{clear_visible_prefetch, prefetch_on_rest, prefetch_when_visible};
use crate::widgets::paint;
use crate::widgets::play_disc;
use crate::widgets::skeleton::Skeleton;
use crate::widgets::style::{muted_text, paint_focus_ring, text_color};
use crate::widgets::tile::elided_weight;

/// Gap between cards.
const GAP: f32 = 12.0;
/// Height of a card of the top grid.
const QUICK_HEIGHT: f32 = 60.0;
/// Room below a cover for the name and the line under it.
const TEXT_HEIGHT: f32 = 48.0;

/// How a shelf draws its cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Cover with the name and a line under it.
    Cover,
    /// A large picture with the name on it.
    Genre,
}

/// Columns of the top grid at `width`.
fn quick_columns(width: f32) -> usize {
    match width {
        w if w >= 1000.0 => 4,
        w if w >= 720.0 => 3,
        w if w >= 440.0 => 2,
        _ => 1,
    }
}

/// The compact grid of wide cards: cover at the left, the name beside it.
pub fn quick_grid(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    cards: &[HomeCard],
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let mut visible_prefetch = Vec::new();
    for (card, rect) in cards.iter().zip(quick_rects(ui, cards.len())) {
        let response = face(ui, Id::unique(("home-quick", &card.id)), rect, card);
        let hot = hovered(ui, &response, rect);
        let painter = ui.painter().clone();
        let lift = paint::transition(ui, Id::unique(("home-quick-hover", &card.id)), hot);
        let fill = paint::mix(tokens.surface_alt.to_color32(), Color32::from_gray(0x19), lift);
        paint::soft_fill(&painter, rect, 8.0, fill);
        let art = Rect::from_min_size(rect.min, vec2(rect.height(), rect.height()));
        if is_liked(card) {
            paint::gradient_rect(&painter, art, 8.0, paint::accent_stops(tokens));
            paint::soft_edge(&painter, art, 8.0, tokens);
            paint_icon(
                &painter,
                Rect::from_center_size(art.center(), egui::Vec2::splat(art.width() * 0.42)),
                Icon::HeartFilled,
                tokens.text.to_color32(),
            );
        } else {
            cover(ui, tokens, images, art, card);
        }
        let play_side = 36.0;
        let right = if card.play.is_some() { play_side + 18.0 } else { 10.0 };
        let width = rect.right() - right - art.right() - 12.0;
        let ink = if hot { Color32::WHITE } else { text_color(tokens, fill) };
        let title = elided_weight(ui, &card.title, (14.5, Weight::Bold), ink, width, 2);
        let at = pos2(art.right() + 12.0, rect.center().y - title.size().y * 0.5);
        painter.galley(at, title, ink);
        let centre = pos2(rect.right() - play_side * 0.5 - 10.0, rect.center().y);
        let played = play_button(ui, card, centre, play_side, hot);
        finish(ui, tokens, &response, rect, card, played, &mut actions);
        if let HomeOpen::Page(route) = &card.open {
            if let Some(route) =
                prefetch_on_rest(ui, &response, route, played || response.clicked(), hot)
            {
                clear_visible_prefetch(ui, &response);
                actions.push(UiAction::PrefetchRoute { route });
            } else if ui.clip_rect().intersects(rect)
                && let Some(route) =
                    prefetch_when_visible(ui, &response, route, played || response.clicked())
            {
                visible_prefetch.push(route);
            }
        }
        if let Some(action) = show_home_card_menu(&response, tokens, &card.id, None) {
            actions.push(action);
        }
    }
    if !visible_prefetch.is_empty() {
        actions.push(UiAction::PrefetchVisible { routes: visible_prefetch });
    }
    actions
}

/// Liked songs wears the sidebar's red heart tile.
fn is_liked(card: &HomeCard) -> bool {
    card.play.as_deref() == Some("LM")
        || matches!(&card.open, HomeOpen::Page(Route::Playlist { id }) if id == "LM" || id == "VLLM")
}

/// The grid's cards while they load: same places, so nothing jumps.
pub fn quick_skeleton(ui: &mut Ui, tokens: &ThemeTokens) {
    let sk = Skeleton::begin(ui, tokens, "quick-tiles");
    for rect in quick_rects(ui, 8) {
        sk.paint(ui.painter(), rect, 8);
    }
}

fn quick_rects(ui: &mut Ui, count: usize) -> impl Iterator<Item = Rect> + use<> {
    let columns = quick_columns(ui.available_width());
    let width =
        ((ui.available_width() - GAP * (columns as f32 - 1.0)) / columns as f32).min(420.0).floor();
    let rows = count.div_ceil(columns);
    let height = (rows as f32 * (QUICK_HEIGHT + GAP) - GAP).max(0.0);
    let (area, _) =
        ui.allocate_exact_size(vec2(columns as f32 * (width + GAP) - GAP, height), Sense::hover());
    (0..count).map(move |index| {
        let (column, row) = ((index % columns) as f32, (index / columns) as f32);
        Rect::from_min_size(
            area.min + vec2(column * (width + GAP), row * (QUICK_HEIGHT + GAP)),
            vec2(width, QUICK_HEIGHT),
        )
    })
}

/// How much of the next card shows when a shelf has more than fit.
const PEEK: f32 = 48.0;

/// The width of one card: whole cards fill `width`, or, with more of them than
/// fit, the start of the next one shows at the right.
fn tile_width(width: f32, narrowest: f32, count: usize) -> f32 {
    let fits = ((width + GAP) / (narrowest + GAP)).floor().max(1.0);
    let room = if count as f32 > fits { width - PEEK - GAP } else { width };
    ((room - GAP * (fits - 1.0)) / fits).floor()
}

/// Card size of a shelf at the available width.
fn card_size(ui: &Ui, style: Style, count: usize) -> egui::Vec2 {
    let width = ui.available_width();
    match style {
        Style::Cover => {
            let side = tile_width(width, 164.0, count);
            vec2(side, side + TEXT_HEIGHT)
        }
        Style::Genre => {
            let w = tile_width(width, 250.0, count);
            vec2(w, (w * 0.56).floor())
        }
    }
}

/// One titled, sideways scrolling shelf. Draws nothing when `cards` is empty.
pub fn shelf(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    title: &str,
    style: Style,
    cards: &[HomeCard],
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    if cards.is_empty() {
        return actions;
    }
    let heading = section_heading_response(ui, tokens, title, None);
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("home.shelf.{}", home_shelf_key(title)),
        heading.rect,
        heading.has_focus()
    );
    if let Some(action) = show_home_shelf_menu(&heading, tokens, &home_shelf_key(title)) {
        actions.push(action);
    }
    ui.add_space(8.0);
    let count = cards.len();
    let size = card_size(ui, style, count);
    let total = count as f32 * (size.x + GAP) - GAP;
    let mut visible_prefetch = Vec::new();
    ScrollArea::horizontal()
        .id_salt(("home-shelf", title))
        .auto_shrink([false, true])
        .show_viewport(ui, |ui, viewport| {
            let (canvas, _) = ui.allocate_exact_size(vec2(total, size.y + 6.0), Sense::hover());
            let range = visible_card_range(viewport.min.x, viewport.max.x, size.x, GAP, count);
            crate::widgets::virtual_list::bump_cards(range.len());
            for index in range {
                let card = &cards[index];
                let rect = Rect::from_min_size(
                    canvas.min + vec2(index as f32 * (size.x + GAP), 2.0),
                    size,
                );
                let response = face(ui, Id::unique((title, &card.id)), rect, card);
                let hot = hovered(ui, &response, rect);
                let played = match style {
                    Style::Cover => cover_card(ui, tokens, images, rect, card, hot),
                    Style::Genre => genre_card(ui, tokens, images, rect, card, hot),
                };
                finish(ui, tokens, &response, rect, card, played, &mut actions);
                if let HomeOpen::Page(route) = &card.open {
                    if let Some(route) =
                        prefetch_on_rest(ui, &response, route, played || response.clicked(), hot)
                    {
                        clear_visible_prefetch(ui, &response);
                        actions.push(UiAction::PrefetchRoute { route });
                    } else if ui.clip_rect().intersects(rect)
                        && let Some(route) = prefetch_when_visible(
                            ui,
                            &response,
                            route,
                            played || response.clicked(),
                        )
                    {
                        visible_prefetch.push(route);
                    }
                }
                if let Some(action) = show_home_card_menu(&response, tokens, &card.id, None) {
                    actions.push(action);
                }
            }
        });
    if !visible_prefetch.is_empty() {
        actions.push(UiAction::PrefetchVisible { routes: visible_prefetch });
    }
    ui.add_space(18.0);
    actions
}

/// A shelf while it loads.
pub fn shelf_skeleton(ui: &mut Ui, tokens: &ThemeTokens) {
    let sk = Skeleton::begin(ui, tokens, "home-cards");
    // The heading is one line of `section_heading`.
    sk.line(ui, 180.0, 21.0);
    ui.add_space(8.0);
    let size = card_size(ui, Style::Cover, usize::MAX);
    let columns = ((ui.available_width() + GAP) / (size.x + GAP)).ceil().max(1.0) as usize;
    let (area, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), size.y + 6.0), Sense::hover());
    // The last one is cut off at the edge, as the real shelf cuts it.
    let painter = ui.painter_at(area);
    for index in 0..columns {
        let min = area.min + vec2(index as f32 * (size.x + GAP), 2.0);
        let art = Rect::from_min_size(min, vec2(size.x, size.x));
        sk.paint(&painter, art, 10);
        sk.bar(&painter, min.x, art.bottom() + 16.0, size.x * 0.7, 15.0);
        sk.bar(&painter, min.x, art.bottom() + 35.0, size.x * 0.5, 13.0);
    }
    ui.add_space(18.0);
}

fn face(ui: &mut Ui, id: Id, rect: Rect, card: &HomeCard) -> Response {
    let response = ui.interact(rect, id, Sense::click());
    response.widget_info(|| {
        WidgetInfo::labeled(Role::Button, true, format!("{} — {}", card.title, card.subtitle))
    });
    response
}

fn hovered(ui: &Ui, response: &Response, rect: Rect) -> bool {
    response.has_focus() || response.hovered() || ui.rect_contains_pointer(rect)
}

/// The white play disc of a card in use; `true` when it was clicked.
fn play_button(ui: &mut Ui, card: &HomeCard, centre: egui::Pos2, side: f32, hot: bool) -> bool {
    if card.play.is_none() {
        return false;
    }
    let id = Id::unique(("home-play", &card.id));
    let focused = ui.memory(|memory| memory.has_focus(id));
    let fade = paint::transition(ui, id.with("fade"), hot || focused);
    if fade <= 0.0 {
        return false;
    }
    let hit = Rect::from_center_size(centre, egui::Vec2::splat(side));
    let response = ui.interact(hit, id, Sense::click());
    let centre = centre + vec2(0.0, 6.0 * (1.0 - fade));
    let over = response.hovered() || response.has_focus();
    play_disc::paint(ui.painter(), centre, side, Icon::Play, over, fade);
    response
        .widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Play {}", card.title)));
    response.hover_tip("Play").clicked()
}

fn finish(
    ui: &Ui,
    tokens: &ThemeTokens,
    response: &Response,
    rect: Rect,
    card: &HomeCard,
    played: bool,
    actions: &mut Vec<UiAction>,
) {
    if response.has_focus() {
        paint_focus_ring(ui.painter(), rect.shrink(1.0), tokens);
    }
    if played && let Some(playlist_id) = &card.play {
        actions.push(UiAction::PlayPlaylist { playlist_id: playlist_id.clone() });
    } else if response.clicked() {
        actions.push(match &card.open {
            HomeOpen::Page(route) => UiAction::Navigate(route.clone()),
            HomeOpen::Mix => UiAction::PlayHomeMix { id: card.id.clone() },
        });
    }
}

/// The card's picture: one cover, four as a mosaic, or a stand-in of our own.
fn cover(ui: &Ui, tokens: &ThemeTokens, images: &mut ArtworkStore, rect: Rect, card: &HomeCard) {
    let painter = ui.painter().clone();
    if card.covers.len() >= 4 {
        let half = (rect.size() - vec2(2.0, 2.0)) * 0.5;
        for (index, art) in card.covers.iter().take(4).enumerate() {
            let at = vec2((index % 2) as f32, (index / 2) as f32) * (half + vec2(2.0, 2.0));
            let part = Rect::from_min_size(rect.min + at, half);
            paint_artwork(
                &painter,
                part,
                images,
                ui.ctx(),
                Some(art),
                tokens,
                ArtworkShape::Square,
            );
        }
        return;
    }
    paint_artwork(
        &painter,
        rect,
        images,
        ui.ctx(),
        card.covers.first(),
        tokens,
        ArtworkShape::Square,
    );
}

fn cover_card(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    rect: Rect,
    card: &HomeCard,
    hot: bool,
) -> bool {
    let painter = ui.painter().clone();
    let lift = paint::transition(ui, Id::unique(("home-cover-hover", &card.id)), hot);
    paint::hover_fill(&painter, rect.expand(5.0), 12.0, tokens, lift);
    let bg = tokens.background.to_color32();
    let art = Rect::from_min_size(rect.min, vec2(rect.width(), rect.width()));
    cover(ui, tokens, images, art, card);
    paint::lift(&painter, art, crate::widgets::artwork::cover_radius(art), lift);
    let ink = if hot { Color32::WHITE } else { text_color(tokens, bg) };
    let title = elided_weight(ui, &card.title, (15.0, Weight::Bold), ink, rect.width(), 1);
    let top = art.bottom() + 7.0;
    let sub_top = top + title.size().y + 2.0;
    painter.galley(pos2(rect.left(), top), title, ink);
    let muted = muted_text(tokens, bg);
    let subtitle =
        elided_weight(ui, &card.subtitle, (13.0, Weight::Medium), muted, rect.width(), 1);
    painter.galley(pos2(rect.left(), sub_top), subtitle, muted);
    let side = play_disc::diameter(art.width()).min(48.0);
    play_button(ui, card, art.center(), side, hot)
}

fn genre_card(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    rect: Rect,
    card: &HomeCard,
    hot: bool,
) -> bool {
    let painter = ui.painter().clone();
    let radius = CornerRadius::same(10);
    // A dark card with a red tint for all, with the cover at the right or,
    // without one, rings like a record.
    let lift = paint::transition(ui, Id::unique(("home-genre-hover", &card.id)), hot);
    let red =
        paint::mix(Color32::from_rgb(0x26, 0x0B, 0x0B), Color32::from_rgb(0x36, 0x10, 0x10), lift);
    painter.rect_filled(rect, radius, red);
    let side = (rect.height() - 24.0).floor();
    let art = Rect::from_min_size(
        pos2(rect.right() - side - 12.0, rect.top() + 12.0),
        egui::Vec2::splat(side),
    );
    if card.covers.is_empty() {
        for step in 1..=4 {
            let ring = side * 0.12 * step as f32;
            painter.circle_stroke(
                art.center(),
                ring,
                Stroke::new(2.0, Color32::from_white_alpha(28)),
            );
        }
    } else {
        cover(ui, tokens, images, art, card);
    }
    paint::soft_edge(&painter, rect, 10.0, tokens);
    let width = (art.left() - rect.left() - 24.0).max(40.0);
    let title = elided_weight(ui, &card.title, (20.0, Weight::Bold), Color32::WHITE, width, 2);
    let at = pos2(rect.left() + 14.0, rect.bottom() - 12.0 - title.size().y);
    painter.galley(at, title, Color32::WHITE);
    let side = 40.0;
    play_button(ui, card, art.right_bottom() - vec2(side * 0.5 + 6.0, side * 0.5 + 6.0), side, hot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_cards_make_two_rows_on_a_wide_window() {
        assert_eq!(quick_columns(1180.0), 4);
        assert_eq!(quick_columns(800.0), 3);
        assert_eq!(quick_columns(600.0), 2);
        assert_eq!(quick_columns(360.0), 1);
    }

    #[test]
    fn shelf_cards_fill_the_row_or_let_the_next_one_show() {
        let width = 1180.0;
        let whole = tile_width(width, 164.0, 6);
        assert!((6.0 * whole + 5.0 * GAP - width).abs() < 6.0);
        let more = tile_width(width, 164.0, 9);
        assert!((width - 6.0 * (more + GAP) - PEEK).abs() < 8.0);
    }
}
