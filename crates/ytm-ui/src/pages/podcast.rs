//! Podcast page: a show (or a list of episodes) with its cover, description and
//! episode rows.

use egui::{Label, Rect, RichText, Sense, Ui, UiBuilder, vec2};
use ytm_api::{EpisodeInfo, LibraryTarget, PlaylistPage, Track};

use crate::UiAction;
use crate::pages::common::{
    Hero, blurb, empty_state, error_state, heading_row, hero_artwork, load_more_button,
    loading_hero_page, page_header,
};
use crate::pages::state::{PagesState, page_data_key};
use crate::route::LoadState;
use crate::theme::ThemeTokens;
use crate::widgets::artwork::{ArtworkShape, show_artwork};
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{ButtonKind, button, icon_button};
use crate::widgets::icons::Icon;
use crate::widgets::style::{accent_text, muted_text, text_color};
use crate::widgets::virtual_list;

const ROW_HEIGHT: f32 = 76.0;
const SHORT_DESCRIPTION: usize = 180;

/// Whether the playlist route shows a podcast: a show by its id, or a list
/// that holds nothing but episodes.
pub(crate) fn is_podcast(id: &str, load: &LoadState<PlaylistPage>) -> bool {
    id.starts_with("MPSP")
        || matches!(load, LoadState::Ready(page) if !page.editable
        && page.podcast.as_ref().is_some_and(|p| {
            !p.episodes.is_empty() && p.episodes.len() == page.tracks.len()
        }))
}

/// Renders the podcast page for the given load state.
pub(crate) fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    load: &LoadState<PlaylistPage>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let page = match load {
        LoadState::Idle | LoadState::Loading => {
            loading_hero_page(ui, tokens, Hero::Podcast);
            return actions;
        }
        LoadState::Failed(error) => {
            page_header(ui, tokens, "Podcast", None);
            ui.add_space(8.0);
            return error_state(ui, tokens, "podcast", error);
        }
        LoadState::Ready(page) => page,
    };
    // A show has its own list id; another episode list is played as itself.
    let list = match page.podcast.as_ref().map(|p| p.playlist_id.as_str()) {
        Some(id) if !id.is_empty() => id.to_owned(),
        _ => page.id.clone(),
    };
    let play = |track: &Track, index: usize| UiAction::PlayTrack {
        video_id: track.video_id.clone(),
        playlist_id: Some(list.clone()),
        queue_index: Some(index),
        as_video: false,
    };
    header(ui, tokens, state, page, &list, &play, &mut actions);

    let bg = tokens.background.to_color32();
    let key = page_data_key(page.tracks.as_ptr() as usize, page.tracks.len(), Some(&page.id));
    ui.add_space(10.0);
    heading_row(ui, |ui| {
        ui.label(
            RichText::new("Episodes")
                .size(17.5)
                .family(crate::widgets::fonts::face(
                    ui.ctx(),
                    crate::widgets::fonts::Weight::SemiBold,
                ))
                .color(text_color(tokens, bg)),
        );
        let skipped = page.podcast.as_ref().map_or(0, |p| p.skipped);
        if skipped > 0 {
            let note = if skipped == 1 {
                "1 episode couldn't be read".to_owned()
            } else {
                format!("{skipped} episodes couldn't be read")
            };
            ui.label(RichText::new(note).size(13.0).color(muted_text(tokens, bg)));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(action) = load_more_button(ui, tokens, page.continuation.as_ref()) {
                state.mark_load_more_requested(page.continuation.as_ref(), key);
                actions.push(action);
            }
        });
    });
    ui.add_space(4.0);
    if page.tracks.is_empty() {
        actions.extend(empty_state(
            ui,
            tokens,
            Icon::Playlist,
            "No episodes yet",
            "This podcast has no episodes to play right now.",
            Some(("Refresh", Icon::Retry, UiAction::Refresh)),
        ));
        return actions;
    }
    let episodes = page.podcast.as_ref().map(|p| p.episodes.as_slice()).unwrap_or_default();
    let _ = virtual_list::show_uniform_rows(
        ui,
        "podcast-episodes",
        ROW_HEIGHT,
        page.tracks.len(),
        4.0,
        |ui, index, rect| {
            let track = &page.tracks[index];
            // Rows and details are filled together; the id check covers a
            // list that mixes songs and episodes.
            let info = episodes
                .get(index)
                .filter(|e| e.video_id == track.video_id)
                .or_else(|| episodes.iter().find(|e| e.video_id == track.video_id));
            let current = now_playing_id == Some(track.video_id.as_str());
            row(ui, tokens, state, rect, track, info, current, &play(track, index), &mut actions);
        },
    );
    if let Some(action) = state.auto_load_more(
        virtual_list::consume_near_end(ui.ctx()),
        page.continuation.as_ref(),
        key,
    ) {
        actions.push(action);
    }
    actions
}

fn header(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    page: &PlaylistPage,
    list: &str,
    play: &dyn Fn(&Track, usize) -> UiAction,
    actions: &mut Vec<UiAction>,
) {
    let bg = tokens.background.to_color32();
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 18.0;
        hero_artwork(
            ui,
            tokens,
            &mut state.images,
            page.artwork.as_ref(),
            152.0,
            ArtworkShape::Square,
            &format!("{} podcast cover", page.title),
        );
        ui.vertical(|ui| {
            ui.label(
                RichText::new("PODCAST")
                    .size(13.0)
                    .family(crate::widgets::fonts::face(
                        ui.ctx(),
                        crate::widgets::fonts::Weight::SemiBold,
                    ))
                    .color(muted_text(tokens, bg)),
            );
            let title = RichText::new(display_text(&page.title).as_ref())
                .size(28.0)
                .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
                .color(text_color(tokens, bg));
            ui.add(Label::new(title).wrap());
            if let Some(author) = &page.author {
                let author = RichText::new(display_text(author).as_ref())
                    .size(14.0)
                    .color(text_color(tokens, bg));
                ui.add(Label::new(author).wrap());
            }
            if let Some(description) = &page.description {
                ui.add_space(3.0);
                let open = state.description_open.as_deref() == Some(page.id.as_str());
                let text = |value: &str| {
                    Label::new(
                        RichText::new(display_text(value).as_ref())
                            .size(13.0)
                            .color(muted_text(tokens, bg)),
                    )
                    .wrap()
                };
                if open {
                    egui::ScrollArea::vertical()
                        .id_salt("podcast-description")
                        .max_height(140.0)
                        .show(ui, |ui| ui.add(text(description)));
                } else {
                    ui.add(text(&blurb(description, SHORT_DESCRIPTION)));
                }
                if description.trim().chars().count() > SHORT_DESCRIPTION
                    && ui.link(if open { "Show less" } else { "Show more" }).clicked()
                {
                    state.description_open = (!open).then(|| page.id.clone());
                }
            }
            ui.add_space(9.0);
            ui.horizontal(|ui| {
                let first = button(
                    ui,
                    tokens,
                    "Play",
                    Some(Icon::Play),
                    ButtonKind::Primary,
                    false,
                    !page.tracks.is_empty(),
                    102.0,
                );
                if first.clicked()
                    && let Some(track) = page.tracks.first()
                {
                    actions.push(play(track, 0));
                }
                // Only a show can be saved.
                if page.id.starts_with("MPSP") {
                    let reason = crate::widgets::write_block::current(ui.ctx());
                    let save = button(
                        ui,
                        tokens,
                        if page.in_library { "Saved" } else { "Save" },
                        Some(if page.in_library { Icon::Check } else { Icon::Plus }),
                        ButtonKind::Secondary,
                        page.in_library,
                        reason.is_none(),
                        106.0,
                    )
                    .with_hover_hint(reason.as_deref());
                    if save.clicked() {
                        actions.push(UiAction::SetLibrary {
                            target: LibraryTarget::Playlist { playlist_id: list.to_owned() },
                            add: !page.in_library,
                        });
                    }
                }
            });
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn row(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    rect: Rect,
    track: &Track,
    info: Option<&EpisodeInfo>,
    current: bool,
    play: &UiAction,
    actions: &mut Vec<UiAction>,
) {
    let bg = tokens.background.to_color32();
    let response = ui.interact(
        rect,
        ui.scope_id().with(("episode", &track.video_id, rect.top() as i64)),
        Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Play {}", track.title))
    });
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("podcast.episode.{}", track.video_id),
        rect,
        response.has_focus()
    );
    if current || response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 8.0, tokens.surface_alt.to_color32());
    }
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(rect.shrink2(vec2(8.0, 8.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 12.0;
    show_artwork(
        &mut child,
        &mut state.images,
        track.artwork.as_ref(),
        vec2(60.0, 60.0),
        tokens,
        Sense::hover(),
        ArtworkShape::Square,
        Some(&format!("{} cover", track.title)),
    );
    let queue_width = 40.0;
    let width = (child.available_width() - queue_width).max(0.0);
    child.allocate_ui_with_layout(
        vec2(width, 60.0),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 2.0;
            let line = |ui: &mut Ui, text: &str, size: f32, color: egui::Color32| {
                let text = RichText::new(display_text(text).as_ref()).size(size).color(color);
                ui.add(Label::new(text).truncate().selectable(false));
            };
            let color = if current { accent_text(tokens, bg) } else { text_color(tokens, bg) };
            line(ui, &track.title, 15.0, color);
            if let Some(info) = info {
                let mut meta: Vec<String> =
                    [&info.date, &info.length].into_iter().flatten().cloned().collect();
                match info.progress_percent {
                    Some(100) => meta.push("Played".to_owned()),
                    Some(percent) if percent > 0 => meta.push(format!("{percent}% played")),
                    _ => {}
                }
                line(ui, &meta.join(" · "), 13.0, muted_text(tokens, bg));
                if let Some(description) = &info.description {
                    let first = description.split_whitespace().collect::<Vec<_>>().join(" ");
                    line(ui, &blurb(&first, 240), 13.0, muted_text(tokens, bg));
                }
            }
        },
    );
    let queue = icon_button(&mut child, tokens, Icon::Plus, "Add to queue", false, true, 30.0);
    let add = || UiAction::QueueAdd { video_id: track.video_id.clone() };
    if queue.clicked() {
        actions.push(add());
    } else if response.clicked() {
        actions.push(play.clone());
    }
    response.context_menu(|ui| {
        if ui.button("Play").clicked() {
            actions.push(play.clone());
            ui.close();
        }
        if ui.button("Add to queue").clicked() {
            actions.push(add());
            ui.close();
        }
    });
}
