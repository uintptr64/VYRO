//! Horizontal virtualized shelf of artwork cards.

use egui::{Align, Layout, Rect, RichText, ScrollArea, Sense, Ui, UiBuilder, pos2, vec2};
use ytm_api::{MediaItem, Shelf};

use crate::UiAction;
use crate::artwork_prefetch::look_ahead;
use crate::images::{ArtworkRequest, ArtworkStore};
use crate::theme::ThemeTokens;
use crate::view_model::{home_media_card_key, home_shelf_key};
use crate::widgets::add_to_playlist::PlaylistDialogTarget;
use crate::widgets::bidi::display_text;
use crate::widgets::card::{CardOptions, card_height, show_card, visible_card_range};
use crate::widgets::context_menu::{show_home_card_menu, show_home_shelf_menu};
use crate::widgets::controls::{section_heading, section_heading_response};
use crate::widgets::style::{muted_text, panel_frame};
use crate::widgets::tile::TileActions;

/// Outcome of rendering a shelf.
#[derive(Debug, Clone, Default)]
pub struct ShelfResponse {
    /// Actions emitted by visible cards.
    pub actions: Vec<UiAction>,
    /// Add-to-playlist request (reserved for card menus; currently `None`).
    pub open_playlist_dialog: Option<PlaylistDialogTarget>,
    /// Index of the card whose heart was activated.
    pub like: Option<usize>,
    /// Index of the card whose add-to-playlist button was activated.
    pub add: Option<usize>,
}

/// Horizontal gap between cards.
pub const SHELF_GAP: f32 = 14.0;

/// Shows a titled horizontal shelf, requesting artwork only for visible cards.
pub fn show_shelf(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    shelf: &Shelf,
    now_playing_id: Option<&str>,
    card_width: f32,
) -> ShelfResponse {
    show_shelf_impl(ui, tokens, images, shelf, now_playing_id, card_width, None, false)
}

/// Like and add buttons for a card, when it should have them.
pub type QuickActions<'a> = &'a dyn Fn(&MediaItem) -> Option<TileActions>;

/// [`show_shelf`] with quick actions on playable covers.
#[allow(clippy::too_many_arguments)]
pub fn show_shelf_with(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    shelf: &Shelf,
    now_playing_id: Option<&str>,
    card_width: f32,
    quick: Option<QuickActions<'_>>,
) -> ShelfResponse {
    show_shelf_impl(ui, tokens, images, shelf, now_playing_id, card_width, quick, true)
}

#[allow(clippy::too_many_arguments)]
fn show_shelf_impl(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    shelf: &Shelf,
    now_playing_id: Option<&str>,
    card_width: f32,
    quick: Option<QuickActions<'_>>,
    home_menu: bool,
) -> ShelfResponse {
    let mut response = ShelfResponse::default();
    if home_menu {
        let heading = section_heading_response(ui, tokens, &shelf.title, shelf.subtitle.as_deref());
        crate::probe_record!(
            ui.ctx(),
            "main",
            &format!("home.shelf.{}", home_shelf_key(&shelf.title)),
            heading.rect,
            heading.has_focus()
        );
        if let Some(action) = show_home_shelf_menu(&heading, tokens, &home_shelf_key(&shelf.title))
        {
            response.actions.push(action);
        }
    } else {
        section_heading(ui, tokens, &shelf.title, shelf.subtitle.as_deref());
    }
    ui.add_space(6.0);
    if shelf.items.is_empty() {
        ui.label(
            RichText::new("Nothing here yet")
                .size(13.5)
                .color(muted_text(tokens, tokens.background.to_color32())),
        );
        ui.add_space(4.0);
        return response;
    }
    let height = card_height(card_width);
    let count = shelf.items.len();
    let total_width = count as f32 * card_width + (count.saturating_sub(1)) as f32 * SHELF_GAP;
    let mut visible_prefetch = Vec::new();
    let mut seen = (0, 0);
    ScrollArea::horizontal()
        .id_salt(("shelf", shelf.title.as_str()))
        .auto_shrink([false, true])
        .show_viewport(ui, |ui, viewport| {
            let (canvas, _) =
                ui.allocate_exact_size(vec2(total_width, height + 4.0), Sense::hover());
            let origin = canvas.min;
            let range =
                visible_card_range(viewport.min.x, viewport.max.x, card_width, SHELF_GAP, count);
            crate::widgets::virtual_list::bump_cards(range.len());
            seen = (range.start, range.end);
            for index in range {
                let item = &shelf.items[index];
                let rect = Rect::from_min_size(
                    pos2(origin.x + index as f32 * (card_width + SHELF_GAP), origin.y),
                    vec2(card_width, height),
                );
                let card = ui
                    .scope_builder(
                        UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::LEFT)),
                        |ui| {
                            ui.push_id(("shelf-card", shelf.title.as_str(), index), |ui| {
                                let current = now_playing_id.is_some_and(|id| {
                                    item.playable_video_id() == Some(id) || item.id == id
                                });
                                show_card(
                                    ui,
                                    tokens,
                                    images,
                                    item,
                                    CardOptions {
                                        width: card_width,
                                        show_subtitle: true,
                                        is_current: current,
                                        quick: quick.and_then(|quick| quick(item)),
                                    },
                                )
                            })
                            .inner
                        },
                    )
                    .inner;
                if let Some(action) = card.action {
                    response.actions.push(action);
                }
                if let Some(route) = card.prefetch {
                    response.actions.push(UiAction::PrefetchRoute { route });
                }
                if let Some(route) = card.visible_prefetch {
                    visible_prefetch.push(route);
                }
                if card.like {
                    response.like = Some(index);
                }
                if card.add {
                    response.add = Some(index);
                }
                if home_menu
                    && let Some(card_response) = card.response.as_ref()
                    && let Some(action) = show_home_card_menu(
                        card_response,
                        tokens,
                        &home_media_card_key(item),
                        item.playable_video_id(),
                    )
                {
                    response.actions.push(action);
                }
            }
        });
    look_ahead(ui, images, ("shelf", shelf.title.as_str()), seen, count, |index| {
        let url = shelf.items[index].artwork.as_ref()?.url_str()?;
        Some(ArtworkRequest::new(url, [card_width, card_width]))
    });
    if !visible_prefetch.is_empty() {
        response.actions.push(UiAction::PrefetchVisible { routes: visible_prefetch });
    }
    response
}

/// Renders a wrapping card grid from a list of items (library/search album grids).
pub fn show_card_grid(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    items: &[MediaItem],
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    if items.is_empty() {
        return actions;
    }
    let avail = ui.available_width().max(160.0);
    let min_card = if avail < 520.0 { 128.0 } else { 150.0 };
    let columns = ((avail + SHELF_GAP) / (min_card + SHELF_GAP)).floor().max(1.0) as usize;
    let card_width = ((avail - SHELF_GAP * (columns.saturating_sub(1) as f32)) / columns as f32)
        .floor()
        .clamp(96.0, 190.0);
    let mut visible_prefetch = Vec::new();
    for row in items.chunks(columns) {
        crate::widgets::virtual_list::bump_cards(row.len());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = SHELF_GAP;
            for (index, item) in row.iter().enumerate() {
                ui.push_id(("grid-card", item.id.as_str(), index), |ui| {
                    let current = now_playing_id
                        .is_some_and(|id| item.playable_video_id() == Some(id) || item.id == id);
                    let card = show_card(
                        ui,
                        tokens,
                        images,
                        item,
                        CardOptions {
                            width: card_width,
                            show_subtitle: true,
                            is_current: current,
                            quick: None,
                        },
                    );
                    if let Some(action) = card.action {
                        actions.push(action);
                    }
                    if let Some(route) = card.prefetch {
                        actions.push(UiAction::PrefetchRoute { route });
                    }
                    if let Some(route) = card.visible_prefetch {
                        visible_prefetch.push(route);
                    }
                });
            }
        });
        ui.add_space(10.0);
    }
    if !visible_prefetch.is_empty() {
        actions.push(UiAction::PrefetchVisible { routes: visible_prefetch });
    }
    actions
}

/// A framed empty placeholder used by grid/list pages.
pub fn empty_card(ui: &mut Ui, tokens: &ThemeTokens, text: &str) {
    panel_frame(tokens, 14).show(ui, |ui| {
        ui.set_min_height(74.0);
        ui.centered_and_justified(|ui| {
            ui.label(
                RichText::new(display_text(text).as_ref())
                    .size(14.0)
                    .color(muted_text(tokens, tokens.surface.to_color32())),
            );
        });
    });
}
