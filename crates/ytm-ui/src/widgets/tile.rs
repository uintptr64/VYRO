//! Compact song tiles: cover, two text lines and hover/focus actions.

use crate::widgets::fonts::{Weight, face};
use egui::{
    Color32, FontId, Id, Rect, Response, Sense, Ui, Vec2, WidgetInfo, accesskit::Role, pos2,
    text::LayoutJob, text::TextFormat,
};
use ytm_api::{Artwork, LikeState};

use crate::images::ArtworkStore;
use crate::theme::ThemeTokens;
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::bidi::display_text;
use crate::widgets::controls::icon_button_at;
use crate::widgets::icons::Icon;
use crate::widgets::judge::{self, GLYPH, Look};
use crate::widgets::paint;
use crate::widgets::play_disc;
use crate::widgets::style::{accent_text, muted_text, paint_focus_ring, text_color};

/// Height of a compact tile.
pub const TILE_HEIGHT: f32 = 64.0;
/// Room between buttons.
const BUTTON_GAP: f32 = 2.0;
/// Room between the text and the buttons.
const TEXT_GAP: f32 = 6.0;

/// Plain data of one tile.
#[derive(Debug, Clone, Copy)]
pub struct TileData<'a> {
    /// Song title.
    pub title: &'a str,
    /// Artist or other second line.
    pub subtitle: &'a str,
    /// Cover, when known.
    pub artwork: Option<&'a Artwork>,
    /// Position in a ranked list, shown before the cover.
    pub rank: Option<usize>,
    /// Currently playing song.
    pub current: bool,
    /// Accessible name of the main click.
    pub name: &'a str,
}

/// Like and add-to-playlist buttons of a tile.
#[derive(Debug, Clone, Copy)]
pub struct TileActions {
    /// Current rating.
    pub like: LikeState,
    /// Why rating and playlist changes are not possible now.
    pub blocked: bool,
}

/// What was activated on a tile.
#[derive(Debug, Clone, Default)]
pub struct TileResponse {
    /// The tile itself (play).
    pub play: bool,
    /// The middle of the playing song was clicked.
    pub pause: bool,
    /// The heart.
    pub like: bool,
    /// Add to playlist.
    pub add: bool,
    /// The tile's response, for callers that attach a context menu.
    pub response: Option<Response>,
}

/// Lays `text` out on at most `rows` lines, ending in an ellipsis when it is longer.
pub fn elided(
    ui: &Ui,
    text: &str,
    size: f32,
    color: Color32,
    width: f32,
    rows: usize,
) -> std::sync::Arc<egui::Galley> {
    elided_in(ui, text, FontId::proportional(size), color, width, rows)
}

/// [`elided`] in one of the bundled heavier weights.
pub fn elided_weight(
    ui: &Ui,
    text: &str,
    (size, weight): (f32, Weight),
    color: Color32,
    width: f32,
    rows: usize,
) -> std::sync::Arc<egui::Galley> {
    let font = FontId::new(size, face(ui.ctx(), weight));
    elided_in(ui, text, font, color, width, rows)
}

fn elided_in(
    ui: &Ui,
    text: &str,
    font_id: FontId,
    color: Color32,
    width: f32,
    rows: usize,
) -> std::sync::Arc<egui::Galley> {
    let mut job = LayoutJob::default();
    job.append(
        display_text(text).as_ref(),
        0.0,
        TextFormat { font_id, color, ..Default::default() },
    );
    job.wrap.max_width = width.max(1.0);
    job.wrap.max_rows = rows;
    job.wrap.break_anywhere = rows == 1;
    ui.painter().layout_job(job)
}

/// Where the buttons of a tile go: `[add, like]`, and the width they take from
/// the right edge.
fn button_rects(rect: Rect) -> ([Rect; 2], f32) {
    let step = GLYPH + BUTTON_GAP;
    let at = |column: f32| {
        let min = pos2(rect.right() - 4.0 - GLYPH - column * step, rect.center().y - GLYPH * 0.5);
        Rect::from_min_size(min, Vec2::splat(GLYPH))
    };
    ([at(1.0), at(0.0)], 4.0 + 2.0 * step)
}

/// Shows a tile inside `rect`. Without `actions` only the main click
/// exists. Buttons are there only while the tile is in use.
#[allow(clippy::too_many_arguments)]
pub fn show_tile(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    rect: Rect,
    id: Id,
    data: TileData<'_>,
    actions: Option<TileActions>,
) -> TileResponse {
    let ids = ["add", "like"].map(|name| id.with(name));
    let [add_id, like_id] = ids;
    // Read before `interact`: on the frame Tab arrives, it already hands the
    // focus on, and the buttons it should go to must exist this frame.
    let focus = ui.memory(|memory| memory.focused());
    let response = ui.interact(rect, id, Sense::click());
    let inner_focus = focus.is_some_and(|focused| focused == id || ids.contains(&focused));
    let hovered = response.hovered() || ui.rect_contains_pointer(rect);
    let active = judge::in_use(ui, id, hovered, inner_focus);
    let buttons = actions.is_some();
    let fade = if buttons { paint::transition(ui, id.with("buttons"), active) } else { 0.0 };
    // The buttons are there to be focused and clicked.
    let live = active || judge::tabbing_back(ui);

    let painter = ui.painter().clone();
    let surface = tokens.surface.to_color32();
    // A tile is barely lighter than the page and melts into it.
    paint::soft_fill(&painter, rect, 12.0, Color32::from_gray(0x0C));
    let hover = paint::transition(ui, id.with("hover"), active);
    paint::hover_fill(&painter, rect, 12.0, tokens, hover);
    let fill = surface;

    let mut left = rect.left() + 8.0;
    if let Some(rank) = data.rank {
        painter.text(
            pos2(left + 10.0, rect.center().y),
            egui::Align2::CENTER_CENTER,
            rank.to_string(),
            FontId::proportional(15.0),
            muted_text(tokens, fill),
        );
        left += 26.0;
    }
    let art = Rect::from_min_size(pos2(left, rect.center().y - 24.0), Vec2::splat(48.0));
    paint_artwork(&painter, art, images, ui.ctx(), data.artwork, tokens, ArtworkShape::Square);
    let disc = Rect::from_center_size(art.center(), Vec2::splat(32.0));
    if let Some(icon) = play_disc::face(ui.ctx(), data.current, active) {
        let hot = ui.rect_contains_pointer(disc);
        play_disc::paint(&painter, disc.center(), disc.width(), icon, hot, 1.0);
    }

    let ([add, like], cluster) = button_rects(rect);
    let liked = actions.is_some_and(|actions| actions.like == LikeState::Liked);
    // Text stops before the scrim; a liked song keeps its heart at rest.
    let taken = if active || fade > 0.0 {
        cluster + TEXT_GAP
    } else if liked {
        rect.right() - like.left()
    } else {
        0.0
    };
    let text_left = art.right() + 10.0;
    let text_width = rect.right() - taken.max(10.0) - text_left;
    let title_color = if data.current {
        accent_text(tokens, fill)
    } else if active {
        Color32::WHITE
    } else {
        text_color(tokens, fill)
    };
    let title = elided_weight(ui, data.title, (15.0, Weight::Medium), title_color, text_width, 1);
    let subtitle = elided(ui, data.subtitle, 13.5, muted_text(tokens, fill), text_width, 1);
    let height = title.size().y + 3.0 + subtitle.size().y;
    let top = rect.center().y - height * 0.5;
    let sub_top = top + title.size().y + 3.0;
    painter.galley(pos2(text_left, top), title, title_color);
    painter.galley(pos2(text_left, sub_top), subtitle, title_color);
    response.widget_info(|| {
        WidgetInfo::selected(Role::Button, true, data.current, data.name.to_owned())
    });

    let mut out = TileResponse::default();
    if fade > 0.0 || (buttons && live) {
        // The text stops short of them, so they need no shade: the tile's own
        // hover fill is behind.
        let look = Look::on_tile(tokens, fill);
        if let Some(actions) = actions {
            let like_label = if liked { "Remove like" } else { "Like" };
            out.add = judge::glyph(
                ui,
                add,
                add_id,
                Icon::Plus,
                look.plain,
                look,
                &format!("Add to playlist: {}", data.title),
                "Add to playlist",
                !actions.blocked,
                live,
                fade,
            );
            out.like = judge::glyph(
                ui,
                like,
                like_id,
                if liked { Icon::HeartFilled } else { Icon::Heart },
                look.plain,
                look,
                &format!("{like_label}: {}", data.title),
                like_label,
                !actions.blocked,
                live,
                fade,
            );
        }
    } else if let Some(actions) = actions.filter(|_| liked) {
        out.like = icon_button_at(
            ui,
            like,
            like_id,
            tokens,
            Icon::HeartFilled,
            &format!("Remove like: {}", data.title),
            true,
            !actions.blocked,
        )
        .clicked();
    }
    // Over the scrim, so the whole ring shows.
    if response.has_focus() {
        paint_focus_ring(&painter, rect.shrink(2.0), tokens);
    }
    let clicked = response.clicked() && !out.like && !out.add;
    // The middle of the playing song's cover pauses it.
    out.pause = clicked
        && data.current
        && response.interact_pointer_pos().is_some_and(|at| disc.contains(at));
    out.play = clicked && !out.pause;
    out.response = Some(response);
    out
}

#[cfg(test)]
mod button_tests {
    use super::*;
    use egui::vec2;

    #[test]
    fn playing_tile_has_no_accent_outline() {
        let ctx = egui::Context::default();
        let tokens = ThemeTokens::dark();
        let mut images = ArtworkStore::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 120.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(322.0, TILE_HEIGHT));
            show_tile(
                ui,
                &tokens,
                &mut images,
                rect,
                Id::unique("playing-tile"),
                TileData {
                    title: "Imaginal Disk",
                    subtitle: "Magdalena Bay",
                    artwork: None,
                    rank: None,
                    current: true,
                    name: "Imaginal Disk",
                },
                None,
            );
        });
        out.textures_delta.clear();
        let accent = tokens.accent.to_color32();
        fn has_accent_stroke(shape: &egui::Shape, accent: Color32) -> bool {
            match shape {
                egui::Shape::Rect(rect) => rect.stroke.width > 0.0 && rect.stroke.color == accent,
                egui::Shape::Vec(shapes) => shapes.iter().any(|s| has_accent_stroke(s, accent)),
                _ => false,
            }
        }
        assert!(
            !out.shapes.iter().any(|clipped| has_accent_stroke(&clipped.shape, accent)),
            "the playing tile still draws an accent outline"
        );
    }

    #[test]
    fn buttons_are_large_enough_apart_and_inside_the_tile() {
        for width in [270.0, 322.0, 500.0] {
            let tile = Rect::from_min_size(pos2(0.0, 0.0), vec2(width, TILE_HEIGHT));
            let ([add, like], cluster) = button_rects(tile);
            for rect in [add, like] {
                assert!(rect.width() >= 32.0 && tile.contains_rect(rect));
                assert!(rect.left() >= tile.right() - cluster);
            }
            assert!(!add.shrink(0.5).intersects(like));
        }
    }
}
