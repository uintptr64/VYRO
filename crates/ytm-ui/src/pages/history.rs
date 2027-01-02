//! Listening history grouped by date, virtualized and signed-out aware.

use egui::{RichText, Ui};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use ytm_api::{AccountState, HistoryPage, Track};

use crate::UiAction;
use crate::pages::common::{
    empty_state, error_state, heading_row, load_more_button, loading_list, page_header,
    signed_out_state,
};
use crate::pages::state::{PagesState, page_data_key};
use crate::route::{LoadState, Route};
use crate::theme::ThemeTokens;
use crate::widgets::bidi::display_text;
use crate::widgets::icons::Icon;
use crate::widgets::skeleton::Skeleton;
use crate::widgets::style::{muted_text, text_color};
use crate::widgets::track_row::{TRACK_ROW_HEIGHT, TrackRowOptions, show_track_row};
use crate::widgets::virtual_list::{self, show_rows_layout};

enum HistoryRow<'a> {
    Group { title: &'a str, count: usize },
    Track(&'a Track),
}

fn history_row_at<'a>(history: &'a HistoryPage, index: usize) -> Option<HistoryRow<'a>> {
    let mut remaining = index;
    for group in &history.groups {
        let group_rows = 1 + group.tracks.len();
        if remaining < group_rows {
            if remaining == 0 {
                return Some(HistoryRow::Group { title: &group.title, count: group.tracks.len() });
            }
            return group.tracks.get(remaining - 1).map(HistoryRow::Track);
        }
        remaining -= group_rows;
    }
    None
}

/// Renders the history page.
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    load: &LoadState<HistoryPage>,
    account: &AccountState,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    page_header(ui, tokens, "History", Some("Recently played tracks"));
    ui.add_space(6.0);
    if let AccountState::SignedOut = account {
        actions.extend(signed_out_state(ui, tokens, false));
        return actions;
    }
    if let AccountState::Expired = account {
        actions.extend(signed_out_state(ui, tokens, true));
        return actions;
    }
    match load {
        LoadState::Idle | LoadState::Loading => {
            // The count line and the first day's heading, then its songs.
            let sk = Skeleton::begin(ui, tokens, "history-head");
            heading_row(ui, |ui| sk.line(ui, 46.0, 13.5));
            ui.add_space(4.0);
            let (heading, _) = ui
                .allocate_exact_size(egui::vec2(ui.available_width(), 36.0), egui::Sense::hover());
            sk.bar(ui.painter(), heading.left(), heading.top() + 16.0, 66.0, 17.0);
            loading_list(ui, tokens, 7);
        }
        LoadState::Failed(error) => {
            actions.extend(error_state(ui, tokens, "history", error));
        }
        LoadState::Ready(history) => {
            let mut key_hasher = DefaultHasher::new();
            history.groups.as_ptr().addr().hash(&mut key_hasher);
            history.groups.len().hash(&mut key_hasher);
            for group in &history.groups {
                group.title.as_ptr().addr().hash(&mut key_hasher);
                group.title.len().hash(&mut key_hasher);
                group.tracks.len().hash(&mut key_hasher);
            }
            let layout_changed = state.history_layout.begin(key_hasher.finish());
            let mut total_tracks = 0usize;
            for group in &history.groups {
                total_tracks += group.tracks.len();
                if layout_changed {
                    state.history_layout.push_height(36.0);
                    for _ in &group.tracks {
                        state.history_layout.push_height(TRACK_ROW_HEIGHT + 2.0);
                    }
                }
            }
            if layout_changed {
                state.history_layout.finish(0.0);
            }
            if total_tracks == 0 {
                actions.extend(empty_state(
                    ui,
                    tokens,
                    Icon::History,
                    "No listening history yet",
                    "Tracks you play on YouTube Music will show up here.",
                    Some(("Browse home", Icon::Home, UiAction::Navigate(Route::Home))),
                ));
                return actions;
            }
            let page_key =
                page_data_key(history.groups.as_ptr() as usize, history.groups.len(), None);
            heading_row(ui, |ui| {
                ui.label(
                    RichText::new(format!(
                        "{total_tracks} {}",
                        if total_tracks == 1 { "play" } else { "plays" }
                    ))
                    .size(13.5)
                    .color(muted_text(tokens, tokens.background.to_color32())),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(action) =
                        load_more_button(ui, tokens, history.continuation.as_ref())
                    {
                        state.mark_load_more_requested(history.continuation.as_ref(), page_key);
                        actions.push(action);
                    }
                });
            });
            ui.add_space(4.0);
            let force_row = state.force_menu_row;
            let show_play_count =
                history.groups.iter().flat_map(|group| &group.tracks).any(|track| {
                    track.play_count.as_ref().is_some_and(|c| !c.text.trim().is_empty())
                });
            let PagesState { images, add_to_playlist, history_layout, .. } = state;
            let bg = tokens.background.to_color32();
            let _ = show_rows_layout(ui, "history-list", history_layout, |row_ui, index, _rect| {
                match history_row_at(history, index) {
                    Some(HistoryRow::Group { title, count }) => {
                        row_ui.add_space(4.0);
                        row_ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(display_text(title).as_ref())
                                    .size(17.0)
                                    .family(crate::widgets::fonts::face(
                                        ui.ctx(),
                                        crate::widgets::fonts::Weight::SemiBold,
                                    ))
                                    .color(text_color(tokens, bg)),
                            );
                            ui.label(
                                RichText::new(format!("{count}"))
                                    .size(13.0)
                                    .color(muted_text(tokens, bg)),
                            );
                        });
                    }
                    Some(HistoryRow::Track(track)) => {
                        let response = show_track_row(
                            row_ui,
                            tokens,
                            images,
                            track,
                            &TrackRowOptions {
                                number: None,
                                playlist_id: None,
                                queue_index: None,
                                queue_len: None,
                                play_queue_index: None,
                                source: None,
                                editable_playlist: None,
                                show_album: true,
                                show_artwork: true,
                                show_like: true,
                                is_current: now_playing_id == Some(track.video_id.as_str()),
                                current_paused: state.now_playing_paused,
                                not_interested: state.not_interested.contains(&track.video_id),
                                show_play_count,
                            },
                            force_row == Some(index),
                        );
                        if let Some(action) = response.action {
                            actions.push(action);
                        }
                        if let Some(target) = response.open_playlist_dialog {
                            add_to_playlist.open(target);
                        }
                    }
                    None => {}
                }
            });
            if let Some(action) = state.auto_load_more(
                virtual_list::consume_near_end(ui.ctx()),
                history.continuation.as_ref(),
                page_key,
            ) {
                actions.push(action);
            }
        }
    }
    actions
}
