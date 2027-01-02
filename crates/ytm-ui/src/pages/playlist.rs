//! Playlist page: cover hero, actions and virtualized editable track list.

use egui::{Label, RichText, Ui};
use ytm_api::{LibraryTarget, LikeState, LikeTarget, PlaylistPage};

use crate::UiAction;
use crate::pages::common::{
    Hero, TrackListOptions, action_row, blurb, count_duration_label, empty_state, error_state,
    heading_row, hero_artwork, loading_hero_page, page_header, render_track_list,
};
use crate::pages::state::{PagesState, page_data_key};
use crate::route::LoadState;
use crate::theme::ThemeTokens;
use crate::widgets::artwork::ArtworkShape;
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{ButtonKind, button, icon_button};
use crate::widgets::icons::Icon;
use crate::widgets::style::{muted_text, text_color};
use crate::widgets::virtual_list;

/// Renders the playlist page for the given load state.
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    load: &LoadState<PlaylistPage>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    match load {
        LoadState::Idle | LoadState::Loading => {
            loading_hero_page(ui, tokens, Hero::Collection);
        }
        LoadState::Failed(error) => {
            page_header(ui, tokens, "Playlist", None);
            ui.add_space(8.0);
            actions.extend(error_state(ui, tokens, "playlist", error));
        }
        LoadState::Ready(playlist) => {
            let can_edit =
                playlist.editable && playlist.id != "LM" && !playlist.id.starts_with("RD");
            let bg = tokens.background.to_color32();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 18.0;
                hero_artwork(
                    ui,
                    tokens,
                    &mut state.images,
                    playlist.artwork.as_ref(),
                    152.0,
                    ArtworkShape::Square,
                    &format!("{} playlist cover", playlist.title),
                );
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("PLAYLIST")
                            .size(13.0)
                            .family(crate::widgets::fonts::face(
                                ui.ctx(),
                                crate::widgets::fonts::Weight::SemiBold,
                            ))
                            .color(muted_text(tokens, bg)),
                    );
                    let shown_title = display_text(&playlist.title);
                    ui.add(
                        Label::new(
                            RichText::new(shown_title.as_ref())
                                .size(28.0)
                                .family(crate::widgets::fonts::face(
                                    ui.ctx(),
                                    crate::widgets::fonts::Weight::Bold,
                                ))
                                .color(text_color(tokens, bg)),
                        )
                        .wrap(),
                    );
                    if let Some(author) = &playlist.author {
                        ui.add(
                            Label::new(
                                RichText::new(display_text(author).as_ref())
                                    .size(14.0)
                                    .color(text_color(tokens, bg)),
                            )
                            .wrap(),
                        );
                    }
                    let mut meta =
                        count_duration_label(playlist.track_count, playlist.duration_secs);
                    if let Some(count) = &playlist.play_count {
                        let text = count.text.trim();
                        if !text.is_empty() {
                            meta.push_str(" · ");
                            meta.push_str(text);
                        }
                    }
                    ui.label(RichText::new(meta).size(13.0).color(muted_text(tokens, bg)));
                    if let Some(description) = &playlist.description {
                        ui.add_space(3.0);
                        let blurb_text = blurb(description, 180);
                        ui.add(
                            Label::new(
                                RichText::new(display_text(&blurb_text).as_ref())
                                    .size(13.0)
                                    .color(muted_text(tokens, bg)),
                            )
                            .wrap(),
                        );
                    }
                    ui.add_space(9.0);
                    let write_reason = crate::widgets::write_block::current(ui.ctx());
                    let writes_enabled = write_reason.is_none();
                    let mut confirm_delete = false;
                    let button_actions = action_row(ui, |ui| {
                        let mut out = Vec::new();
                        let play = button(
                            ui,
                            tokens,
                            "Play",
                            Some(Icon::Play),
                            ButtonKind::Primary,
                            false,
                            !playlist.tracks.is_empty(),
                            102.0,
                        );
                        if play.clicked()
                            && let Some(first) = playlist.tracks.first()
                        {
                            out.push(UiAction::PlayTrack {
                                video_id: first.video_id.clone(),
                                playlist_id: Some(playlist.id.clone()),
                                queue_index: Some(0),
                                as_video: false,
                            });
                        }
                        let save = button(
                            ui,
                            tokens,
                            if playlist.in_library { "Saved" } else { "Save" },
                            Some(if playlist.in_library { Icon::Check } else { Icon::Plus }),
                            ButtonKind::Secondary,
                            playlist.in_library,
                            writes_enabled,
                            106.0,
                        )
                        .with_hover_hint(
                            (!writes_enabled).then_some(write_reason.as_deref()).flatten(),
                        );
                        if save.clicked() {
                            out.push(UiAction::SetLibrary {
                                target: LibraryTarget::Playlist {
                                    playlist_id: playlist.id.clone(),
                                },
                                add: !playlist.in_library,
                            });
                        }
                        let liked = playlist.like == LikeState::Liked;
                        let like = icon_button(
                            ui,
                            tokens,
                            if liked { Icon::HeartFilled } else { Icon::Heart },
                            if liked { "Remove playlist like" } else { "Like playlist" },
                            liked,
                            writes_enabled,
                            34.0,
                        )
                        .with_hover_hint(
                            (!writes_enabled).then_some(write_reason.as_deref()).flatten(),
                        );
                        if like.clicked() {
                            out.push(UiAction::SetLike {
                                target: LikeTarget::Playlist { playlist_id: playlist.id.clone() },
                                state: if liked {
                                    LikeState::Indifferent
                                } else {
                                    LikeState::Liked
                                },
                            });
                        }
                        if can_edit {
                            let delete = button(
                                ui,
                                tokens,
                                "Delete playlist",
                                Some(Icon::Trash),
                                ButtonKind::Secondary,
                                false,
                                writes_enabled,
                                130.0,
                            )
                            .with_hover_hint(
                                (!writes_enabled).then_some(write_reason.as_deref()).flatten(),
                            );
                            if delete.clicked() {
                                confirm_delete = true;
                            }
                        }
                        out
                    });
                    actions.extend(button_actions);
                    if confirm_delete {
                        state.delete_confirm = Some(playlist.id.clone());
                    }
                });
            });
            if state.delete_confirm.as_deref() == Some(playlist.id.as_str()) {
                ui.add_space(8.0);
                egui::Frame::new()
                    .fill(tokens.surface_alt.to_color32())
                    .corner_radius(egui::CornerRadius::same(6))
                    .stroke(crate::widgets::paint::edge(tokens))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                Label::new(
                                    RichText::new(format!(
                                        "Delete \"{}\"? This cannot be undone.",
                                        playlist.title
                                    ))
                                    .size(14.0)
                                    .color(text_color(tokens, bg)),
                                )
                                .wrap(),
                            );
                            let delete_write_reason =
                                crate::widgets::write_block::current(ui.ctx());
                            let delete_enabled = delete_write_reason.is_none();
                            if button(
                                ui,
                                tokens,
                                "Delete",
                                Some(Icon::Trash),
                                ButtonKind::Primary,
                                true,
                                delete_enabled,
                                92.0,
                            )
                            .with_hover_hint(
                                (!delete_enabled)
                                    .then_some(delete_write_reason.as_deref())
                                    .flatten(),
                            )
                            .clicked()
                            {
                                actions.push(UiAction::DeletePlaylist {
                                    playlist_id: playlist.id.clone(),
                                });
                                state.delete_confirm = None;
                            }
                            if button(
                                ui,
                                tokens,
                                "Cancel",
                                None,
                                ButtonKind::Secondary,
                                false,
                                true,
                                84.0,
                            )
                            .clicked()
                            {
                                state.delete_confirm = None;
                            }
                        });
                    });
            }
            let page_key = page_data_key(
                playlist.tracks.as_ptr() as usize,
                playlist.tracks.len(),
                Some(&playlist.id),
            );
            ui.add_space(10.0);
            heading_row(ui, |ui| {
                ui.label(
                    RichText::new("Tracks")
                        .size(17.5)
                        .family(crate::widgets::fonts::face(
                            ui.ctx(),
                            crate::widgets::fonts::Weight::SemiBold,
                        ))
                        .color(text_color(tokens, bg)),
                );
                if can_edit {
                    ui.label(
                        RichText::new("Use the menu on a song to move or remove it")
                            .size(13.0)
                            .color(muted_text(tokens, bg)),
                    );
                }
            });
            ui.add_space(4.0);
            if playlist.tracks.is_empty() {
                actions.extend(empty_state(
                    ui,
                    tokens,
                    Icon::Playlist,
                    "No tracks in this playlist",
                    "Add songs to this playlist or pick another one from your library.",
                    Some(("Refresh", Icon::Retry, UiAction::Refresh)),
                ));
            } else {
                let options = TrackListOptions {
                    playlist_id: Some(playlist.id.as_str()),
                    editable_playlist: can_edit.then_some(playlist.id.as_str()),
                    show_album: false,
                    show_numbers: true,
                    show_artwork: true,
                    show_like: true,
                    play_queue_start: Some(0),
                    force_menu_row: state.force_menu_row,
                    id_salt: "playlist-tracks",
                    current_paused: state.now_playing_paused,
                    not_interested: &state.not_interested,
                };
                actions.extend(render_track_list(
                    ui,
                    tokens,
                    &mut state.images,
                    &mut state.add_to_playlist,
                    &playlist.tracks,
                    options,
                    now_playing_id,
                ));
                if let Some(action) = state.auto_load_more(
                    virtual_list::consume_near_end(ui.ctx()),
                    playlist.continuation.as_ref(),
                    page_key,
                ) {
                    actions.push(action);
                }
            }
        }
    }
    actions
}
