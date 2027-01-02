//! Shared page building blocks: headers, skeletons, empty/error/sign-in states,
//! virtualized track lists and virtualized card grids.

use egui::{Align, Layout, RichText, ScrollArea, Sense, Ui, Vec2, vec2};
use ytm_api::{ApiError, MediaItem, PageToken, Track};

use crate::UiAction;
use crate::artwork_prefetch::{SIZE_ROW, look_ahead};
use crate::images::{ArtworkRequest, ArtworkStore};
use crate::route::Route;
use crate::theme::ThemeTokens;
use crate::widgets::add_to_playlist::AddToPlaylistState;
use crate::widgets::bidi::display_text;
use crate::widgets::card::{CardOptions, card_height, show_card};
use crate::widgets::controls::{ButtonKind, button};
use crate::widgets::icons::Icon;
use crate::widgets::shelf::SHELF_GAP;
use crate::widgets::skeleton::Skeleton;
use crate::widgets::style::{accent_text, danger_text, muted_text, panel_frame, text_color};
use crate::widgets::track_row::artwork_rect;
use crate::widgets::track_row::{
    RowPlaylistEdit, TRACK_ROW_HEIGHT, TrackRowOptions, show_track_row,
};
use crate::widgets::virtual_list::{self, show_uniform_rows};

/// Vertical gap between virtual list rows.
pub const LIST_ROW_GAP: f32 = 2.0;

/// Standard page title + optional muted subtitle.
pub fn page_header(ui: &mut Ui, tokens: &ThemeTokens, title: &str, subtitle: Option<&str>) {
    let bg = tokens.background.to_color32();
    ui.label(
        RichText::new(display_text(title).as_ref())
            .size(29.0)
            .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
            .color(text_color(tokens, bg)),
    );
    if let Some(subtitle) = subtitle {
        ui.label(
            RichText::new(display_text(subtitle).as_ref()).size(14.0).color(muted_text(tokens, bg)),
        );
    }
}

/// A track row while it loads: the cover, the two lines and the controls sit
/// where the real row has them.
fn track_row_skeleton(sk: Skeleton, painter: &egui::Painter, rect: egui::Rect) {
    let art = artwork_rect(rect);
    sk.paint(painter, art, 6);
    let left = art.right() + 8.0;
    let right = rect.right() - 6.0;
    let room = (right - left - 140.0).max(60.0);
    sk.bar(painter, left, rect.top() + 18.0, (room * 0.42).clamp(60.0, 260.0), 15.0);
    sk.bar(painter, left, rect.top() + 39.0, (room * 0.25).clamp(48.0, 170.0), 14.0);
    // The duration, left of the like and menu buttons.
    sk.bar(painter, right - 68.0 - 40.0, rect.center().y, 34.0, 13.0);
}

/// The row over a list (title or count, and "Load more"). It is always as tall
/// as the button, with or without one, so a skeleton can know where rows start.
pub fn heading_row<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = HEADING_ROW;
        ui.horizontal(add).inner
    })
    .inner
}

const HEADING_ROW: f32 = 36.0;

/// Which detail header a page wears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hero {
    /// Playlist and album: a square cover.
    Collection,
    /// Artist: a round picture.
    Artist,
    /// Podcast show.
    Podcast,
}

/// Skeleton for a detail page (album, playlist, artist, podcast).
pub fn loading_hero_page(ui: &mut Ui, tokens: &ThemeTokens, hero: Hero) {
    let sk = Skeleton::begin(ui, tokens, "hero-page");
    let avail = ui.available_width();
    let circle = hero == Hero::Artist;
    let side = if circle { 112.0 } else { 152.0 };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 18.0;
        sk.block(ui, Vec2::splat(side), if circle { 56 } else { 12 });
        ui.vertical(|ui| {
            let text = (avail - side - 18.0).max(120.0);
            if circle {
                ui.add_space(4.0);
                sk.line(ui, (text * 0.42).clamp(140.0, 320.0), 29.0);
                sk.line(ui, 150.0, 13.5);
                ui.add_space(4.0);
                sk.line(ui, (text * 0.6).clamp(140.0, 420.0), 13.5);
            } else {
                sk.line(ui, 68.0, 13.0);
                sk.line(ui, (text * 0.48).clamp(140.0, 360.0), 28.0);
                sk.line(ui, (text * 0.28).clamp(100.0, 220.0), 14.0);
                if hero != Hero::Podcast {
                    sk.line(ui, 130.0, 13.0);
                }
                // Most have a short description.
                ui.add_space(3.0);
                sk.line(ui, (text * 0.34).clamp(120.0, 300.0), 13.0);
            }
            let widths: &[f32] = match hero {
                Hero::Collection => &[102.0, 106.0, 34.0],
                Hero::Artist => &[104.0, 120.0],
                Hero::Podcast => &[],
            };
            if !widths.is_empty() {
                ui.add_space(if circle { 10.0 } else { 9.0 });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                    for &width in widths {
                        let height = if width < 40.0 { width } else { 36.0 };
                        sk.block(ui, vec2(width, height), 8);
                    }
                });
            }
        });
    });
    ui.add_space(if circle { 14.0 } else { 10.0 });
    if circle {
        ui.horizontal(|ui| {
            sk.line(ui, 80.0, 20.0);
        });
    } else {
        heading_row(ui, |ui| sk.line(ui, 80.0, 17.5));
    }
    ui.add_space(4.0);
    ScrollArea::vertical().id_salt("loading-hero-rows").auto_shrink([false, false]).show(
        ui,
        |ui| {
            if circle {
                // The artist's few songs are laid out one by one.
                for _ in 0..5 {
                    let (rect, _) = ui.allocate_exact_size(
                        vec2(ui.available_width(), TRACK_ROW_HEIGHT),
                        Sense::hover(),
                    );
                    track_row_skeleton(sk, ui.painter(), rect);
                    ui.add_space(2.0);
                }
            } else {
                rows(ui, sk, 8);
            }
        },
    );
}

/// Track rows at the pitch of the virtualised list.
fn rows(ui: &mut Ui, sk: Skeleton, count: usize) {
    let width = ui.available_width();
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for _ in 0..count {
            let (rect, _) = ui
                .allocate_exact_size(vec2(width, TRACK_ROW_HEIGHT + LIST_ROW_GAP), Sense::hover());
            let row = egui::Rect::from_min_size(rect.min, vec2(width, TRACK_ROW_HEIGHT));
            track_row_skeleton(sk, ui.painter(), row);
        }
    });
}

/// Skeleton rows matching the exact track row pitch.
pub fn loading_rows(ui: &mut Ui, tokens: &ThemeTokens, count: usize) {
    let sk = Skeleton::begin(ui, tokens, "rows");
    rows(ui, sk, count);
}

/// Scrollable list skeleton filling the remaining page height.
pub fn loading_list(ui: &mut Ui, tokens: &ThemeTokens, count: usize) {
    ScrollArea::vertical().id_salt("loading-list").auto_shrink([false, false]).show(ui, |ui| {
        loading_rows(ui, tokens, count);
    });
}

/// A media card while it loads.
fn card_skeleton(ui: &mut Ui, sk: Skeleton, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, card_height(width)), Sense::hover());
    let painter = ui.painter();
    sk.paint(painter, egui::Rect::from_min_size(rect.min, Vec2::splat(width)), 10);
    sk.bar(painter, rect.left(), rect.top() + width + 16.0, width * 0.72, 15.0);
    sk.bar(painter, rect.left(), rect.top() + width + 35.0, width * 0.5, 13.0);
}

/// Shelves (heading and a row of cards) while they load.
fn shelves(ui: &mut Ui, sk: Skeleton, card_width: f32, count: usize) {
    let columns = ((ui.available_width() + SHELF_GAP) / (card_width + SHELF_GAP)).ceil() as usize;
    for shelf in 0..count {
        sk.line(ui, 150.0 + shelf as f32 * 24.0, 21.0);
        ui.add_space(6.0);
        let (area, _) = ui.allocate_exact_size(
            vec2(ui.available_width(), card_height(card_width) + 4.0),
            Sense::hover(),
        );
        let mut row = ui.new_child(egui::UiBuilder::new().max_rect(area));
        row.set_clip_rect(area.intersect(ui.clip_rect()));
        row.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = SHELF_GAP;
            for _ in 0..columns.max(1) {
                card_skeleton(ui, sk, card_width);
            }
        });
        ui.add_space(14.0);
    }
}

/// Skeleton for the home shelves, inside the page's own scroll area.
pub fn loading_home(ui: &mut Ui, tokens: &ThemeTokens, card_width: f32) {
    let sk = Skeleton::begin(ui, tokens, "home-shelves");
    shelves(ui, sk, card_width, 3);
}

/// Skeleton for Explore and its detail pages under their real header.
pub fn loading_explore(ui: &mut Ui, tokens: &ThemeTokens, card_width: f32) {
    let sk = Skeleton::begin(ui, tokens, "explore");
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for width in [150.0, 108.0, 164.0] {
            sk.block(ui, vec2(width, 36.0), 8);
        }
    });
    ui.add_space(12.0);
    sk.line(ui, 170.0, 21.0);
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
        for width in [88.0, 112.0, 76.0, 96.0, 120.0, 84.0, 104.0, 92.0] {
            sk.block(ui, vec2(width, 30.0), 15);
        }
    });
    ui.add_space(12.0);
    shelves(ui, sk, card_width, 2);
}

/// Skeleton card grid matching the real card grid pitch.
pub fn loading_card_grid(ui: &mut Ui, tokens: &ThemeTokens, count: usize) {
    let sk = Skeleton::begin(ui, tokens, "card-grid");
    let (columns, card_width) = grid_metrics(ui.available_width());
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for _ in 0..count {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = SHELF_GAP;
                for _ in 0..columns {
                    card_skeleton(ui, sk, card_width);
                }
            });
            ui.add_space(10.0);
        }
    });
}

/// Options for a virtualized track list.
#[derive(Debug, Clone, Copy)]
pub struct TrackListOptions<'a> {
    /// Source playlist id passed through in `PlayTrack`.
    pub playlist_id: Option<&'a str>,
    /// When the playlist is editable, its id (enables move/remove menu items).
    pub editable_playlist: Option<&'a str>,
    /// Show the album column on wide layouts.
    pub show_album: bool,
    /// Show 1-based row numbers.
    pub show_numbers: bool,
    /// Show cover artwork thumbnails.
    pub show_artwork: bool,
    /// Show per-row like buttons.
    pub show_like: bool,
    /// Base index passed as `PlayTrack.queue_index` (usually `Some(0)`).
    pub play_queue_start: Option<usize>,
    /// Visual-review hook: force menu open for this visible row index.
    pub force_menu_row: Option<usize>,
    /// Stable scroll-area id salt.
    pub id_salt: &'a str,
    /// Whether the current song is paused.
    pub current_paused: bool,
    /// Songs marked not interested in suggestions.
    pub not_interested: &'a std::collections::HashSet<String>,
}

fn empty_not_interested() -> &'static std::collections::HashSet<String> {
    static EMPTY: std::sync::OnceLock<std::collections::HashSet<String>> =
        std::sync::OnceLock::new();
    EMPTY.get_or_init(std::collections::HashSet::new)
}

impl Default for TrackListOptions<'_> {
    fn default() -> Self {
        Self {
            playlist_id: None,
            editable_playlist: None,
            show_album: true,
            show_numbers: false,
            show_artwork: true,
            show_like: true,
            play_queue_start: Some(0),
            force_menu_row: None,
            id_salt: "track-list",
            current_paused: false,
            not_interested: empty_not_interested(),
        }
    }
}

/// Renders a virtualized track list filling the remaining height.
#[allow(clippy::too_many_arguments)]
pub fn render_track_list(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    dialog: &mut AddToPlaylistState,
    tracks: &[Track],
    options: TrackListOptions<'_>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    render_track_list_ordered(ui, tokens, images, dialog, tracks, None, options, now_playing_id)
}

/// Renders a virtualized track list in a cached display order.
///
/// `order` maps visible row indices to source indices (used by library sorting
/// and filtering without cloning tracks); `None` means natural order.
#[allow(clippy::too_many_arguments)]
pub fn render_track_list_ordered(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    dialog: &mut AddToPlaylistState,
    tracks: &[Track],
    order: Option<&[usize]>,
    options: TrackListOptions<'_>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let total_rows = order.map_or(tracks.len(), |indices| indices.len());
    if total_rows == 0 {
        return actions;
    }
    let show_play_count = tracks
        .iter()
        .any(|track| track.play_count.as_ref().is_some_and(|c| !c.text.trim().is_empty()));
    let mut seen = (total_rows, 0);
    let _ = virtual_list::show_uniform_rows(
        ui,
        options.id_salt,
        TRACK_ROW_HEIGHT,
        total_rows,
        LIST_ROW_GAP,
        |row_ui, row_index, _rect| {
            seen = (seen.0.min(row_index), seen.1.max(row_index + 1));
            let index = order.map_or(row_index, |indices| indices[row_index]);
            let track = &tracks[index];
            let editable = options.editable_playlist.map(|playlist_id| RowPlaylistEdit {
                playlist_id,
                index,
                prev_video_id: index
                    .checked_sub(1)
                    .and_then(|i| tracks.get(i))
                    .map(|t| t.video_id.as_str()),
                prev_set_video_id: index
                    .checked_sub(1)
                    .and_then(|i| tracks.get(i))
                    .and_then(|t| t.set_video_id.as_deref()),
                next_video_id: tracks.get(index + 1).map(|t| t.video_id.as_str()),
                next_next_video_id: tracks.get(index + 2).map(|t| t.video_id.as_str()),
                next_next_set_video_id: tracks
                    .get(index + 2)
                    .and_then(|t| t.set_video_id.as_deref()),
            });
            let row_options = TrackRowOptions {
                number: options.show_numbers.then_some(index + 1),
                playlist_id: options.playlist_id,
                queue_index: None,
                queue_len: None,
                play_queue_index: options.play_queue_start.map(|start| start + index),
                source: None,
                editable_playlist: editable,
                show_album: options.show_album,
                show_artwork: options.show_artwork,
                show_like: options.show_like,
                is_current: now_playing_id == Some(track.video_id.as_str()),
                current_paused: options.current_paused,
                not_interested: options.not_interested.contains(&track.video_id),
                show_play_count,
            };
            let response = show_track_row(
                row_ui,
                tokens,
                images,
                track,
                &row_options,
                options.force_menu_row == Some(index),
            );
            if let Some(action) = response.action {
                actions.push(action);
            }
            if let Some(target) = response.open_playlist_dialog {
                dialog.open(target);
            }
        },
    );
    if options.show_artwork {
        look_ahead(ui, images, options.id_salt, seen, total_rows, |row| {
            let track = &tracks[order.map_or(row, |indices| indices[row])];
            let url = track.artwork.as_ref()?.url_str()?;
            Some(ArtworkRequest::new(url, SIZE_ROW))
        });
    }
    actions
}

/// Computes grid columns and card width for the available width.
pub fn grid_metrics(available_width: f32) -> (usize, f32) {
    let avail = available_width.max(160.0);
    let min_card = if avail > 1400.0 { 150.0 } else { 126.0 };
    let gap = 14.0;
    let columns = ((avail + gap) / (min_card + gap)).floor().max(1.0) as usize;
    let width = ((avail - gap * (columns.saturating_sub(1) as f32)) / columns as f32)
        .floor()
        .clamp(96.0, 190.0);
    (columns, width)
}

/// Renders a virtualized grid of cards (only visible rows build cards).
#[allow(clippy::too_many_arguments)]
pub fn render_card_grid(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    items: &[MediaItem],
    now_playing_id: Option<&str>,
    id_salt: &str,
) -> Vec<UiAction> {
    render_card_grid_ordered(ui, tokens, images, items, None, now_playing_id, None, id_salt)
}

/// Renders a virtualized card grid in a cached display order.
#[allow(clippy::too_many_arguments)]
pub fn render_card_grid_ordered(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    items: &[MediaItem],
    order: Option<&[usize]>,
    now_playing_id: Option<&str>,
    playing_playlist: Option<&str>,
    id_salt: &str,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let total_items = order.map_or(items.len(), |indices| indices.len());
    if total_items == 0 {
        return actions;
    }
    let (columns, card_width) = grid_metrics(ui.available_width());
    let row_height = card_height(card_width) + 10.0;
    let rows = total_items.div_ceil(columns);
    let mut visible_prefetch = Vec::new();
    let mut seen = (total_items, 0);
    let _ = show_uniform_rows(ui, id_salt, row_height, rows, 0.0, |row_ui, row_index, _rect| {
        seen.0 = seen.0.min(row_index * columns);
        seen.1 = seen.1.max(((row_index + 1) * columns).min(total_items));
        row_ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            let start = row_index * columns;
            let end = (start + columns).min(total_items);
            virtual_list::bump_cards(end.saturating_sub(start));
            for position in start..end {
                let source = order.map_or(position, |indices| indices[position]);
                let item = &items[source];
                let plays_playlist = playing_playlist.is_some_and(|playing| {
                    [item.playlist_id.as_deref(), Some(item.id.as_str())].into_iter().flatten().any(
                        |candidate| candidate.strip_prefix("VL").unwrap_or(candidate) == playing,
                    )
                });
                let current = plays_playlist
                    || now_playing_id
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
            }
        });
    });
    look_ahead(ui, images, id_salt, seen, total_items, |position| {
        let item = &items[order.map_or(position, |indices| indices[position])];
        let url = item.artwork.as_ref()?.url_str()?;
        Some(ArtworkRequest::new(url, [card_width, card_width]))
    });
    if !visible_prefetch.is_empty() {
        actions.push(UiAction::PrefetchVisible { routes: visible_prefetch });
    }
    actions
}

/// Formats "N songs · M min" style metadata.
pub fn count_duration_label(count: u32, duration_secs: u32) -> String {
    let songs =
        if count == 1 { "1 song".to_owned() } else { format!("{} songs", with_thousands(count)) };
    if duration_secs == 0 {
        return songs;
    }
    let minutes = duration_secs / 60;
    if minutes >= 60 {
        let hours = minutes / 60;
        let rest = minutes % 60;
        if rest == 0 {
            format!("{songs} · {hours} hr")
        } else {
            format!("{songs} · {hours} hr {rest} min")
        }
    } else if minutes == 0 {
        format!("{songs} · under a minute")
    } else {
        format!("{songs} · {minutes} min")
    }
}

fn with_thousands(count: u32) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    let leading = digits.len() % 3;
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (index + 3 - leading).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Truncates long descriptive text to a readable blurb.
pub fn blurb(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out = out.trim_end().to_owned();
    out.push('…');
    out
}

/// Error panel with a useful retry action (and sign-in prompt when needed).
pub fn error_state(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    what: &str,
    error: &ApiError,
) -> Vec<UiAction> {
    if error.requires_sign_in() {
        return signed_out_state(ui, tokens, matches!(error, ApiError::SessionExpired));
    }
    let mut actions = Vec::new();
    let bg = tokens.surface.to_color32();
    let (title, message) = match error {
        ApiError::Offline => ("You're offline", "Check your connection and try again.".to_owned()),
        ApiError::Network(_) => {
            ("Can't connect", "Check your internet connection and try again.".to_owned())
        }
        ApiError::RateLimited { retry_after_secs } => (
            "Slow down a moment",
            match retry_after_secs {
                Some(secs) => {
                    format!("YouTube Music asked us to wait about {secs} seconds before retrying.")
                }
                None => "YouTube Music asked us to wait a moment before retrying.".to_owned(),
            },
        ),
        ApiError::NotFound(_) => (
            "Not available",
            "This item may have been removed or isn't available anymore.".to_owned(),
        ),
        ApiError::InvalidArgument(_) => {
            ("Something went wrong", "That didn't work. Try again.".to_owned())
        }
        ApiError::Parse(_) => (
            "Something went wrong",
            "YouTube Music sent something we couldn't read. Try again in a moment.".to_owned(),
        ),
        ApiError::Server { .. } => (
            "YouTube Music is having trouble",
            "YouTube Music couldn't complete that right now. Try again in a moment.".to_owned(),
        ),
        ApiError::Unavailable(_) => {
            ("Not available yet", "This isn't available right now. Try again later.".to_owned())
        }
        ApiError::Cancelled => ("Cancelled", "That was cancelled.".to_owned()),
        ApiError::NotSignedIn | ApiError::SessionExpired => unreachable!(),
    };
    centered_panel(ui, tokens, |ui| {
        let icon_rect = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover()).0;
        ui.painter().circle_filled(icon_rect.center(), 22.0, tokens.surface_alt.to_color32());
        crate::widgets::icons::paint_icon(
            ui.painter(),
            egui::Rect::from_center_size(icon_rect.center(), Vec2::splat(24.0)),
            Icon::Warning,
            danger_text(tokens, tokens.surface_alt.to_color32()),
        );
        ui.add_space(10.0);
        let heading = format!("Couldn't load {what}");
        ui.label(
            RichText::new(display_text(&heading).as_ref())
                .size(19.0)
                .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
                .color(text_color(tokens, bg)),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(display_text(title).as_ref())
                .size(14.5)
                .family(crate::widgets::fonts::face(
                    ui.ctx(),
                    crate::widgets::fonts::Weight::SemiBold,
                ))
                .color(danger_text(tokens, bg)),
        );
        ui.add_space(2.0);
        ui.add(
            egui::Label::new(
                RichText::new(display_text(&message).as_ref())
                    .size(13.5)
                    .color(muted_text(tokens, bg)),
            )
            .wrap(),
        );
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            let retry = button(
                ui,
                tokens,
                "Try again",
                Some(Icon::Retry),
                ButtonKind::Primary,
                false,
                true,
                116.0,
            );
            if retry.clicked() {
                actions.push(UiAction::Refresh);
            }
            if !error.is_retryable() {
                let home = button(
                    ui,
                    tokens,
                    "Go home",
                    Some(Icon::Home),
                    ButtonKind::Secondary,
                    false,
                    true,
                    108.0,
                );
                if home.clicked() {
                    actions.push(UiAction::Navigate(Route::Home));
                }
            }
        });
    });
    actions
}

/// Sign-in prompt used for signed-out library/history and expired sessions.
pub fn signed_out_state(ui: &mut Ui, tokens: &ThemeTokens, expired: bool) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let bg = tokens.surface.to_color32();
    centered_panel(ui, tokens, |ui| {
        let icon_rect = ui.allocate_exact_size(Vec2::splat(48.0), Sense::hover()).0;
        ui.painter().circle_filled(icon_rect.center(), 24.0, tokens.surface_alt.to_color32());
        crate::widgets::icons::paint_icon(
            ui.painter(),
            egui::Rect::from_center_size(icon_rect.center(), Vec2::splat(24.0)),
            Icon::Lock,
            accent_text(tokens, tokens.surface_alt.to_color32()),
        );
        ui.add_space(10.0);
        let shown_title = if expired { "Your sign-in expired" } else { "Sign in to YouTube Music" };
        ui.label(
            RichText::new(shown_title)
                .size(20.0)
                .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
                .color(text_color(tokens, bg)),
        );
        ui.add_space(4.0);
        let shown_message = if expired {
            "Sign in again to get back to your library, likes and listening history."
        } else {
            "Your library, liked songs, playlists and history appear after signing in."
        };
        ui.add(
            egui::Label::new(RichText::new(shown_message).size(14.0).color(muted_text(tokens, bg)))
                .wrap(),
        );
        ui.add_space(14.0);
        let sign_in = button(
            ui,
            tokens,
            "Sign in",
            Some(Icon::Lock),
            ButtonKind::Primary,
            false,
            true,
            118.0,
        );
        if sign_in.clicked() {
            actions.push(UiAction::OpenSignIn);
        }
    });
    actions
}

/// Centered empty state with an optional primary action.
pub fn empty_state(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    icon: Icon,
    title: &str,
    message: &str,
    action: Option<(&str, Icon, UiAction)>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let bg = tokens.surface.to_color32();
    centered_panel(ui, tokens, |ui| {
        let icon_rect = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover()).0;
        ui.painter().circle_filled(icon_rect.center(), 22.0, tokens.surface_alt.to_color32());
        crate::widgets::icons::paint_icon(
            ui.painter(),
            egui::Rect::from_center_size(icon_rect.center(), Vec2::splat(23.0)),
            icon,
            muted_text(tokens, tokens.surface_alt.to_color32()),
        );
        ui.add_space(10.0);
        ui.label(
            RichText::new(display_text(title).as_ref())
                .size(18.0)
                .family(crate::widgets::fonts::face(
                    ui.ctx(),
                    crate::widgets::fonts::Weight::SemiBold,
                ))
                .color(text_color(tokens, bg)),
        );
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(display_text(message).as_ref())
                    .size(13.5)
                    .color(muted_text(tokens, bg)),
            )
            .wrap(),
        );
        if let Some((label, action_icon, action)) = action {
            ui.add_space(14.0);
            let btn = button(
                ui,
                tokens,
                label,
                Some(action_icon),
                ButtonKind::Secondary,
                false,
                true,
                120.0,
            );
            if btn.clicked() {
                actions.push(action);
            }
        }
    });
    actions
}

/// Draws a centered, bounded-width panel used by empty/error/sign-in states.
pub fn centered_panel(ui: &mut Ui, tokens: &ThemeTokens, add: impl FnOnce(&mut Ui)) {
    let avail = ui.available_size();
    let width = avail.x.min(460.0);
    let top = ((avail.y - 190.0) * 0.5).clamp(8.0, 260.0);
    ui.allocate_ui_with_layout(vec2(avail.x, avail.y), Layout::top_down(Align::Center), |ui| {
        ui.add_space(top);
        panel_frame(tokens, 18).show(ui, |ui| {
            ui.set_width((width - 36.0).max(220.0));
            ui.vertical_centered(|ui| add(ui));
        });
    });
}

/// Shows a "Load more" button when a continuation cursor exists.
pub fn load_more_button(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    continuation: Option<&PageToken>,
) -> Option<UiAction> {
    continuation?;
    let btn = button(ui, tokens, "Load more", None, ButtonKind::Secondary, false, true, 116.0);
    btn.clicked().then_some(UiAction::LoadMore)
}

/// Draws a rounded header cover using the artwork pipeline.
pub fn hero_artwork(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    artwork: Option<&ytm_api::Artwork>,
    size: f32,
    shape: crate::widgets::artwork::ArtworkShape,
    alt: &str,
) -> egui::Response {
    crate::widgets::artwork::show_artwork(
        ui,
        images,
        artwork,
        Vec2::splat(size),
        tokens,
        Sense::hover(),
        shape,
        Some(alt),
    )
}

/// A row of page actions; returns the collected actions.
pub fn action_row(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> Vec<UiAction>) -> Vec<UiAction> {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
        add(ui)
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_duration_label_formats_thousands_and_hours() {
        assert_eq!(count_duration_label(1, 30), "1 song · under a minute");
        assert_eq!(count_duration_label(2, 180), "2 songs · 3 min");
        assert_eq!(count_duration_label(5000, 900_000), "5,000 songs · 250 hr");
        assert_eq!(count_duration_label(1200, 5_400), "1,200 songs · 1 hr 30 min");
    }
}
