//! Explore landing and detail pages: navigation tiles, mood/genre chips and
//! shelves of new releases, charts and mood playlists.

use egui::{ScrollArea, Ui};
use ytm_api::{ExploreLink, ExplorePage};

use crate::UiAction;
use crate::pages::common::{empty_state, error_state, loading_explore, page_header};
use crate::pages::home::home_card_width;
use crate::pages::state::PagesState;
use crate::route::{LoadState, Route};
use crate::theme::ThemeTokens;
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{ButtonKind, button, chip_button, section_heading};
use crate::widgets::icons::Icon;
use crate::widgets::shelf::{show_card_grid, show_shelf};

fn link_icon(link: &ExploreLink) -> Icon {
    if link.browse_id.contains("new_releases") {
        Icon::Album
    } else if link.browse_id.contains("charts") || link.title.to_ascii_lowercase().contains("chart")
    {
        Icon::Equalizer
    } else if link.browse_id.contains("moods_and_genres") {
        Icon::Playlist
    } else if link.title.to_ascii_lowercase().contains("release") {
        Icon::Album
    } else {
        Icon::Playlist
    }
}

fn link_action(link: &ExploreLink) -> UiAction {
    UiAction::Navigate(Route::ExploreDetail {
        browse_id: link.browse_id.clone(),
        params: link.params.clone(),
        title: link.title.clone(),
    })
}

fn show_links(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    links: &[ExploreLink],
    prominent: bool,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
        for link in links {
            let shown = display_text(&link.title);
            let clicked = if prominent {
                button(
                    ui,
                    tokens,
                    shown.as_ref(),
                    Some(link_icon(link)),
                    ButtonKind::Secondary,
                    false,
                    true,
                    0.0,
                )
                .clicked()
            } else {
                chip_button(ui, tokens, shown.as_ref(), false, true).clicked()
            };
            if clicked {
                actions.push(link_action(link));
            }
        }
    });
    actions
}

/// Renders the Explore landing page or one of its detail pages.
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    route: &Route,
    load: &LoadState<ExplorePage>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let card_width = home_card_width(ui);
    let fallback_title = match route {
        Route::ExploreDetail { title, .. } if !title.trim().is_empty() => title.as_str(),
        _ => "Explore",
    };
    match load {
        LoadState::Idle | LoadState::Loading => {
            let subtitle = matches!(route, Route::Explore)
                .then_some("New releases, charts and moods & genres from YouTube Music");
            ScrollArea::vertical().id_salt("explore-loading").auto_shrink([false, false]).show(
                ui,
                |ui| {
                    page_header(ui, tokens, fallback_title, subtitle);
                    loading_explore(ui, tokens, card_width);
                },
            );
        }
        LoadState::Failed(error) => {
            page_header(ui, tokens, fallback_title, None);
            ui.add_space(8.0);
            actions.extend(error_state(ui, tokens, "explore", error));
        }
        LoadState::Ready(page) => {
            let title =
                if page.title.trim().is_empty() { fallback_title } else { page.title.as_str() };
            ScrollArea::vertical().id_salt("explore-scroll").auto_shrink([false, false]).show(
                ui,
                |ui| {
                    let subtitle = if matches!(route, Route::Explore) {
                        Some("New releases, charts and moods & genres from YouTube Music")
                    } else {
                        None
                    };
                    page_header(ui, tokens, title, subtitle);
                    ui.add_space(10.0);
                    if !page.navigation.is_empty() {
                        actions.extend(show_links(ui, tokens, &page.navigation, true));
                        ui.add_space(12.0);
                    }
                    if !page.categories.is_empty() {
                        let categories_heading = if matches!(route, Route::Explore) {
                            "Moods & genres"
                        } else {
                            "Categories"
                        };
                        section_heading(ui, tokens, categories_heading, None);
                        ui.add_space(4.0);
                        actions.extend(show_links(ui, tokens, &page.categories, false));
                        ui.add_space(12.0);
                    }
                    for shelf in &page.shelves {
                        if shelf.items.is_empty() {
                            continue;
                        }
                        if shelf.title.trim().is_empty() {
                            actions.extend(show_card_grid(
                                ui,
                                tokens,
                                &mut state.images,
                                &shelf.items,
                                now_playing_id,
                            ));
                        } else {
                            let response = show_shelf(
                                ui,
                                tokens,
                                &mut state.images,
                                shelf,
                                now_playing_id,
                                card_width,
                            );
                            actions.extend(response.actions);
                            ui.add_space(14.0);
                        }
                    }
                    if page.navigation.is_empty()
                        && page.categories.is_empty()
                        && page.shelves.iter().all(|shelf| shelf.items.is_empty())
                    {
                        actions.extend(empty_state(
                            ui,
                            tokens,
                            Icon::Search,
                            "Nothing to explore yet",
                            "YouTube Music didn't send anything for Explore. Refresh to try again.",
                            Some(("Refresh", Icon::Retry, UiAction::Refresh)),
                        ));
                    }
                    ui.add_space(12.0);
                },
            );
        }
    }
    actions
}
