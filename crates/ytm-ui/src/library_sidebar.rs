//! The sidebar: the user's library and nothing else. Liked songs and every
//! playlist, as cover tiles or rows, with a name filter and a play button.
//!
//! Only the rows in view are laid out (plus one on each side, so Tab can walk
//! on), so only their covers load.

use crate::widgets::controls::HoverTip as _;
use crate::widgets::skeleton::Skeleton;
use std::sync::Arc;

use egui::{
    Color32, Id, Key, Modifiers, Rect, ScrollArea, Sense, Ui, Vec2, WidgetInfo, accesskit::Role,
    pos2, vec2,
};
use ytm_api::{AccountState, Artwork, ArtworkSource, CreatePlaylistRequest, LibraryTarget};
use ytm_core::VideoState;

use crate::UiAction;
use crate::images::ArtworkStore;
use crate::route::Route;
use crate::theme::ThemeTokens;
use crate::view_model::{
    LibrarySidebarVm, Mood, PlayerAvailability, SidebarPlaylist, SidebarState, SidebarView,
    ViewModel,
};
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::bidi::display_text;
use crate::widgets::context_menu::{
    SidebarMenuOutcome, SidebarMenuTarget, show_sidebar_playlist_menu,
};
use crate::widgets::controls::{PILL_HEIGHT, icon_button_at, pill_field};
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::intent::prefetch_on_rest;
use crate::widgets::judge;
use crate::widgets::mood_slider;
use crate::widgets::paint;
use crate::widgets::play_disc;
use crate::widgets::style::{accent_text, muted_text, paint_focus_ring, text_color};
use crate::widgets::tile::elided;

/// The liked songs playlist.
const LIKED: &str = "LM";
const GAP: f32 = 8.0;
const TILE_MIN: f32 = 108.0;
const TILE_TEXT: f32 = 46.0;
const ROW: f32 = 56.0;
const ROW_COVER: f32 = 46.0;
const STRIP_COVER: f32 = 48.0;

/// The sidebar's own UI state. The scroll position lives in egui's memory and
/// so survives page changes and refreshes.
#[derive(Debug, Default)]
pub(crate) struct SidebarUi {
    /// Name filter.
    pub(crate) filter: String,
    /// Name of the playlist being created.
    naming: Option<String>,
    /// List length for which the next page was already asked.
    asked: Option<usize>,
    /// Entries laid out last frame.
    pub(crate) drawn: usize,
    /// Height of the filter box last frame.
    #[cfg(test)]
    pub(crate) filter_height: f32,
    /// Bottom of the filter box, top of the first entry and bottom of the
    /// list's clip last frame.
    #[cfg(test)]
    pub(crate) edges: (f32, f32, f32),
    /// Entries fully in view last frame.
    #[cfg(test)]
    pub(crate) in_view: Vec<String>,
    /// Screenshots have no pointer: this entry looks hovered.
    pub(crate) force_hover: Option<String>,
}

/// Columns, cell size and row stride of the list.
fn grid(width: f32, view: SidebarView, collapsed: bool) -> (usize, Vec2, f32) {
    if collapsed {
        let cell = vec2(width, STRIP_COVER + 4.0);
        return (1, cell, cell.y + 4.0);
    }
    match view {
        SidebarView::List => (1, vec2(width, ROW), ROW + 2.0),
        SidebarView::Tiles => {
            let fit = ((width + GAP) / (TILE_MIN + GAP)).floor() as usize;
            let columns = fit.max(if width >= 180.0 { 2 } else { 1 });
            let tile = ((width - GAP * (columns as f32 - 1.0)) / columns as f32).floor();
            let cell = vec2(tile, tile + TILE_TEXT);
            (columns, cell, cell.y + GAP)
        }
    }
}

/// Liked songs first, then the playlists whose name contains `filter`.
fn entries<'a>(
    library: &'a LibrarySidebarVm,
    liked: &'a SidebarPlaylist,
    filter: &str,
) -> Vec<&'a SidebarPlaylist> {
    let needle = filter.trim().to_lowercase();
    std::iter::once(liked)
        .chain(library.playlists.iter().filter(|playlist| playlist.id != LIKED))
        .filter(|playlist| needle.is_empty() || playlist.title.to_lowercase().contains(&needle))
        .collect()
}

/// Draws the sidebar's content.
#[allow(clippy::too_many_arguments)]
pub(crate) fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    vm: &ViewModel,
    view: SidebarView,
    collapsed: bool,
    state: &mut SidebarUi,
    actions: &mut Vec<UiAction>,
    view_change: &mut Option<SidebarView>,
) {
    state.drawn = 0;
    #[cfg(test)]
    state.in_view.clear();
    ui.spacing_mut().item_spacing = vec2(0.0, 6.0);
    let bg = tokens.surface.to_color32();
    let signed_out = !matches!(vm.account, AccountState::SignedIn(_));
    let focus = vm.mood == Mood::Focus;
    if collapsed {
        ui.vertical_centered(|ui| {
            if let Some(next) = mood_slider::collapsed(ui, tokens, vm.mood) {
                actions.push(UiAction::SetMood(next));
            }
        });
        ui.add_space(2.0);
    } else if signed_out && !focus {
        title(ui, tokens, vm.mood);
        ui.add_space(4.0);
        if let Some(next) = mood_slider::show(ui, tokens, vm.mood) {
            actions.push(UiAction::SetMood(next));
        }
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                egui::RichText::new("Sign in at the top right to see your playlists")
                    .size(14.0)
                    .color(muted_text(tokens, bg)),
            )
            .wrap(),
        );
        status(ui, tokens, vm);
        return;
    } else if focus {
        focus_header(ui, tokens, actions, vm.mood);
    } else {
        header(ui, tokens, view, state, actions, view_change, vm.mood);
        status(ui, tokens, vm);
    }
    if focus {
        status(ui, tokens, vm);
        focus_list(ui, tokens, images, vm, collapsed, state, actions);
        return;
    }
    if signed_out {
        return;
    }

    let library = &vm.library;
    let have = library.liked.is_some() || !library.playlists.is_empty();
    match &library.state {
        SidebarState::Loading if !have => {
            skeleton(ui, tokens, view, collapsed);
            return;
        }
        SidebarState::Failed(message) => {
            if !collapsed {
                note(ui, tokens, message);
                if ui.button("Retry").clicked() {
                    state.asked = None;
                    actions.push(UiAction::LoadSidebarPlaylists);
                }
            }
            if !have {
                return;
            }
        }
        SidebarState::Offline => {
            if !collapsed {
                note(ui, tokens, "Offline. Showing your last list.");
            }
        }
        SidebarState::Ready if library.playlists.is_empty() && !collapsed => {
            note(ui, tokens, "No playlists yet");
            if ui.button("New playlist").clicked() {
                state.naming = Some(String::new());
            }
        }
        _ => {}
    }

    let fallback = SidebarPlaylist {
        id: LIKED.to_owned(),
        title: "Liked songs".to_owned(),
        count: None,
        artwork: None,
    };
    let liked = library.liked.as_ref().unwrap_or(&fallback);
    let filter = if collapsed { "" } else { state.filter.as_str() };
    let list = entries(library, liked, filter);
    if list.is_empty() {
        note(ui, tokens, "No playlist has that name");
    }
    let back = judge::tabbing_back(ui);
    let mut end_in_view = false;
    let mut drawn = 0;
    ScrollArea::vertical().id_salt("sidebar-playlists").auto_shrink([false, false]).show_viewport(
        ui,
        |ui, viewport| {
            let width = ui.available_width();
            let (columns, cell, stride) = grid(width, view, collapsed);
            let rows = list.len().div_ceil(columns);
            let (canvas, _) =
                ui.allocate_exact_size(vec2(width, rows as f32 * stride), Sense::hover());
            let first = ((viewport.min.y / stride).floor().max(0.0) as usize).saturating_sub(1);
            let last = (((viewport.max.y / stride).ceil().max(0.0)) as usize + 1).min(rows);
            end_in_view = last >= rows;
            let from = (first * columns).min(list.len());
            let to = (last * columns).min(list.len());
            for (offset, playlist) in list[from..to].iter().enumerate() {
                let index = from + offset;
                let at = canvas.min
                    + vec2(
                        (index % columns) as f32 * (cell.x + GAP),
                        (index / columns) as f32 * stride,
                    );
                let rect = Rect::from_min_size(at, cell);
                let style = if collapsed { None } else { Some(view) };
                let force = state.force_hover.as_deref() == Some(playlist.id.as_str());
                entry(ui, tokens, images, vm, playlist, rect, style, force, back, actions);
                drawn += 1;
                #[cfg(test)]
                if index == 0 {
                    state.edges.1 = rect.top();
                    state.edges.2 = ui.clip_rect().bottom();
                }
                #[cfg(test)]
                if ui.clip_rect().contains_rect(rect) {
                    state.in_view.push(playlist.id.clone());
                }
            }
        },
    );
    state.drawn = drawn;
    let len = library.playlists.len();
    if library.has_more
        && end_in_view
        && library.state == SidebarState::Ready
        && state.asked != Some(len)
    {
        state.asked = Some(len);
        actions.push(UiAction::LoadSidebarPlaylists);
    }
}

fn focus_header(ui: &mut Ui, tokens: &ThemeTokens, actions: &mut Vec<UiAction>, mood: Mood) {
    title(ui, tokens, mood);
    ui.add_space(4.0);
    if let Some(next) = mood_slider::show(ui, tokens, mood) {
        actions.push(UiAction::SetMood(next));
    }
    ui.add_space(6.0);
}

fn focus_list(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    vm: &ViewModel,
    collapsed: bool,
    state: &mut SidebarUi,
    actions: &mut Vec<UiAction>,
) {
    if vm.focus.groups.is_empty() {
        match &vm.focus.status {
            SidebarState::Loading => skeleton(ui, tokens, SidebarView::List, collapsed),
            SidebarState::Offline => {
                note(ui, tokens, "Offline. Focus playlists need a connection.");
                if ui.button("Retry").clicked() {
                    actions.push(UiAction::RefreshFocus);
                }
            }
            SidebarState::Failed(_) => {
                note(ui, tokens, "Couldn't load focus playlists. Try again.");
                if ui.button("Retry").clicked() {
                    actions.push(UiAction::RefreshFocus);
                }
            }
            SidebarState::Ready => {
                note(ui, tokens, "No focus playlists yet.");
                if ui.button("Retry").clicked() {
                    actions.push(UiAction::RefreshFocus);
                }
            }
        }
        return;
    }
    if matches!(vm.focus.status, SidebarState::Offline | SidebarState::Failed(_)) {
        let message = if matches!(vm.focus.status, SidebarState::Offline) {
            "Offline. Showing saved focus playlists."
        } else {
            "Couldn't refresh. Showing saved focus playlists."
        };
        note(ui, tokens, message);
        if ui.button("Retry").clicked() {
            actions.push(UiAction::RefreshFocus);
        }
        ui.add_space(4.0);
    }
    let back = judge::tabbing_back(ui);
    let mut drawn = 0;
    ScrollArea::vertical().id_salt("sidebar-focus").auto_shrink([false, false]).show(ui, |ui| {
        let width = ui.available_width();
        for group in vm.focus.groups.iter() {
            if !collapsed {
                let (rect, _) = ui.allocate_exact_size(vec2(width, 26.0), Sense::hover());
                ui.painter().text(
                    pos2(rect.left() + 6.0, rect.bottom() - 8.0),
                    egui::Align2::LEFT_CENTER,
                    display_text(&group.title).as_ref(),
                    egui::FontId::proportional(11.5),
                    muted_text(tokens, tokens.surface.to_color32()),
                );
            }
            for playlist in group.playlists.iter() {
                let (row_h, style) = if collapsed {
                    (STRIP_COVER + 4.0, None)
                } else {
                    (ROW, Some(SidebarView::List))
                };
                let (rect, _) = ui.allocate_exact_size(vec2(width, row_h), Sense::hover());
                let force = state.force_hover.as_deref() == Some(playlist.id.as_str());
                entry(ui, tokens, images, vm, playlist, rect, style, force, back, actions);
                drawn += 1;
            }
        }
    });
    state.drawn = drawn;
}

fn title(ui: &mut Ui, tokens: &ThemeTokens, mood: Mood) -> Rect {
    let heading = if mood == Mood::Focus { "Focus" } else { "Your library" };
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
    // The sidebar toggle sits at the left of this row.
    ui.painter().text(
        // Clear of the toggle, whose centre is on the collapsed sidebar's axis.
        pos2(
            rect.left().max(ui.ctx().content_rect().left() + crate::shell::TOGGLE_RIGHT) + 6.0,
            rect.center().y,
        ),
        egui::Align2::LEFT_CENTER,
        heading,
        egui::FontId::proportional(16.0),
        text_color(tokens, tokens.surface.to_color32()),
    );
    rect
}

fn header(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: SidebarView,
    state: &mut SidebarUi,
    actions: &mut Vec<UiAction>,
    view_change: &mut Option<SidebarView>,
    mood: Mood,
) {
    let row = title(ui, tokens, mood);
    ui.add_space(4.0);
    if let Some(next) = mood_slider::show(ui, tokens, mood) {
        actions.push(UiAction::SetMood(next));
    }
    ui.add_space(6.0);
    let side = 28.0;
    let at = |from_right: f32| {
        Rect::from_min_size(
            pos2(row.right() - from_right, row.center().y - side * 0.5),
            Vec2::splat(side),
        )
    };
    let new = icon_button_at(
        ui,
        at(side * 2.0 + 4.0),
        Id::unique("sidebar-new"),
        tokens,
        Icon::Plus,
        "New playlist",
        state.naming.is_some(),
        true,
    );
    if new.clicked() {
        state.naming = state.naming.is_none().then(String::new);
    }
    let (icon, label, next) = match view {
        SidebarView::Tiles => (Icon::Rows, "Show as list", SidebarView::List),
        SidebarView::List => (Icon::Grid, "Show as tiles", SidebarView::Tiles),
    };
    let switch =
        icon_button_at(ui, at(side), Id::unique("sidebar-view"), tokens, icon, label, false, true);
    if switch.clicked() {
        *view_change = Some(next);
    }

    if let Some(mut name) = state.naming.take() {
        let id = Id::unique("sidebar-new-name");
        let edit = ui.add(
            egui::TextEdit::singleline(&mut name)
                .id(id)
                .hint_text("Playlist name, then Enter")
                .desired_width(f32::INFINITY),
        );
        edit.widget_info(|| WidgetInfo::labeled(Role::TextInput, true, "New playlist name"));
        let enter = edit.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
        let escape = ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape));
        if enter && !name.trim().is_empty() {
            actions.push(UiAction::CreatePlaylist(CreatePlaylistRequest::new(name.trim())));
        } else if !escape && !(edit.lost_focus() && name.is_empty()) {
            if !edit.has_focus() && name.is_empty() {
                edit.request_focus();
            }
            state.naming = Some(name);
        }
    }

    // As wide as the tiles below, so both right edges line up.
    let (columns, cell, _) = grid(ui.available_width(), view, false);
    let width = columns as f32 * cell.x + (columns as f32 - 1.0) * GAP;
    #[cfg(test)]
    let top = ui.cursor().top();
    let (rect, _) = ui.allocate_exact_size(vec2(width, PILL_HEIGHT), Sense::hover());
    pill_field(
        ui,
        tokens,
        rect,
        Id::unique("ytm-sidebar-filter"),
        &mut state.filter,
        "Filter",
        "Filter playlists",
        12.0,
    );
    #[cfg(test)]
    {
        state.filter_height = ui.min_rect().bottom() - top;
        state.edges.0 = rect.bottom();
    }
    // With the item spacing, 11 points to the first tile or row.
    ui.add_space(5.0);
}

/// Said only when something is wrong.
fn status(ui: &mut Ui, tokens: &ThemeTokens, vm: &ViewModel) {
    if matches!(vm.player.availability, PlayerAvailability::Unavailable { .. }) {
        ui.label(
            egui::RichText::new("Playback unavailable")
                .size(13.0)
                .color(crate::widgets::style::danger_text(tokens, tokens.surface.to_color32())),
        );
    }
}

fn note(ui: &mut Ui, tokens: &ThemeTokens, text: &str) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .size(13.5)
                .color(muted_text(tokens, tokens.surface.to_color32())),
        )
        .wrap(),
    );
}

fn skeleton(ui: &mut Ui, tokens: &ThemeTokens, view: SidebarView, collapsed: bool) {
    let width = ui.available_width();
    let (columns, cell, stride) = grid(width, view, collapsed);
    // Never taller than the sidebar.
    let height = ui.available_height().max(0.0);
    let (canvas, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, "Loading playlists"));
    let sk = Skeleton::quiet(ui.ctx(), tokens, egui::Id::unique("skeleton-sidebar"));
    let painter = ui.painter_at(canvas);
    let rows = (height / stride).ceil() as usize;
    // A list row holds its cover inside a margin.
    let inset =
        if view == SidebarView::List && !collapsed { vec2(6.0, 5.0) } else { vec2(0.0, 0.0) };
    for index in 0..columns * rows {
        let at = canvas.min
            + inset
            + vec2((index % columns) as f32 * (cell.x + GAP), (index / columns) as f32 * stride);
        let side = if collapsed {
            STRIP_COVER
        } else if view == SidebarView::List {
            ROW_COVER
        } else {
            cell.x
        };
        let cover = Rect::from_min_size(at, Vec2::splat(side));
        sk.paint(&painter, cover, 8);
        if !collapsed {
            // The name and, under it, what it is and how many songs.
            let (left, first) = if view == SidebarView::List {
                (cover.right() + 10.0, cover.top() + 15.0)
            } else {
                (at.x + 2.0, cover.bottom() + 14.0)
            };
            let width = if view == SidebarView::List { 110.0 } else { side * 0.75 };
            sk.bar(&painter, left, first, width, 14.5);
            sk.bar(&painter, left, first + 18.0, width * 0.7, 13.0);
        }
    }
}

pub(crate) fn count_line(id: &str, count: Option<u32>) -> String {
    if id.starts_with("MPSP") {
        return "Podcast".to_owned();
    }
    match count {
        Some(1) => "1 song".to_owned(),
        Some(count) => format!("{count} songs"),
        None => "Playlist".to_owned(),
    }
}

/// The second line of a row or tile.
fn kind_line(id: &str, count: Option<u32>) -> String {
    let line = count_line(id, count);
    match count {
        Some(_) if !id.starts_with("MPSP") => format!("Playlist • {line}"),
        _ => line,
    }
}

fn cover(
    ui: &Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    rect: Rect,
    playlist: &SidebarPlaylist,
) {
    let SidebarPlaylist { id, title, artwork, .. } = playlist;
    playlist_cover(ui, tokens, images, rect, id, title, artwork.as_ref());
}

/// A playlist's cover as the sidebar shows it, with its placeholder.
pub(crate) fn playlist_cover(
    ui: &Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    rect: Rect,
    id: &str,
    title: &str,
    artwork: Option<&ytm_api::Artwork>,
) {
    let painter = ui.painter().clone();
    if id == LIKED {
        paint::gradient_rect(&painter, rect, 8.0, paint::accent_stops(tokens));
        paint::soft_edge(&painter, rect, 8.0, tokens);
        paint_icon(
            &painter,
            Rect::from_center_size(rect.center(), Vec2::splat(rect.width() * 0.42)),
            Icon::HeartFilled,
            tokens.text.to_color32(),
        );
    } else {
        let fallback = ytm_api::CoverFallback::new(id, title);
        let artwork = match artwork {
            Some(artwork) => artwork.clone().with_fallback(fallback),
            None => ytm_api::Artwork::fallback(fallback),
        };
        paint_artwork(
            &painter,
            rect,
            images,
            ui.ctx(),
            Some(&artwork),
            tokens,
            ArtworkShape::Square,
        );
    }
}

/// One playlist. `style` is `None` in the collapsed strip.
#[allow(clippy::too_many_arguments)]
fn entry(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    vm: &ViewModel,
    playlist: &SidebarPlaylist,
    rect: Rect,
    style: Option<SidebarView>,
    force: bool,
    back: bool,
    actions: &mut Vec<UiAction>,
) {
    let id = Id::unique(("sidebar-playlist", playlist.id.as_str()));
    let play_id = id.with("play");
    // Read before `interact`: on the frame Tab arrives, it already hands the
    // focus on, and the play button it should go to must exist this frame.
    let focused = ui.memory(|memory| memory.focused());
    let response = ui.interact(rect, id, Sense::click());
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("sidebar.playlist.{}", playlist.id),
        rect,
        response.has_focus()
    );
    let own_focused = focused == Some(id) || focused == Some(play_id);
    let hovered = force || ui.rect_contains_pointer(rect);
    let in_use = judge::in_use(ui, id, hovered, own_focused);
    let playing = vm.library.playing_id.as_deref() == Some(playlist.id.as_str());
    let track_state = vm.player.state.track_state;
    let audible = playing && matches!(track_state, VideoState::Playing | VideoState::Buffering);
    let open = matches!(&vm.route, Route::Playlist { id } if *id == playlist.id);
    if response.gained_focus() {
        ui.scroll_to_rect(rect, None);
    }

    let painter = ui.painter().clone();
    let surface = tokens.surface.to_color32();
    // Open is a small red mark, never a grey box: that is what hover looks like.
    let hover = paint::transition(ui, id.with("hover"), in_use);
    paint::hover_fill(&painter, rect, 10.0, tokens, hover);
    if open {
        if tokens.high_contrast {
            paint::gradient_rect(&painter, rect, 10.0, paint::selected_stops(tokens));
        }
        let height = (rect.height() - 24.0).max(12.0);
        let bar =
            Rect::from_center_size(pos2(rect.left() + 1.5, rect.center().y), vec2(3.0, height));
        paint::gradient_rect(&painter, bar, 1.5, paint::accent_stops(tokens));
    }
    let art = match style {
        None => Rect::from_center_size(rect.center(), Vec2::splat(STRIP_COVER)),
        Some(SidebarView::List) => Rect::from_min_size(
            pos2(rect.left() + 6.0, rect.center().y - ROW_COVER * 0.5),
            Vec2::splat(ROW_COVER),
        ),
        Some(SidebarView::Tiles) => Rect::from_min_size(rect.min, Vec2::splat(rect.width())),
    };
    cover(ui, tokens, images, art, playlist);

    let ink = if playing {
        accent_text(tokens, surface)
    } else if in_use {
        Color32::WHITE
    } else {
        text_color(tokens, surface)
    };
    let muted = muted_text(tokens, surface);
    let mut truncated = false;
    if let Some(style) = style {
        let (left, top, width) = match style {
            SidebarView::List => {
                // Room at the right for the playing bars.
                let right = if playing { 30.0 } else { 16.0 };
                (art.right() + 10.0, rect.center().y - 17.0, rect.right() - art.right() - right)
            }
            SidebarView::Tiles => (rect.left() + 2.0, art.bottom() + 5.0, rect.width() - 4.0),
        };
        let medium = crate::widgets::fonts::Weight::Medium;
        let name =
            crate::widgets::tile::elided_weight(ui, &playlist.title, (14.5, medium), ink, width, 1);
        let second = elided(ui, &kind_line(&playlist.id, playlist.count), 13.0, muted, width, 1);
        truncated = name.elided || second.elided;
        let below = top + name.size().y + 2.0;
        painter.galley(pos2(left, top), name, ink);
        painter.galley(pos2(left, below), second, muted);
        if playing && style == SidebarView::List {
            let at = pos2(rect.right() - 14.0, rect.center().y);
            let bars = Rect::from_center_size(at, Vec2::splat(14.0));
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("sidebar.playing.{}", playlist.id),
                bars,
                false
            );
            let icon = match track_state {
                VideoState::Playing => Icon::Equalizer,
                VideoState::Buffering => Icon::Spinner,
                _ => Icon::Play,
            };
            paint_icon(&painter, bars, icon, ink);
        }
    }

    let center = art.center();
    let radius = match style {
        Some(SidebarView::Tiles) => play_disc::diameter(art.width()) * 0.5,
        _ => 15.0,
    };
    let verb = if audible { "Pause" } else { "Play" };
    let face = if style == Some(SidebarView::List) && !(in_use || back) {
        // The list row shows the state at its right edge; the cover disc
        // appears in use with the correct pause/play glyph.
        None
    } else {
        play_disc::face(ui.ctx(), playing, in_use || back)
    };
    let mut play = false;
    let mut over_play = false;
    if in_use || back {
        let hit = Rect::from_center_size(center, Vec2::splat(radius * 2.0));
        let button = ui.interact(hit, play_id, Sense::click());
        crate::probe_record!(
            ui.ctx(),
            "main",
            &format!("sidebar.play.{}", playlist.id),
            hit,
            button.has_focus()
        );
        let name = format!("{verb} {}", playlist.title);
        button.widget_info(|| WidgetInfo::labeled(Role::Button, true, name.clone()));
        if let Some(icon) = face.filter(|_| in_use) {
            let hot = button.hovered() || button.has_focus();
            play_disc::paint(&painter, center, radius * 2.0, icon, hot, 1.0);
        }
        if button.has_focus() {
            paint_focus_ring(&painter, hit, tokens);
        }
        over_play = button.hovered();
        play = button.hover_tip(verb).clicked();
    } else if let Some(icon) = face {
        play_disc::paint(&painter, center, radius * 2.0, icon, false, 1.0);
    }

    let label = format!("{} — {}", playlist.title, count_line(&playlist.id, playlist.count));
    response.widget_info(|| WidgetInfo::selected(Role::Button, true, open, label.clone()));
    if response.has_focus() {
        paint_focus_ring(&painter, rect, tokens);
    }
    // Over the play button only its own tooltip shows.
    let response = if (style.is_none() || truncated) && !over_play {
        response.hover_tip(label)
    } else {
        response
    };
    let toggle = if playing {
        UiAction::PlayPause
    } else {
        UiAction::PlayPlaylist { playlist_id: playlist.id.clone() }
    };
    let route = Route::Playlist { id: playlist.id.clone() };
    let write_reason = crate::widgets::write_block::reason_for(vm);
    let menu_target = SidebarMenuTarget {
        playlist_id: &playlist.id,
        is_current: playing,
        is_playing: audible,
        can_remove: vm.mood != Mood::Focus && playlist.id != LIKED,
        writes_enabled: write_reason.is_none(),
        write_reason,
    };
    let menu_outcome = show_sidebar_playlist_menu(&response, tokens, &menu_target);
    let pointing = ui.rect_contains_pointer(rect);
    if let Some(prefetch) = prefetch_on_rest(
        ui,
        &response,
        &route,
        open || play || response.clicked(),
        pointing || own_focused || response.has_focus(),
    ) {
        actions.push(UiAction::PrefetchRoute { route: prefetch });
    }
    if play {
        actions.push(toggle.clone());
    } else if response.clicked() {
        actions.push(UiAction::Navigate(route.clone()));
    }
    match menu_outcome {
        Some(SidebarMenuOutcome::Open) => actions.push(UiAction::Navigate(route)),
        Some(SidebarMenuOutcome::Toggle) => actions.push(toggle),
        Some(SidebarMenuOutcome::Remove) => actions.push(UiAction::SetLibrary {
            target: LibraryTarget::Playlist { playlist_id: playlist.id.clone() },
            add: false,
        }),
        None => {}
    }
}

/// Invented playlists for screenshots, demos and tests.
pub fn demo_library(count: usize) -> LibrarySidebarVm {
    const NAMES: [&str; 8] = [
        "Late night focus",
        "Sunday morning",
        "Running",
        "Road trip",
        "Dinner party",
        "Deep house",
        "Rainy day",
        "Gym",
    ];
    let art = |seed: usize| Artwork {
        fallback: None,
        source: ArtworkSource::Generated { seed: seed as u64 * 977 + 3 },
        width: 226,
        height: 226,
    };
    const RECAPS: [&str; 3] = ["2026 Recap", "September-November Recap", "June-August Recap '26"];
    let playlists: Vec<SidebarPlaylist> = (0..count)
        .map(|index| {
            if let Some(title) = index.checked_sub(8).and_then(|at| RECAPS.get(at)) {
                let id = format!("PLdemo_recap_{index}");
                return SidebarPlaylist {
                    artwork: Some(Artwork::fallback(ytm_api::CoverFallback::new(&id, title))),
                    id,
                    title: (*title).to_owned(),
                    count: Some(24),
                };
            }
            SidebarPlaylist {
                id: format!("PLdemo_side_{index}"),
                title: match index / NAMES.len() {
                    0 => NAMES[index].to_owned(),
                    round => format!("{} {}", NAMES[index % NAMES.len()], round + 1),
                },
                count: Some(12 + (index as u32 * 7) % 190),
                artwork: Some(art(index)),
            }
        })
        .collect();
    LibrarySidebarVm {
        liked: Some(SidebarPlaylist {
            id: LIKED.to_owned(),
            title: "Liked songs".to_owned(),
            count: Some(284),
            artwork: None,
        }),
        playlists: Arc::from(playlists),
        state: SidebarState::Ready,
        has_more: false,
        playing_id: (count > 1).then(|| "PLdemo_side_1".to_owned()),
    }
}
