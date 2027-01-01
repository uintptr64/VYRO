//! Context menu shared by track rows and playable cards.

use egui::{Id, Popup, Response, Ui};
use ytm_api::{LikeState, LikeTarget, PlaylistEdit};

use crate::UiAction;
use crate::route::Route;
use crate::theme::ThemeTokens;
use crate::widgets::add_to_playlist::PlaylistDialogTarget;
use crate::widgets::controls::{compact_menu, menu_entry_state};
use crate::widgets::icons::Icon;
use crate::widgets::write_block;

/// Playlist reorder/remove context for an editable playlist row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaylistEditMenu<'a> {
    /// Playlist id being edited.
    pub playlist_id: &'a str,
    /// Zero-based position of the track in the playlist.
    pub index: usize,
    /// Per-entry playlist id of this row, when the page provided one.
    pub set_video_id: Option<&'a str>,
    /// Video id immediately before this track, when any.
    pub prev_video_id: Option<&'a str>,
    /// Per-entry playlist id immediately before this track, when any.
    pub prev_set_video_id: Option<&'a str>,
    /// Video id immediately after this track, when any.
    pub next_video_id: Option<&'a str>,
    /// Video id two positions after this track, when any (target for "move down").
    pub next_next_video_id: Option<&'a str>,
    /// Per-entry playlist id two positions after this track, when any.
    pub next_next_set_video_id: Option<&'a str>,
}

/// Data needed to build the context menu for one track or playable card.
#[derive(Debug, Clone, Copy)]
pub struct MenuTarget<'a> {
    /// Video id.
    pub video_id: &'a str,
    /// Track/card title.
    pub title: &'a str,
    /// Artist/subtitle line.
    pub artist: &'a str,
    /// Source playlist/album id, if any.
    pub playlist_id: Option<&'a str>,
    /// Queue index, when the row is part of the queue page (remove/move target).
    pub queue_index: Option<usize>,
    /// Queue length, when known (bounds the move-down entry).
    pub queue_len: Option<usize>,
    /// Playback queue index passed through in `PlayTrack`.
    pub play_queue_index: Option<usize>,
    /// Like state, when known (track rows).
    pub like: Option<LikeState>,
    /// Artist browse/channel id, when known.
    pub artist_id: Option<&'a str>,
    /// Album browse id, when known.
    pub album_id: Option<&'a str>,
    /// Album title, when known.
    pub album_title: Option<&'a str>,
    /// Editable playlist context, when the row belongs to an editable playlist.
    pub edit: Option<PlaylistEditMenu<'a>>,
    /// This row/entry is the current song.
    pub is_current: bool,
    /// The current song is paused (the menu offers Resume instead of Play).
    pub is_paused: bool,
    /// The song is marked not interested in suggestions.
    pub not_interested: bool,
}

/// Videos known to be podcast episodes, for the menus of every surface.
pub(crate) type Episodes = std::sync::Arc<std::collections::HashSet<String>>;

/// Where [`Episodes`] is kept between frames.
pub(crate) fn episodes_id() -> egui::Id {
    egui::Id::unique("known-episodes")
}

/// Data for the sidebar playlist context menu.
#[derive(Debug, Clone, Copy)]
pub struct SidebarMenuTarget<'a> {
    /// Playlist id.
    pub playlist_id: &'a str,
    /// This playlist is the queue's current source (playing or paused).
    pub is_current: bool,
    /// The current playlist is actually playing (not paused).
    pub is_playing: bool,
    /// This row may be removed from the library (not Liked songs).
    pub can_remove: bool,
    /// Library writes are currently allowed.
    pub writes_enabled: bool,
    /// Why library writes are blocked, when they are.
    pub write_reason: Option<&'a str>,
}

/// What the sidebar playlist menu asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarMenuOutcome {
    /// Open the playlist page.
    Open,
    /// Play, pause or resume this playlist.
    Toggle,
    /// Remove the playlist from the library.
    Remove,
}

/// What a menu selection asks the page to do.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackMenuOutcome {
    /// Execute an app action.
    Action(UiAction),
    /// Open the local add-to-playlist dialog for this track.
    OpenAddToPlaylist(PlaylistDialogTarget),
}

/// Shows both the kebab menu and the right-click context menu for a row/card.
///
/// `force_open` renders the same menu as a static overlay for screenshot review
/// (the normal popup path is unchanged).
pub fn show_track_menus(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    row_response: &Response,
    kebab_response: &Response,
    target: &MenuTarget<'_>,
    force_open: bool,
) -> Option<TrackMenuOutcome> {
    let frame = menu_frame(tokens);
    let mut outcome = None;
    Popup::menu(kebab_response).frame(frame).width(220.0).show(|ui| {
        ui.set_min_width(208.0);
        menu_items(ui, tokens, target, &mut outcome);
    });
    Popup::context_menu(row_response).frame(frame).width(220.0).show(|ui| {
        ui.set_min_width(208.0);
        menu_items(ui, tokens, target, &mut outcome);
    });
    if force_open {
        let anchor = kebab_response.rect.right_bottom();
        let pos = egui::pos2(anchor.x - 220.0, anchor.y + 4.0);
        egui::Area::new(Id::unique("ytm-forced-context-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ui.ctx(), |ui| {
                frame.show(ui, |ui| {
                    ui.set_width(208.0);
                    menu_items(ui, tokens, target, &mut outcome);
                });
            });
    }
    outcome
}

fn menu_frame(tokens: &ThemeTokens) -> egui::Frame {
    egui::Frame::new()
        .fill(tokens.surface_alt.to_color32())
        .shadow(crate::widgets::paint::soft_shadow(tokens.surface_alt.to_color32()))
        .stroke(crate::widgets::paint::edge(tokens))
        .corner_radius(egui::CornerRadius::same(crate::theme::RADIUS_PANEL))
        .inner_margin(egui::Margin::same(6))
}

/// Right-click menu for a sidebar playlist row or tile.
///
/// Uses container hit testing so a right-click over the hover play button also
/// opens the menu instead of being swallowed by it.
pub fn show_sidebar_playlist_menu(
    response: &Response,
    tokens: &ThemeTokens,
    target: &SidebarMenuTarget<'_>,
) -> Option<SidebarMenuOutcome> {
    let set = if response.container_secondary_clicked() {
        Some(egui::SetOpenCommand::Bool(true))
    } else if response.container_clicked() {
        Some(egui::SetOpenCommand::Bool(false))
    } else {
        None
    };
    let mut outcome = None;
    Popup::menu(response)
        .id(Id::unique(("sidebar-playlist-menu", target.playlist_id)))
        .open_memory(set)
        .at_pointer_fixed()
        .frame(menu_frame(tokens))
        .width(220.0)
        .show(|ui| {
            ui.set_min_width(208.0);
            compact_menu(ui);
            let open =
                menu_entry_state(ui, tokens, Some(Icon::Playlist), "Open", None, false, true, None);
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("menu.sidebar.open.{}", target.playlist_id),
                open.rect(),
                open.has_focus()
            );
            if open.clicked() {
                outcome = Some(SidebarMenuOutcome::Open);
                ui.close();
            }
            let (icon, label) =
                if target.is_playing { (Icon::Pause, "Pause") } else { (Icon::Play, "Play") };
            let toggle = menu_entry_state(ui, tokens, Some(icon), label, None, false, true, None);
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("menu.sidebar.toggle.{}", target.playlist_id),
                toggle.rect(),
                toggle.has_focus()
            );
            if toggle.clicked() {
                outcome = Some(SidebarMenuOutcome::Toggle);
                ui.close();
            }
            if target.can_remove {
                ui.separator();
                let remove = menu_entry_state(
                    ui,
                    tokens,
                    Some(Icon::Trash),
                    "Remove from library",
                    None,
                    false,
                    target.writes_enabled,
                    target.write_reason,
                );
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    &format!("menu.sidebar.remove.{}", target.playlist_id),
                    remove.rect(),
                    remove.has_focus()
                );
                if remove.clicked() {
                    outcome = Some(SidebarMenuOutcome::Remove);
                    ui.close();
                }
            }
        });
    outcome
}

/// Right-click menu for a Home card (curated or YouTube shelf).
///
/// Opens anywhere in the card, including over its play button. Returns the
/// action chosen this frame, if any.
pub fn show_home_card_menu(
    response: &Response,
    tokens: &ThemeTokens,
    card_key: &str,
    video_id: Option<&str>,
) -> Option<UiAction> {
    let set = if response.container_secondary_clicked() {
        Some(egui::SetOpenCommand::Bool(true))
    } else if response.container_clicked() {
        Some(egui::SetOpenCommand::Bool(false))
    } else {
        None
    };
    let mut outcome = None;
    Popup::menu(response)
        .id(Id::unique(("home-card-menu", card_key)))
        .open_memory(set)
        .at_pointer_fixed()
        .frame(menu_frame(tokens))
        .width(220.0)
        .show(|ui| {
            ui.set_min_width(208.0);
            compact_menu(ui);
            let not_interested = menu_entry_state(
                ui,
                tokens,
                Some(Icon::NotInterested),
                "Not interested",
                None,
                false,
                true,
                None,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                "menu.home.not_interested",
                not_interested.rect(),
                not_interested.has_focus()
            );
            if not_interested.clicked() {
                outcome = Some(UiAction::HideHomeCard {
                    card: card_key.to_owned(),
                    video_id: video_id.map(str::to_owned),
                });
                ui.close();
            }
            let hide = menu_entry_state(
                ui,
                tokens,
                Some(Icon::Close),
                "Hide this card",
                None,
                false,
                true,
                None,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                "menu.home.hide_card",
                hide.rect(),
                hide.has_focus()
            );
            if hide.clicked() {
                outcome =
                    Some(UiAction::HideHomeCard { card: card_key.to_owned(), video_id: None });
                ui.close();
            }
        });
    outcome
}

/// Right-click menu for a Home shelf heading.
pub fn show_home_shelf_menu(
    response: &Response,
    tokens: &ThemeTokens,
    shelf_key: &str,
) -> Option<UiAction> {
    let set = if response.container_secondary_clicked() {
        Some(egui::SetOpenCommand::Bool(true))
    } else if response.container_clicked() {
        Some(egui::SetOpenCommand::Bool(false))
    } else {
        None
    };
    let mut outcome = None;
    Popup::menu(response)
        .id(Id::unique(("home-shelf-menu", shelf_key)))
        .open_memory(set)
        .at_pointer_fixed()
        .frame(menu_frame(tokens))
        .width(220.0)
        .show(|ui| {
            ui.set_min_width(208.0);
            compact_menu(ui);
            let hide = menu_entry_state(
                ui,
                tokens,
                Some(Icon::Close),
                "Hide this shelf",
                None,
                false,
                true,
                None,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                "menu.home.hide_shelf",
                hide.rect(),
                hide.has_focus()
            );
            if hide.clicked() {
                outcome = Some(UiAction::HideHomeShelf { shelf: shelf_key.to_owned() });
                ui.close();
            }
        });
    outcome
}

fn menu_items(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    target: &MenuTarget<'_>,
    outcome: &mut Option<TrackMenuOutcome>,
) {
    compact_menu(ui);
    let mut close = false;
    let write_reason = write_block::current(ui.ctx());
    let writes_enabled = write_reason.is_none();
    if target.is_current {
        if target.is_paused {
            let resume =
                menu_entry_state(ui, tokens, Some(Icon::Play), "Resume", None, false, true, None);
            if resume.clicked() {
                *outcome = Some(TrackMenuOutcome::Action(UiAction::Play));
                close = true;
            }
        }
    } else {
        let play = menu_entry_state(ui, tokens, Some(Icon::Play), "Play", None, false, true, None);
        if play.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::PlayTrack {
                video_id: target.video_id.to_owned(),
                playlist_id: target.playlist_id.map(str::to_owned),
                queue_index: target.play_queue_index,
                as_video: false,
            }));
            close = true;
        }
        let play_next =
            menu_entry_state(ui, tokens, Some(Icon::Next), "Play next", None, false, true, None);
        crate::probe_record!(
            ui.ctx(),
            "main",
            "menu.play_next",
            play_next.rect(),
            play_next.has_focus()
        );
        if play_next.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::PlayNext {
                video_id: target.video_id.to_owned(),
                queue_index: target.queue_index,
            }));
            close = true;
        }
    }
    let queue =
        menu_entry_state(ui, tokens, Some(Icon::Queue), "Add to queue", None, false, true, None);
    if queue.clicked() {
        *outcome = Some(TrackMenuOutcome::Action(UiAction::QueueAdd {
            video_id: target.video_id.to_owned(),
        }));
        close = true;
    }
    let add = menu_entry_state(
        ui,
        tokens,
        Some(Icon::Plus),
        "Add to playlist…",
        None,
        false,
        writes_enabled,
        write_reason.as_deref(),
    );
    crate::probe_record!(
        ui.ctx(),
        "main",
        "track.menu.add_to_playlist",
        add.rect(),
        add.has_focus()
    );
    if add.clicked() {
        *outcome = Some(TrackMenuOutcome::OpenAddToPlaylist(PlaylistDialogTarget {
            video_id: target.video_id.to_owned(),
            title: target.title.to_owned(),
            artist: target.artist.to_owned(),
        }));
        close = true;
    }
    ui.separator();
    if let Some(like) = target.like {
        let liked = like == LikeState::Liked;
        let label = if liked { "Remove from liked songs" } else { "Like" };
        let icon = if liked { Icon::HeartFilled } else { Icon::Heart };
        let entry = menu_entry_state(
            ui,
            tokens,
            Some(icon),
            label,
            None,
            false,
            writes_enabled,
            write_reason.as_deref(),
        );
        if entry.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::SetLike {
                target: LikeTarget::Track { video_id: target.video_id.to_owned() },
                state: if liked { LikeState::Indifferent } else { LikeState::Liked },
            }));
            close = true;
        }
        let disliked = like == LikeState::Disliked;
        let dislike_label = if disliked { "Remove dislike" } else { "Dislike" };
        let dislike = menu_entry_state(
            ui,
            tokens,
            Some(if disliked { Icon::ThumbDownFilled } else { Icon::ThumbDown }),
            dislike_label,
            None,
            false,
            writes_enabled,
            write_reason.as_deref(),
        );
        if dislike.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::SetLike {
                target: LikeTarget::Track { video_id: target.video_id.to_owned() },
                state: if disliked { LikeState::Indifferent } else { LikeState::Disliked },
            }));
            close = true;
        }
    }
    let episode = ui
        .data(|data| data.get_temp::<Episodes>(episodes_id()))
        .is_some_and(|known| known.contains(target.video_id));
    if !episode {
        let not_interested = menu_entry_state(
            ui,
            tokens,
            Some(if target.not_interested { Icon::Check } else { Icon::NotInterested }),
            "Not interested",
            None,
            false,
            true,
            None,
        );
        crate::probe_record!(
            ui.ctx(),
            "main",
            "menu.not_interested",
            not_interested.rect(),
            not_interested.has_focus()
        );
        if target.not_interested {
            crate::probe_record!(
                ui.ctx(),
                "main",
                "menu.not_interested.on",
                not_interested.rect(),
                not_interested.has_focus()
            );
        }
        if not_interested.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::SetNotInterested {
                video_id: target.video_id.to_owned(),
                on: !target.not_interested,
                queue_index: if target.is_current { None } else { target.queue_index },
            }));
            close = true;
        }
    }
    if target.artist_id.is_some() || target.album_id.is_some() {
        ui.separator();
    }
    if let Some(artist_id) = target.artist_id {
        let entry = menu_entry_state(
            ui,
            tokens,
            Some(Icon::Artist),
            "Go to artist",
            None,
            false,
            true,
            None,
        );
        if entry.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::Navigate(Route::Artist {
                id: artist_id.to_owned(),
            })));
            close = true;
        }
    }
    if let Some(album_id) = target.album_id {
        let detail = target.album_title;
        let entry = menu_entry_state(
            ui,
            tokens,
            Some(Icon::Album),
            "Go to album",
            detail,
            false,
            true,
            None,
        );
        if entry.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::Navigate(Route::Album {
                id: album_id.to_owned(),
            })));
            close = true;
        }
    }
    if let Some(edit) = target.edit {
        ui.separator();
        if edit.index > 0 {
            let up = menu_entry_state(
                ui,
                tokens,
                Some(Icon::ArrowUp),
                "Move up",
                None,
                false,
                writes_enabled,
                write_reason.as_deref(),
            );
            if up.clicked() {
                *outcome = Some(TrackMenuOutcome::Action(UiAction::EditPlaylist {
                    playlist_id: edit.playlist_id.to_owned(),
                    edit: PlaylistEdit::MoveVideo {
                        video_id: target.video_id.to_owned(),
                        before_video_id: edit.prev_video_id.map(str::to_owned),
                        set_video_id: edit.set_video_id.map(str::to_owned),
                        before_set_video_id: edit.prev_set_video_id.map(str::to_owned),
                    },
                }));
                close = true;
            }
        }
        if edit.next_video_id.is_some() {
            let down = menu_entry_state(
                ui,
                tokens,
                Some(Icon::ArrowDown),
                "Move down",
                None,
                false,
                writes_enabled,
                write_reason.as_deref(),
            );
            if down.clicked() {
                *outcome = Some(TrackMenuOutcome::Action(UiAction::EditPlaylist {
                    playlist_id: edit.playlist_id.to_owned(),
                    edit: PlaylistEdit::MoveVideo {
                        video_id: target.video_id.to_owned(),
                        before_video_id: edit.next_next_video_id.map(str::to_owned),
                        set_video_id: edit.set_video_id.map(str::to_owned),
                        before_set_video_id: edit.next_next_set_video_id.map(str::to_owned),
                    },
                }));
                close = true;
            }
        }
        let remove = menu_entry_state(
            ui,
            tokens,
            Some(Icon::Trash),
            "Remove from playlist",
            None,
            true,
            writes_enabled,
            write_reason.as_deref(),
        );
        crate::probe_record!(
            ui.ctx(),
            "main",
            "menu.remove_from_playlist",
            remove.rect(),
            remove.has_focus()
        );
        if remove.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::EditPlaylist {
                playlist_id: edit.playlist_id.to_owned(),
                edit: PlaylistEdit::RemoveVideo {
                    video_id: target.video_id.to_owned(),
                    set_video_id: edit.set_video_id.map(str::to_owned),
                },
            }));
            close = true;
        }
    }
    if let Some(queue_index) = target.queue_index {
        ui.separator();
        if queue_index > 0 {
            let up = menu_entry_state(
                ui,
                tokens,
                Some(Icon::ArrowUp),
                "Move up",
                None,
                false,
                writes_enabled,
                write_reason.as_deref(),
            );
            if up.clicked() {
                *outcome = Some(TrackMenuOutcome::Action(UiAction::QueueMove {
                    from_index: queue_index,
                    to_index: queue_index - 1,
                }));
                close = true;
            }
        }
        if target.queue_len.is_some_and(|len| queue_index + 1 < len) {
            let down = menu_entry_state(
                ui,
                tokens,
                Some(Icon::ArrowDown),
                "Move down",
                None,
                false,
                writes_enabled,
                write_reason.as_deref(),
            );
            if down.clicked() {
                *outcome = Some(TrackMenuOutcome::Action(UiAction::QueueMove {
                    from_index: queue_index,
                    to_index: queue_index + 1,
                }));
                close = true;
            }
        }
        let remove = menu_entry_state(
            ui,
            tokens,
            Some(Icon::Trash),
            "Remove from queue",
            None,
            true,
            true,
            None,
        );
        crate::probe_record!(
            ui.ctx(),
            "main",
            "menu.remove_from_queue",
            remove.rect(),
            remove.has_focus()
        );
        if remove.clicked() {
            *outcome = Some(TrackMenuOutcome::Action(UiAction::QueueRemove { index: queue_index }));
            close = true;
        }
    }
    if close {
        ui.close();
    }
}
