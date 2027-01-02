//! Virtualization-friendly track row with artwork, metadata, like and menu.

use crate::widgets::playing::paint_playing;
use egui::{
    Align, Color32, CornerRadius, CursorIcon, Label, Layout, Rect, Response, RichText, Sense, Ui,
    UiBuilder, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};
use ytm_api::{ArtistRef, LikeState, LikeTarget, Track};

use crate::UiAction;
use crate::images::ArtworkStore;
use crate::theme::ThemeTokens;
use crate::widgets::add_to_playlist::PlaylistDialogTarget;
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::bidi::display_text;
use crate::widgets::context_menu::{
    MenuTarget, PlaylistEditMenu, TrackMenuOutcome, show_track_menus,
};
use crate::widgets::controls::{ControlResponse, HoverTip as _, fit_text, icon_button_at};
use crate::widgets::format_duration;
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::paint;
use crate::widgets::style::{
    accent_text, muted_text, paint_focus_ring, selection_fill, text_color,
};
use crate::widgets::write_block;

/// Fixed height of a track row (including its internal padding).
pub const TRACK_ROW_HEIGHT: f32 = 56.0;

/// Minimum row width before the play-count column is hidden.
pub const PLAY_COUNT_MIN_WIDTH: f32 = 600.0;

/// Width reserved for the right-aligned play-count column.
const PLAY_COUNT_WIDTH: f32 = 104.0;

/// Editable-playlist context for one row.
#[derive(Debug, Clone, Copy)]
pub struct RowPlaylistEdit<'a> {
    /// Playlist id.
    pub playlist_id: &'a str,
    /// Zero-based row index.
    pub index: usize,
    /// Video id before this row.
    pub prev_video_id: Option<&'a str>,
    /// Per-entry playlist id before this row.
    pub prev_set_video_id: Option<&'a str>,
    /// Video id after this row.
    pub next_video_id: Option<&'a str>,
    /// Video id two rows after this row.
    pub next_next_video_id: Option<&'a str>,
    /// Per-entry playlist id two rows after this row.
    pub next_next_set_video_id: Option<&'a str>,
}

/// Rendering options for one track row.
#[derive(Debug, Clone, Copy)]
pub struct TrackRowOptions<'a> {
    /// Display number (1-based); `None` hides the number column.
    pub number: Option<usize>,
    /// Source playlist/album id passed through in `PlayTrack`.
    pub playlist_id: Option<&'a str>,
    /// Queue index when rendered on the queue page (for `QueueRemove`/`QueueMove`).
    pub queue_index: Option<usize>,
    /// Queue length when rendered on the queue page (for move-down bounds).
    pub queue_len: Option<usize>,
    /// Playback queue index passed through in `PlayTrack`.
    pub play_queue_index: Option<usize>,
    /// Optional source label shown on queue rows (e.g. "Album", "Radio").
    pub source: Option<&'a str>,
    /// Editable playlist context, when applicable.
    pub editable_playlist: Option<RowPlaylistEdit<'a>>,
    /// Whether to show the album column on wide layouts.
    pub show_album: bool,
    /// Whether to show the cover thumbnail.
    pub show_artwork: bool,
    /// Whether to show the like button.
    pub show_like: bool,
    /// Whether this row is the currently playing/selected track.
    pub is_current: bool,
    /// Whether the current track is paused.
    pub current_paused: bool,
    /// Whether the song is marked not interested in suggestions.
    pub not_interested: bool,
    /// Whether this list reserves the play-count column (when any row has a count).
    pub show_play_count: bool,
}

impl Default for TrackRowOptions<'_> {
    fn default() -> Self {
        Self {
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
            is_current: false,
            current_paused: false,
            not_interested: false,
            show_play_count: false,
        }
    }
}

/// Outcome of rendering one track row.
#[derive(Debug, Clone, Default)]
pub struct TrackRowResponse {
    /// Action emitted by a click or menu selection.
    pub action: Option<UiAction>,
    /// Request to open the local add-to-playlist dialog.
    pub open_playlist_dialog: Option<PlaylistDialogTarget>,
    /// The cover of a queue row, which the page drags to reorder.
    pub drag: Option<Response>,
}

/// Where the cover sits in the row at `row`.
pub(crate) fn artwork_rect(row: Rect) -> Rect {
    Rect::from_center_size(pos2(row.left() + 60.0, row.center().y), Vec2::splat(40.0))
}

/// Renders artist names inline, making every artist with a browse id a link
/// that opens the artist page. Artists without an id stay plain text.
pub(crate) fn artist_links_inline(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    artists: &[ArtistRef],
    size: f32,
    base_color: Color32,
    hover_color: Color32,
    empty_text: &str,
) -> Option<UiAction> {
    let mut action = None;
    if artists.is_empty() {
        if !empty_text.is_empty() {
            let shown = display_text(empty_text);
            ui.add(
                Label::new(RichText::new(shown.as_ref()).size(size).color(base_color))
                    .truncate()
                    .selectable(false),
            );
        }
        return None;
    }
    let font = egui::FontId::proportional(size);
    let measure_painter = ui.painter().clone();
    let measure = |text: &str| {
        measure_painter.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER).size().x
    };
    let names: Vec<String> = artists.iter().map(|a| display_text(&a.name).into_owned()).collect();
    let full_line = names.join(", ");
    let available = ui.available_width();
    let ellipsis_width = measure("…");
    let fits = measure(&full_line) <= available + 0.5;
    let mut rendered = 0;
    while rendered < artists.len() {
        if !fits {
            let prefix = if rendered == 0 { "" } else { ", " };
            let segment = format!("{prefix}{}", names[rendered]);
            let last = rendered + 1 == artists.len();
            let reserve = if last { 0.0 } else { ellipsis_width };
            if measure(&segment) + reserve > ui.available_width() + 0.5 {
                break;
            }
        }
        if rendered > 0 {
            ui.add(Label::new(RichText::new(", ").size(size).color(base_color)).selectable(false));
        }
        let id = artists[rendered].id.as_deref().map(str::trim).filter(|id| !id.is_empty());
        match id {
            Some(id) => {
                let control =
                    inline_link(ui, tokens, &names[rendered], size, base_color, hover_color);
                if control.clicked() {
                    action =
                        Some(UiAction::Navigate(crate::route::Route::Artist { id: id.to_owned() }));
                }
            }
            None => {
                ui.add(
                    Label::new(RichText::new(&names[rendered]).size(size).color(base_color))
                        .selectable(false),
                );
            }
        }
        rendered += 1;
    }
    if rendered < artists.len() {
        let mut rest = String::new();
        if rendered > 0 {
            rest.push_str(", ");
        }
        rest.push_str(&names[rendered..].join(", "));
        let fits = measure(&rest) <= ui.available_width() + 0.5;
        let response = ui.add(
            Label::new(RichText::new(&rest).size(size).color(base_color))
                .truncate()
                .show_tooltip_when_elided(false)
                .selectable(false),
        );
        if !fits {
            response.hover_tip(full_line);
        }
    }
    action
}

fn inline_link(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    shown: &str,
    size: f32,
    base: Color32,
    hover: Color32,
) -> ControlResponse {
    let response = ui.add(
        Label::new(RichText::new(shown).size(size).color(base))
            .sense(Sense::click())
            .selectable(false),
    );
    let hovered = response.hovered();
    let focused = response.has_focus();
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    if hovered {
        ui.painter().line_segment(
            [
                pos2(response.rect.left(), response.rect.bottom() - 1.0),
                pos2(response.rect.right(), response.rect.bottom() - 1.0),
            ],
            egui::Stroke::new(1.0, hover),
        );
    }
    if focused {
        paint_focus_ring(ui.painter(), response.rect.expand(2.0), tokens);
    }
    let keyboard = focused
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        });
    let activated = response.clicked() || keyboard;
    response.widget_info(|| WidgetInfo::labeled(Role::Link, true, shown.to_owned()));
    ControlResponse::new(response, activated)
}

/// Horizontal bounds of the play-count column, or `None` when hidden.
fn play_count_column(right: f32, width: f32, show: bool) -> Option<(f32, f32)> {
    (show && width >= PLAY_COUNT_MIN_WIDTH).then_some((right - PLAY_COUNT_WIDTH, right))
}

/// Renders a track row. The caller's layout must give it a full-width slot of
/// [`TRACK_ROW_HEIGHT`] (the row allocates that exact size).
pub fn show_track_row(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    track: &Track,
    options: &TrackRowOptions<'_>,
    force_menu_open: bool,
) -> TrackRowResponse {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, TRACK_ROW_HEIGHT), Sense::hover());
    let row_id = ui.scope_id().with((
        "track-row",
        track.video_id.as_str(),
        options.playlist_id,
        options.queue_index,
        options.number,
    ));
    let response = ui.interact(rect, row_id, Sense::click());
    // A queue row's cover is also its drag handle. It is not a tab stop, and
    // what happens to it otherwise counts as happening to the row.
    let handle = (options.queue_index.is_some()
        && options.show_artwork
        && write_block::current(ui.ctx()).is_none())
    .then(|| {
        ui.interact(artwork_rect(rect), row_id.with("drag"), Sense::CLICK | Sense::DRAG)
            .on_hover_cursor(CursorIcon::Grab)
    });
    if let Some(handle) = &handle {
        crate::probe_record!(
            ui.ctx(),
            "main",
            &format!("track.drag.{}", track.video_id),
            artwork_rect(rect),
            handle.has_focus()
        );
    }
    let response = match &handle {
        Some(handle) => response.union(handle.clone()),
        None => response,
    };
    let hovered = response.hovered();
    let pressed = response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let painter = ui.painter().clone();
    let bg_base = tokens.background.to_color32();
    // The playing row has its red mark and title, and no box.
    let fill = if pressed {
        selection_fill(tokens, tokens.surface_alt.to_color32())
    } else if options.is_current && tokens.high_contrast {
        selection_fill(tokens, bg_base)
    } else {
        Color32::TRANSPARENT
    };
    let bg = if fill == Color32::TRANSPARENT { bg_base } else { fill };
    if fill != Color32::TRANSPARENT {
        painter.rect_filled(rect, CornerRadius::same(8), fill);
    }
    let hover = paint::transition(ui, response.id.with("hover"), hovered);
    paint::hover_fill(&painter, rect, 8.0, tokens, hover);
    if options.is_current {
        let bar = Rect::from_min_size(rect.min + vec2(0.0, 9.0), vec2(3.0, rect.height() - 18.0));
        paint::gradient_rect(&painter, bar, 1.5, paint::accent_stops(tokens));
    }
    if focused {
        paint_focus_ring(&painter, rect.shrink(1.0), tokens);
    }

    let mut left = rect.left() + 10.0;
    // Number / playing indicator / hover play icon.
    let indicator_rect =
        Rect::from_center_size(pos2(left + 12.0, rect.center().y), Vec2::splat(20.0));
    if options.is_current {
        paint_playing(&painter, indicator_rect, accent_text(tokens, bg));
    } else if hovered {
        paint_icon(&painter, indicator_rect, Icon::Play, text_color(tokens, bg));
    } else if let Some(number) = options.number {
        painter.text(
            indicator_rect.center(),
            egui::Align2::CENTER_CENTER,
            number.to_string(),
            egui::FontId::proportional(13.0),
            muted_text(tokens, bg),
        );
    }
    left += 30.0;

    if options.show_artwork {
        let art_rect = artwork_rect(rect);
        paint_artwork(
            &painter,
            art_rect,
            images,
            ui.ctx(),
            track.artwork.as_ref(),
            tokens,
            ArtworkShape::Square,
        );
        left += 48.0;
    }

    // Right-side controls reserve space before laying out text.
    let mut right = rect.right() - 6.0;
    let kebab_rect = Rect::from_center_size(pos2(right - 15.0, rect.center().y), Vec2::splat(30.0));
    right -= 34.0;
    let like_rect = if options.show_like {
        let r = Rect::from_center_size(pos2(right - 15.0, rect.center().y), Vec2::splat(30.0));
        right -= 34.0;
        Some(r)
    } else {
        None
    };
    let duration_rect =
        Rect::from_min_max(pos2(right - 46.0, rect.top()), pos2(right, rect.bottom()));
    right -= 54.0;
    let play_count_rect =
        play_count_column(right, width, options.show_play_count).map(|(left_edge, right_edge)| {
            right -= PLAY_COUNT_WIDTH + 4.0;
            Rect::from_min_max(pos2(left_edge, rect.top()), pos2(right_edge, rect.bottom()))
        });
    let album_rect = if options.show_album && width >= 620.0 {
        let r =
            Rect::from_min_max(pos2(right - 150.0, rect.top()), pos2(right - 8.0, rect.bottom()));
        right -= 158.0;
        Some(r)
    } else if !options.show_album && options.source.is_some() && width >= 560.0 {
        let r =
            Rect::from_min_max(pos2(right - 90.0, rect.top()), pos2(right - 8.0, rect.bottom()));
        right -= 98.0;
        Some(r)
    } else {
        None
    };

    let text_rect = Rect::from_min_max(
        pos2(left, rect.top()),
        pos2((right - 4.0).max(left + 40.0), rect.bottom()),
    );
    if track.explicit {
        let badge = Rect::from_center_size(
            pos2(text_rect.left() + 9.0, text_rect.top() + 18.0),
            vec2(18.0, 15.0),
        );
        painter.rect_filled(badge, CornerRadius::same(3), tokens.surface_alt.to_color32());
        painter.text(
            badge.center(),
            egui::Align2::CENTER_CENTER,
            "E",
            egui::FontId::proportional(13.0),
            muted_text(tokens, tokens.surface_alt.to_color32()),
        );
    }
    let title_left = text_rect.left() + if track.explicit { 22.0 } else { 0.0 };
    let title_color = if options.is_current {
        accent_text(tokens, bg)
    } else if hovered {
        Color32::WHITE
    } else {
        text_color(tokens, bg)
    };
    let mut text_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(Rect::from_min_max(pos2(title_left, text_rect.top()), text_rect.max))
            .layout(Layout::top_down(Align::LEFT)),
    );
    text_ui.add_space(9.0);
    let shown_title = display_text(&track.title);
    text_ui.add(
        Label::new(
            RichText::new(shown_title.as_ref())
                .size(15.0)
                .family(crate::widgets::fonts::face(
                    ui.ctx(),
                    crate::widgets::fonts::Weight::Medium,
                ))
                .color(title_color),
        )
        .truncate(),
    );
    let artist = track.artist_names();
    let artist_text = if artist.is_empty() { "Unknown artist" } else { artist.as_str() };
    let mut artist_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(Rect::from_min_max(
                pos2(text_rect.left(), text_rect.top() + 30.0),
                text_rect.max,
            ))
            .layout(Layout::top_down(Align::LEFT)),
    );
    artist_ui.set_clip_rect(text_rect.intersect(ui.clip_rect()));
    let mut artist_action = None;
    artist_ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        artist_action = artist_links_inline(
            ui,
            tokens,
            &track.artists,
            14.0,
            muted_text(tokens, bg),
            text_color(tokens, bg),
            "Unknown artist",
        );
    });

    if let Some(album_rect) = album_rect {
        let album_text = if options.show_album {
            track.album.as_ref().map(|album| album.title.as_str()).unwrap_or("")
        } else {
            options.source.unwrap_or("")
        };
        let mut album_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(Rect::from_min_max(
                    pos2(album_rect.left(), rect.top() + 20.0),
                    album_rect.max,
                ))
                .layout(Layout::top_down(Align::LEFT)),
        );
        let shown_album = display_text(album_text);
        album_ui.add(
            Label::new(
                RichText::new(shown_album.as_ref()).size(13.5).color(muted_text(tokens, bg)),
            )
            .truncate(),
        );
    }

    let duration_text = format_duration(track.duration_secs);
    if !duration_text.is_empty() {
        painter.text(
            pos2(duration_rect.right() - 4.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            duration_text,
            egui::FontId::proportional(13.0),
            muted_text(tokens, bg),
        );
    }

    let mut shown_count: Option<String> = None;
    if let Some(play_count_rect) = play_count_rect
        && let Some(count) = &track.play_count
    {
        let text = count.text.trim();
        if !text.is_empty() {
            let shown = display_text(text);
            let font = egui::FontId::proportional(13.0);
            let fitted = fit_text(
                &painter,
                shown.as_ref(),
                font.clone(),
                (play_count_rect.width() - 8.0).max(1.0),
            );
            painter.with_clip_rect(play_count_rect.intersect(ui.clip_rect())).text(
                pos2(play_count_rect.right() - 4.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                fitted,
                font,
                muted_text(tokens, bg),
            );
            shown_count = Some(shown.into_owned());
        }
    }

    let write_reason = write_block::current(ui.ctx());
    let writes_enabled = write_reason.is_none();
    let mut like_clicked = false;
    let mut like_control: Option<ControlResponse> = None;
    if let Some(like_rect) = like_rect {
        let liked = track.like == LikeState::Liked;
        let control = icon_button_at(
            ui,
            like_rect,
            row_id.with("like"),
            tokens,
            if liked { Icon::HeartFilled } else { Icon::Heart },
            if liked { "Remove from liked songs" } else { "Like track" },
            liked,
            writes_enabled,
        )
        .with_hover_hint((!writes_enabled).then_some(write_reason.as_deref()).flatten());
        crate::probe_record!(
            ui.ctx(),
            "main",
            &format!("track.like.{}", track.video_id),
            like_rect,
            control.has_focus()
        );
        like_clicked = control.clicked();
        like_control = Some(control);
    }
    let kebab = icon_button_at(
        ui,
        kebab_rect,
        row_id.with("menu"),
        tokens,
        Icon::More,
        &format!("More options for {}", track.title),
        false,
        true,
    );
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("track.menu.{}", track.video_id),
        kebab_rect,
        kebab.has_focus()
    );
    let menu_target = MenuTarget {
        video_id: &track.video_id,
        title: &track.title,
        artist: artist_text,
        playlist_id: options.playlist_id,
        queue_index: options.queue_index,
        queue_len: options.queue_len,
        play_queue_index: options.play_queue_index,
        like: Some(track.like),
        artist_id: track.artists.first().and_then(|artist| artist.id.as_deref()),
        album_id: track.album.as_ref().and_then(|album| album.id.as_deref()),
        album_title: track.album.as_ref().map(|album| album.title.as_str()),
        edit: options.editable_playlist.map(|edit| PlaylistEditMenu {
            playlist_id: edit.playlist_id,
            index: edit.index,
            set_video_id: track.set_video_id.as_deref(),
            prev_video_id: edit.prev_video_id,
            prev_set_video_id: edit.prev_set_video_id,
            next_video_id: edit.next_video_id,
            next_next_video_id: edit.next_next_video_id,
            next_next_set_video_id: edit.next_next_set_video_id,
        }),
        is_current: options.is_current,
        is_paused: options.current_paused,
        not_interested: options.not_interested,
    };
    let menu_outcome =
        show_track_menus(ui, tokens, &response, &kebab.response, &menu_target, force_menu_open);

    let mut outcome = TrackRowResponse { drag: handle, ..Default::default() };
    if like_clicked {
        let next =
            if track.like == LikeState::Liked { LikeState::Indifferent } else { LikeState::Liked };
        outcome.action = Some(UiAction::SetLike {
            target: LikeTarget::Track { video_id: track.video_id.clone() },
            state: next,
        });
    }
    let menu_open = kebab.response.clicked() || response.secondary_clicked() || force_menu_open;
    let keyboard_play = response.has_focus()
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        });
    if outcome.action.is_none()
        && artist_action.is_none()
        && !like_clicked
        && !menu_open
        && (response.clicked() || keyboard_play)
    {
        outcome.action = Some(UiAction::PlayTrack {
            video_id: track.video_id.clone(),
            playlist_id: options.playlist_id.map(str::to_owned),
            queue_index: options.play_queue_index,
            as_video: false,
        });
    }
    if outcome.action.is_none() {
        if let Some(action) = artist_action {
            outcome.action = Some(action);
        } else {
            match menu_outcome {
                Some(TrackMenuOutcome::Action(action)) => outcome.action = Some(action),
                Some(TrackMenuOutcome::OpenAddToPlaylist(target)) => {
                    outcome.open_playlist_dialog = Some(target);
                }
                None => {}
            }
        }
    }

    if outcome.action.is_none() && !track.video_id.is_empty() {
        outcome.action = crate::widgets::intent::prepare_on_intent(ui, &response, &track.video_id);
    }

    let duration_accessible = format_duration(track.duration_secs);
    let mut parts = vec![track.title.clone(), artist_text.to_string()];
    if let Some(count) = &shown_count {
        parts.push(count.clone());
    }
    if !duration_accessible.is_empty() {
        parts.push(duration_accessible);
    }
    if track.explicit {
        parts.push("explicit".to_owned());
    }
    let accessible = parts.join(" — ");
    response.widget_info(|| {
        WidgetInfo::selected(Role::Button, true, options.is_current, accessible.clone())
    });
    if let Some(like) = like_control {
        let _ = like.response;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, Event, Pos2, RawInput, Shape};

    fn text_shapes(output: &egui::FullOutput) -> Vec<(String, Rect, Rect)> {
        fn walk(shape: &Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect)>) {
            match shape {
                Shape::Text(text) => {
                    let rows = text.galley.rows.iter().map(|row| row.text()).collect::<String>();
                    out.push((rows, Rect::from_min_size(text.pos, text.galley.size()), clip));
                }
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, clip, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, clipped.clip_rect, &mut out);
        }
        out
    }

    fn nodes(output: &egui::FullOutput) -> Vec<(String, Rect)> {
        output
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| {
                        let b = node.bounds()?;
                        Some((
                            node.label()?.to_owned(),
                            Rect::from_min_max(
                                egui::pos2(b.x0 as f32, b.y0 as f32),
                                egui::pos2(b.x1 as f32, b.y1 as f32),
                            ),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn long_track() -> Track {
        Track {
            video_id: "long-artist".into(),
            title: "A Very Long Song Title That Needs An Ellipsis".into(),
            artists: vec![
                ArtistRef { id: Some("UC1".into()), name: "Lucas & Steve".into() },
                ArtistRef { id: Some("UC2".into()), name: "LAWRENT".into() },
                ArtistRef { id: Some("UC3".into()), name: "Izzy Bizu".into() },
                ArtistRef { id: Some("UC4".into()), name: "Another Very Long Artist Name".into() },
            ],
            album: None,
            duration_secs: Some(200),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        }
    }

    fn run_row(
        ctx: &Context,
        tokens: &ThemeTokens,
        images: &mut ArtworkStore,
        track: &Track,
        parent_clip: Rect,
        time: f64,
        events: Vec<Event>,
    ) -> egui::FullOutput {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(380.0, 120.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui.set_clip_rect(parent_clip);
            show_track_row(ui, tokens, images, track, &TrackRowOptions::default(), false);
        });
        output.textures_delta.clear();
        output
    }

    #[test]
    fn long_artist_line_elides_and_stays_inside_the_row_clip() {
        let ctx = Context::default();
        ctx.set_pixels_per_point(1.0);
        ctx.enable_accesskit();
        ctx.all_styles_mut(|style| {
            style.interaction.tooltip_delay = 0.0;
            style.interaction.show_tooltips_only_when_still = false;
        });
        let tokens = ThemeTokens::dark();
        let mut images = ArtworkStore::default();
        let track = long_track();
        let row_rect = Rect::from_min_size(Pos2::ZERO, vec2(380.0, TRACK_ROW_HEIGHT));
        let output = run_row(&ctx, &tokens, &mut images, &track, row_rect, 0.0, Vec::new());

        let full_artists = track.artist_names();
        let row = nodes(&output)
            .into_iter()
            .find(|(label, _)| label.starts_with(&track.title))
            .expect("row accessible node");
        assert!(
            row.0.contains(&full_artists),
            "accessible label must contain full artists: {}",
            row.0
        );

        let shapes = text_shapes(&output);
        assert!(
            shapes
                .iter()
                .any(|(text, _, _)| text.starts_with("A Very Long Song") && text.ends_with('…')),
            "long title must end in an ellipsis: {:?}",
            shapes.iter().map(|(t, _, _)| t).collect::<Vec<_>>()
        );
        assert!(
            shapes.iter().any(|(text, _, _)| text.starts_with(", ") && text.ends_with('…')),
            "long artist line must end in an ellipsis: {:?}",
            shapes.iter().map(|(t, _, _)| t).collect::<Vec<_>>()
        );
        for (text, rect, _) in &shapes {
            assert!(
                rect.right() <= row_rect.right() + 0.5,
                "text {text:?} overflows the row: {rect:?}"
            );
        }

        // The artist line must stay clipped by the parent (the queue list above
        // the player bar), not paint over the bar below it.
        let top_only = Rect::from_min_max(Pos2::ZERO, pos2(380.0, 20.0));
        let clipped = run_row(&ctx, &tokens, &mut images, &track, top_only, 0.1, Vec::new());
        for (text, _, clip) in text_shapes(&clipped) {
            assert!(
                clip.bottom() <= top_only.bottom() + 0.5,
                "text {text:?} escaped the parent clip: {clip:?}"
            );
        }

        // Hovering the truncated remainder shows the whole artist line.
        let at = shapes
            .iter()
            .find(|(text, _, _)| text.starts_with(", ") && text.ends_with('…'))
            .expect("truncated artist remainder")
            .1
            .center();
        let mut seen = Vec::new();
        for step in 0..4 {
            let out = run_row(
                &ctx,
                &tokens,
                &mut images,
                &track,
                row_rect,
                0.2 + f64::from(step) * 0.1,
                vec![Event::PointerMoved(at)],
            );
            fn walk(shape: &Shape, out: &mut Vec<String>) {
                match shape {
                    Shape::Text(text) => out.push(text.galley.text().to_owned()),
                    Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            for clipped in &out.shapes {
                walk(&clipped.shape, &mut seen);
            }
        }
        assert!(
            seen.iter().any(|text| text.contains(&full_artists)),
            "hover tooltip must show the full artist line: {seen:?}"
        );
    }

    #[test]
    fn play_count_column_is_dropped_on_narrow_rows_and_absent_without_counts() {
        assert_eq!(play_count_column(800.0, 900.0, false), None);
        assert!(play_count_column(800.0, 900.0, true).is_some());
        assert_eq!(play_count_column(520.0, 520.0, true), None);
        let (left, right) = play_count_column(800.0, PLAY_COUNT_MIN_WIDTH, true).expect("shown");
        assert_eq!(right - left, PLAY_COUNT_WIDTH);
    }
}
