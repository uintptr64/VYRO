//! Artist page: hero, popular tracks and release shelves.

use egui::{Label, RichText, ScrollArea, Ui};
use ytm_api::{ArtistPage, LibraryTarget, Shelf};

use crate::UiAction;
use crate::pages::common::{
    Hero, action_row, blurb, empty_state, error_state, load_more_button, loading_hero_page,
    page_header,
};
use crate::pages::state::PagesState;
use crate::route::{LoadState, Route};
use crate::theme::ThemeTokens;
use crate::widgets::artwork::ArtworkShape;
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{ButtonKind, button};
use crate::widgets::icons::Icon;
use crate::widgets::shelf::show_shelf;
use crate::widgets::style::{muted_text, text_color};
use crate::widgets::track_row::{TrackRowOptions, show_track_row};

/// Renders the artist page for the given load state.
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    load: &LoadState<ArtistPage>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    match load {
        LoadState::Idle | LoadState::Loading => {
            loading_hero_page(ui, tokens, Hero::Artist);
        }
        LoadState::Failed(error) => {
            page_header(ui, tokens, "Artist", None);
            ui.add_space(8.0);
            actions.extend(error_state(ui, tokens, "artist", error));
        }
        LoadState::Ready(artist) => {
            ScrollArea::vertical().id_salt("artist-scroll").auto_shrink([false, false]).show(
                ui,
                |ui| {
                    let bg = tokens.background.to_color32();
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 18.0;
                        ui.vertical(|ui| {
                            crate::pages::common::hero_artwork(
                                ui,
                                tokens,
                                &mut state.images,
                                artist.artwork.as_ref(),
                                112.0,
                                ArtworkShape::Circle,
                                &format!("{} artist photo", artist.name),
                            );
                        });
                        ui.vertical(|ui| {
                            ui.add_space(4.0);
                            ui.add(
                                Label::new(
                                    RichText::new(display_text(&artist.name).as_ref())
                                        .size(29.0)
                                        .family(crate::widgets::fonts::face(
                                            ui.ctx(),
                                            crate::widgets::fonts::Weight::Bold,
                                        ))
                                        .color(text_color(tokens, bg)),
                                )
                                .wrap(),
                            );
                            if let Some(subscribers) = &artist.subscribers {
                                ui.label(
                                    RichText::new(display_text(subscribers).as_ref())
                                        .size(13.5)
                                        .color(muted_text(tokens, bg)),
                                );
                            }
                            if let Some(description) = &artist.description {
                                ui.add_space(4.0);
                                let blurb_text = blurb(description, 220);
                                ui.add(
                                    Label::new(
                                        RichText::new(display_text(&blurb_text).as_ref())
                                            .size(13.5)
                                            .color(muted_text(tokens, bg)),
                                    )
                                    .wrap(),
                                );
                            }
                            ui.add_space(10.0);
                            let play_enabled = !artist.top_tracks.is_empty();
                            let write_reason = crate::widgets::write_block::current(ui.ctx());
                            let writes_enabled = write_reason.is_none();
                            let row_actions = action_row(ui, |ui| {
                                let mut out = Vec::new();
                                let play = button(
                                    ui,
                                    tokens,
                                    "Play",
                                    Some(Icon::Play),
                                    ButtonKind::Primary,
                                    false,
                                    play_enabled,
                                    104.0,
                                );
                                if play.clicked()
                                    && let Some(first) = artist.top_tracks.first()
                                {
                                    out.push(UiAction::PlayTrack {
                                        video_id: first.video_id.clone(),
                                        playlist_id: None,
                                        queue_index: Some(0),
                                        as_video: false,
                                    });
                                }
                                let subscribe = button(
                                    ui,
                                    tokens,
                                    "Subscribe",
                                    Some(Icon::Plus),
                                    ButtonKind::Secondary,
                                    false,
                                    writes_enabled,
                                    120.0,
                                )
                                .with_hover_hint(
                                    (!writes_enabled).then_some(write_reason.as_deref()).flatten(),
                                );
                                if subscribe.clicked() {
                                    out.push(UiAction::SetLibrary {
                                        target: LibraryTarget::Artist {
                                            channel_id: artist.id.clone(),
                                        },
                                        add: true,
                                    });
                                }
                                out
                            });
                            actions.extend(row_actions);
                        });
                    });
                    ui.add_space(14.0);

                    if !artist.top_tracks.is_empty() {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Popular")
                                    .size(20.0)
                                    .family(crate::widgets::fonts::face(
                                        ui.ctx(),
                                        crate::widgets::fonts::Weight::Bold,
                                    ))
                                    .color(text_color(tokens, bg)),
                            );
                            let count_label = if artist.top_tracks.len() == 1 {
                                "1 track".to_owned()
                            } else {
                                format!("{} tracks", artist.top_tracks.len())
                            };
                            ui.label(
                                RichText::new(count_label).size(13.5).color(muted_text(tokens, bg)),
                            );
                        });
                        ui.add_space(4.0);
                        let force_row = state.force_menu_row;
                        let show_play_count = artist.top_tracks.iter().any(|track| {
                            track.play_count.as_ref().is_some_and(|c| !c.text.trim().is_empty())
                        });
                        for (index, track) in artist.top_tracks.iter().enumerate() {
                            let options = TrackRowOptions {
                                number: Some(index + 1),
                                playlist_id: None,
                                queue_index: None,
                                queue_len: None,
                                play_queue_index: Some(index),
                                source: None,
                                editable_playlist: None,
                                show_album: false,
                                show_artwork: true,
                                show_like: true,
                                is_current: now_playing_id == Some(track.video_id.as_str()),
                                current_paused: state.now_playing_paused,
                                not_interested: state.not_interested.contains(&track.video_id),
                                show_play_count,
                            };
                            let response = show_track_row(
                                ui,
                                tokens,
                                &mut state.images,
                                track,
                                &options,
                                force_row == Some(index),
                            );
                            if let Some(action) = response.action {
                                actions.push(action);
                            }
                            if let Some(target) = response.open_playlist_dialog {
                                state.add_to_playlist.open(target);
                            }
                            ui.add_space(2.0);
                        }
                        if let Some(action) =
                            load_more_button(ui, tokens, artist.continuation.as_ref())
                        {
                            actions.push(action);
                        }
                        ui.add_space(12.0);
                    }

                    let card_width = crate::pages::common::grid_metrics(ui.available_width()).1;
                    for (title, items) in [
                        ("Albums", &artist.albums),
                        ("Singles & EPs", &artist.singles),
                        ("Related artists", &artist.related),
                    ] {
                        if items.is_empty() {
                            continue;
                        }
                        let shelf = Shelf {
                            title: title.to_owned(),
                            subtitle: None,
                            items: items.clone(),
                            continuation: None,
                        };
                        let response = show_shelf(
                            ui,
                            tokens,
                            &mut state.images,
                            &shelf,
                            now_playing_id,
                            card_width,
                        );
                        actions.extend(response.actions);
                        ui.add_space(12.0);
                    }

                    if artist.top_tracks.is_empty()
                        && artist.albums.is_empty()
                        && artist.singles.is_empty()
                        && artist.related.is_empty()
                    {
                        actions.extend(empty_state(
                            ui,
                            tokens,
                            Icon::Artist,
                            "No music yet",
                            "This artist doesn't have any tracks or releases here.",
                            Some(("Browse home", Icon::Home, UiAction::Navigate(Route::Home))),
                        ));
                    }
                    ui.add_space(10.0);
                },
            );
        }
    }
    actions
}
