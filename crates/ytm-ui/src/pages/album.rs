//! Album page: cover hero, actions and virtualized track list.

use egui::{Label, RichText, Ui};
use ytm_api::{AlbumPage, LibraryTarget, LikeState, LikeTarget};

use crate::UiAction;
use crate::pages::common::{
    Hero, TrackListOptions, action_row, blurb, count_duration_label, empty_state, error_state,
    heading_row, hero_artwork, load_more_button, loading_hero_page, page_header, render_track_list,
};
use crate::pages::state::{PagesState, page_data_key};
use crate::route::LoadState;
use crate::theme::ThemeTokens;
use crate::widgets::artwork::ArtworkShape;
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{ButtonKind, button, icon_button};
use crate::widgets::icons::Icon;
use crate::widgets::style::{muted_text, text_color};
use crate::widgets::track_row::artist_links_inline;
use crate::widgets::virtual_list;

/// Renders the album page for the given load state.
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    load: &LoadState<AlbumPage>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    match load {
        LoadState::Idle | LoadState::Loading => {
            loading_hero_page(ui, tokens, Hero::Collection);
        }
        LoadState::Failed(error) => {
            page_header(ui, tokens, "Album", None);
            ui.add_space(8.0);
            actions.extend(error_state(ui, tokens, "album", error));
        }
        LoadState::Ready(album) => {
            let bg = tokens.background.to_color32();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 18.0;
                hero_artwork(
                    ui,
                    tokens,
                    &mut state.images,
                    album.artwork.as_ref(),
                    152.0,
                    ArtworkShape::Square,
                    &format!("{} album cover", album.title),
                );
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("ALBUM")
                            .size(13.0)
                            .family(crate::widgets::fonts::face(
                                ui.ctx(),
                                crate::widgets::fonts::Weight::SemiBold,
                            ))
                            .color(muted_text(tokens, bg)),
                    );
                    let shown_title = display_text(&album.title);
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
                    if !album.artists.is_empty() {
                        // `ui.horizontal` reserves interact_size.y (20) by
                        // default; the plain artist line it replaces was only
                        // text height, so keep the header spacing unchanged.
                        let interact_height = ui.spacing().interact_size.y;
                        ui.spacing_mut().interact_size.y = 0.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            if let Some(action) = artist_links_inline(
                                ui,
                                tokens,
                                &album.artists,
                                14.5,
                                text_color(tokens, bg),
                                crate::widgets::style::accent_text(tokens, bg),
                                "",
                            ) {
                                actions.push(action);
                            }
                        });
                        ui.spacing_mut().interact_size.y = interact_height;
                    }
                    let mut meta = Vec::new();
                    if let Some(year) = album.year {
                        meta.push(year.to_string());
                    }
                    meta.push(count_duration_label(album.track_count, album.duration_secs));
                    if let Some(count) = album.play_count_label() {
                        meta.push(count);
                    }
                    ui.label(
                        RichText::new(meta.join(" · ")).size(13.0).color(muted_text(tokens, bg)),
                    );
                    if let Some(description) = &album.description {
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
                    let button_actions = action_row(ui, |ui| {
                        let mut out = Vec::new();
                        let play = button(
                            ui,
                            tokens,
                            "Play",
                            Some(Icon::Play),
                            ButtonKind::Primary,
                            false,
                            !album.tracks.is_empty(),
                            102.0,
                        );
                        if play.clicked()
                            && let Some(first) = album.tracks.first()
                        {
                            out.push(UiAction::PlayTrack {
                                video_id: first.video_id.clone(),
                                playlist_id: None,
                                queue_index: Some(0),
                                as_video: false,
                            });
                        }
                        let save = button(
                            ui,
                            tokens,
                            if album.in_library { "Saved" } else { "Save" },
                            Some(if album.in_library { Icon::Check } else { Icon::Plus }),
                            ButtonKind::Secondary,
                            album.in_library,
                            writes_enabled,
                            106.0,
                        )
                        .with_hover_hint(
                            (!writes_enabled).then_some(write_reason.as_deref()).flatten(),
                        );
                        if save.clicked() {
                            out.push(UiAction::SetLibrary {
                                target: LibraryTarget::Album { browse_id: album.id.clone() },
                                add: !album.in_library,
                            });
                        }
                        let liked = album.like == LikeState::Liked;
                        let like = icon_button(
                            ui,
                            tokens,
                            if liked { Icon::HeartFilled } else { Icon::Heart },
                            if liked { "Remove album like" } else { "Like album" },
                            liked,
                            writes_enabled,
                            34.0,
                        )
                        .with_hover_hint(
                            (!writes_enabled).then_some(write_reason.as_deref()).flatten(),
                        );
                        if like.clicked() {
                            out.push(UiAction::SetLike {
                                target: LikeTarget::Album { browse_id: album.id.clone() },
                                state: if liked {
                                    LikeState::Indifferent
                                } else {
                                    LikeState::Liked
                                },
                            });
                        }
                        out
                    });
                    actions.extend(button_actions);
                });
            });
            let page_key =
                page_data_key(album.tracks.as_ptr() as usize, album.tracks.len(), Some(&album.id));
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
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(action) = load_more_button(ui, tokens, album.continuation.as_ref())
                    {
                        state.mark_load_more_requested(album.continuation.as_ref(), page_key);
                        actions.push(action);
                    }
                });
            });
            ui.add_space(4.0);
            if album.tracks.is_empty() {
                actions.extend(empty_state(
                    ui,
                    tokens,
                    Icon::Album,
                    "No tracks on this album",
                    "YouTube Music didn't return any tracks for this release.",
                    Some(("Refresh", Icon::Retry, UiAction::Refresh)),
                ));
            } else {
                let options = TrackListOptions {
                    playlist_id: None,
                    editable_playlist: None,
                    show_album: false,
                    show_numbers: true,
                    show_artwork: true,
                    show_like: true,
                    play_queue_start: Some(0),
                    force_menu_row: state.force_menu_row,
                    id_salt: "album-tracks",
                    current_paused: state.now_playing_paused,
                    not_interested: &state.not_interested,
                };
                actions.extend(render_track_list(
                    ui,
                    tokens,
                    &mut state.images,
                    &mut state.add_to_playlist,
                    &album.tracks,
                    options,
                    now_playing_id,
                ));
                if let Some(action) = state.auto_load_more(
                    virtual_list::consume_near_end(ui.ctx()),
                    album.continuation.as_ref(),
                    page_key,
                ) {
                    actions.push(action);
                }
            }
        }
    }
    actions
}
