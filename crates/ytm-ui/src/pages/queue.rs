//! Queue / up-next page.
//!
//! Queue rows expose remove and move up/down through the row context menu,
//! emitting [`UiAction::QueueRemove`] and [`UiAction::QueueMove`]. The bottom
//! Dragging a row by its cover reorders it too. The bottom
//! round "+" button loads the next page with a short spinner/fade transition.

use egui::{
    Align, Color32, CornerRadius, CursorIcon, Event, Id, Key, LayerId, Layout, Modifiers, Order,
    PointerButton, Pos2, Rect, RichText, ScrollArea, Sense, Shape, Stroke, StrokeKind, Ui,
    UiBuilder, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use ytm_api::{PageToken, QueueEntry, QueuePage};

use crate::UiAction;
use crate::artwork_prefetch::{SIZE_ROW, look_ahead};
use crate::images::ArtworkRequest;
use crate::pages::common::{empty_state, error_state, heading_row, loading_list, page_header};
use crate::pages::state::{PagesState, page_data_key};
use crate::route::{LoadState, Route};
use crate::theme::ThemeTokens;
use crate::view_model::ViewModel;
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{ButtonKind, HoverTip as _, button};
use crate::widgets::fonts::Weight;
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::playing::paint_playing;
use crate::widgets::skeleton::Skeleton;
use crate::widgets::style::{
    accent_text, muted_text, paint_focus_ring_radius, panel_frame, text_color,
};
use crate::widgets::tile::{elided, elided_weight};
use crate::widgets::track_row::{TRACK_ROW_HEIGHT, TrackRowOptions, artwork_rect, show_track_row};
use crate::widgets::{virtual_list, write_block};

const ROW_HEIGHT: f32 = TRACK_ROW_HEIGHT + 2.0;
/// Height of the "Recommended for you" separator above non-entry recommended songs.
const RECOMMENDED_SEPARATOR_HEIGHT: f32 = 46.0;
const FOOTER_HEIGHT: f32 = 72.0;
const BUTTON_SIZE: f32 = 44.0;
const SPINNER_FADE: f64 = 0.15;
const ROWS_FADE: f64 = 0.18;
/// How close to the list's top or bottom a drag starts to scroll it.
const EDGE: f32 = 48.0;
/// Fastest drag scroll, in points per second.
const EDGE_SPEED: f32 = 900.0;
const CARD_WIDTH: f32 = 360.0;

/// A queue row being dragged.
#[derive(Debug, Clone)]
pub struct QueueDrag {
    /// The song, which is followed if the queue changes under the drag.
    pub(crate) video_id: String,
    /// Where it was last seen.
    pub(crate) index: usize,
    /// Pointer position within the row when the drag began.
    pub(crate) grab: Vec2,
    /// Screenshot fixture: drawn without a button being held.
    pub(crate) preview: bool,
}

/// The dragged song's row now: where it was, else the nearest copy of it.
fn find_source(entries: &[QueueEntry], video_id: &str, last: usize) -> Option<usize> {
    (0..entries.len())
        .filter(|&index| entries[index].track.video_id == video_id)
        .min_by_key(|&index| index.abs_diff(last))
}

/// The gap between rows (0 to `len`) nearest to `y`, measured from the list top.
fn gap_at(y: f32, len: usize) -> usize {
    ((y / ROW_HEIGHT).round().max(0.0) as usize).min(len)
}

/// The `to_index` of [`UiAction::QueueMove`] for dropping row `from` into
/// `gap`: the row's place once it has been taken out. `None` if it stays put.
fn drop_target(from: usize, gap: usize) -> Option<usize> {
    let to = if gap > from { gap - 1 } else { gap };
    (to != from).then_some(to)
}

/// Top offset of a visual queue row: normal entries, then the recommendations
/// separator, then recommended songs that are not queue entries.
fn visual_row_top(index: usize, entries_len: usize, has_recommendations: bool) -> f32 {
    if index < entries_len {
        index as f32 * ROW_HEIGHT
    } else if has_recommendations && index == entries_len {
        entries_len as f32 * ROW_HEIGHT
    } else {
        entries_len as f32 * ROW_HEIGHT
            + RECOMMENDED_SEPARATOR_HEIGHT
            + (index.saturating_sub(entries_len + 1)) as f32 * ROW_HEIGHT
    }
}

fn visual_row_start(y: f32, entries_len: usize, has_recommendations: bool) -> usize {
    let entries_height = entries_len as f32 * ROW_HEIGHT;
    if !has_recommendations || y < entries_height {
        ((y / ROW_HEIGHT).floor().max(0.0) as usize).min(entries_len)
    } else if y < entries_height + RECOMMENDED_SEPARATOR_HEIGHT {
        entries_len
    } else {
        let recommended = ((y - entries_height - RECOMMENDED_SEPARATOR_HEIGHT) / ROW_HEIGHT)
            .floor()
            .max(0.0) as usize;
        entries_len + 1 + recommended
    }
}

fn visual_row_end(
    y: f32,
    entries_len: usize,
    has_recommendations: bool,
    total_visual_rows: usize,
) -> usize {
    let entries_height = entries_len as f32 * ROW_HEIGHT;
    if !has_recommendations || y <= entries_height {
        ((y / ROW_HEIGHT).ceil().max(0.0) as usize).min(entries_len)
    } else if y <= entries_height + RECOMMENDED_SEPARATOR_HEIGHT {
        (entries_len + 1).min(total_visual_rows)
    } else {
        let recommended = ((y - entries_height - RECOMMENDED_SEPARATOR_HEIGHT) / ROW_HEIGHT)
            .ceil()
            .max(0.0) as usize;
        (entries_len + 1 + recommended).min(total_visual_rows)
    }
}

fn paint_recommended_separator(ui: &Ui, tokens: &ThemeTokens, rect: Rect) {
    let painter = ui.painter();
    let mid = rect.center().y;
    let ink = muted_text(tokens, tokens.background.to_color32());
    let line = Stroke::new(1.0, tokens.border.to_color32());
    let font = egui::FontId::new(
        13.0,
        crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::SemiBold),
    );
    let galley = painter.layout_no_wrap("Recommended for you".to_owned(), font, ink);
    let text_width = galley.size().x;
    let left = rect.center().x - text_width * 0.5;
    let gap = 12.0;
    painter.line_segment([pos2(rect.left(), mid), pos2((left - gap).max(rect.left()), mid)], line);
    painter.line_segment(
        [pos2((left + text_width + gap).min(rect.right()), mid), pos2(rect.right(), mid)],
        line,
    );
    painter.galley(pos2(left, mid - galley.size().y * 0.5), galley, ink);
}

/// Scroll speed for a pointer at `y`: negative towards the start of the list.
fn edge_speed(y: f32, top: f32, bottom: f32) -> f32 {
    let edge = EDGE.min((bottom - top) * 0.25).max(1.0);
    let depth = |distance: f32| ((edge - distance) / edge).clamp(0.0, 1.0);
    (depth(bottom - y) - depth(y - top)) * EDGE_SPEED
}

/// The row under the pointer: cover and title, slightly lifted.
fn paint_dragged(
    ui: &Ui,
    tokens: &ThemeTokens,
    images: &mut crate::images::ArtworkStore,
    entry: &QueueEntry,
    min: Pos2,
    width: f32,
) {
    let ctx = ui.ctx();
    let painter = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::unique("queue-drag")));
    // The card starts just left of the cover, which stays under the pointer.
    let inset =
        artwork_rect(Rect::from_min_size(min, vec2(width, TRACK_ROW_HEIGHT))).left() - min.x - 8.0;
    let rect =
        Rect::from_min_size(min + vec2(inset, 0.0), vec2(width.min(CARD_WIDTH), TRACK_ROW_HEIGHT));
    let fill = tokens.surface_raised.to_color32();
    let radius = CornerRadius::same(8);
    painter.add(ui.visuals().popup_shadow.as_shape(rect, radius));
    painter.rect(rect, radius, fill, crate::widgets::paint::edge(tokens), StrokeKind::Inside);
    let art = artwork_rect(rect).translate(vec2(-inset, 0.0));
    let artwork = entry.track.artwork.as_ref();
    paint_artwork(&painter, art, images, ctx, artwork, tokens, ArtworkShape::Square);
    let text = painter.with_clip_rect(rect.shrink(8.0));
    let left = art.right() + 10.0;
    let width = (rect.right() - 8.0 - left).max(1.0);
    let title_color = text_color(tokens, fill);
    let title =
        elided_weight(ui, &entry.track.title, (15.0, Weight::Medium), title_color, width, 1);
    text.galley(pos2(left, rect.top() + 10.0), title, title_color);
    let artist_color = muted_text(tokens, fill);
    let artist = elided(ui, &entry.track.artist_names(), 14.0, artist_color, width, 1);
    text.galley(pos2(left, rect.top() + 31.0), artist, artist_color);
}

/// Renders the queue page.
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    load: &LoadState<QueuePage>,
    vm: &ViewModel,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let _ = now_playing_id;
    let mut actions = Vec::new();
    page_header(ui, tokens, "Queue", Some("Up next after the current song"));
    ui.add_space(6.0);
    match load {
        LoadState::Idle | LoadState::Loading => {
            state.queue_more = Default::default();
            state.queue_drag = None;
            loading_queue(ui, tokens);
        }
        LoadState::Failed(error) => {
            state.queue_more = Default::default();
            state.queue_drag = None;
            actions.extend(error_state(ui, tokens, "queue", error));
        }
        LoadState::Ready(queue) => {
            let now = ui.input(|input| input.time);
            let reduced = ui.style().animation_time <= 0.0;
            sync_queue_more(ui.ctx(), state, vm, queue, now, reduced);
            let bg = tokens.background.to_color32();
            let surface = tokens.surface.to_color32();
            let now_card = panel_frame(tokens, 10)
                .fill(crate::widgets::paint::FIELD_FILL)
                .shadow(crate::widgets::paint::soft_shadow(crate::widgets::paint::FIELD_FILL))
                .stroke(egui::Stroke::NONE);
            now_card.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    if let Some(current) = &queue.current {
                        let (art_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(52.0), Sense::hover());
                        paint_artwork(
                            ui.painter(),
                            art_rect,
                            &mut state.images,
                            ui.ctx(),
                            current.artwork.as_ref(),
                            tokens,
                            ArtworkShape::Square,
                        );
                        ui.vertical(|ui| {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let (icon_rect, _) =
                                    ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                                paint_playing(
                                    ui.painter(),
                                    icon_rect,
                                    accent_text(tokens, surface),
                                );
                                ui.label(
                                    RichText::new("NOW PLAYING")
                                        .size(13.0)
                                        .family(crate::widgets::fonts::face(
                                            ui.ctx(),
                                            crate::widgets::fonts::Weight::SemiBold,
                                        ))
                                        .color(accent_text(tokens, surface)),
                                );
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(display_text(&current.title).as_ref())
                                        .size(16.0)
                                        .family(crate::widgets::fonts::face(
                                            ui.ctx(),
                                            crate::widgets::fonts::Weight::Medium,
                                        ))
                                        .color(text_color(tokens, surface)),
                                )
                                .truncate(),
                            );
                            let artist = current.artist_names();
                            if !artist.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(display_text(&artist).as_ref())
                                            .size(13.0)
                                            .color(muted_text(tokens, surface)),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                    } else {
                        ui.label(
                            RichText::new("Nothing playing")
                                .size(15.0)
                                .family(crate::widgets::fonts::face(
                                    ui.ctx(),
                                    crate::widgets::fonts::Weight::Medium,
                                ))
                                .color(text_color(tokens, surface)),
                        );
                        ui.label(
                            RichText::new("Pick a song to start a queue")
                                .size(13.0)
                                .color(muted_text(tokens, surface)),
                        );
                    }
                });
            });
            ui.add_space(10.0);
            let _page_key =
                page_data_key(queue.up_next.as_ptr() as usize, queue.up_next.len(), None);
            heading_row(ui, |ui| {
                ui.label(
                    RichText::new("Up next")
                        .size(19.0)
                        .family(crate::widgets::fonts::face(
                            ui.ctx(),
                            crate::widgets::fonts::Weight::Bold,
                        ))
                        .color(text_color(tokens, bg)),
                );
                let count_label = if queue.up_next.len() == 1 {
                    "1 track".to_owned()
                } else {
                    format!("{} tracks", queue.up_next.len())
                };
                ui.label(RichText::new(count_label).size(13.5).color(muted_text(tokens, bg)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !queue.up_next.is_empty() {
                        let clear = button(
                            ui,
                            tokens,
                            "Clear queue",
                            Some(Icon::Trash),
                            ButtonKind::Secondary,
                            false,
                            true,
                            116.0,
                        );
                        crate::probe_record!(
                            ui.ctx(),
                            "main",
                            "queue.clear",
                            clear.rect(),
                            clear.has_focus()
                        );
                        if clear.clicked() {
                            actions.push(UiAction::ClearQueue);
                        }
                    }
                });
            });
            ui.add_space(4.0);
            if queue.up_next.is_empty() && queue.recommendations.is_empty() {
                state.queue_drag = None;
                if queue.continuation.is_some() {
                    let width = ui.available_width();
                    let empty_h = (ui.available_height() - FOOTER_HEIGHT).max(220.0);
                    ui.allocate_ui_with_layout(
                        vec2(width, empty_h),
                        Layout::top_down(Align::Center),
                        |ui| {
                            actions.extend(empty_state(
                                ui,
                                tokens,
                                Icon::Queue,
                                if queue.current.is_some() {
                                    "Nothing up next"
                                } else {
                                    "Queue is empty"
                                },
                                "Play an album, playlist or use “Add to queue” to fill up next.",
                                Some(("Browse home", Icon::Home, UiAction::Navigate(Route::Home))),
                            ));
                        },
                    );
                    footer_in_place(
                        ui,
                        tokens,
                        state,
                        queue.continuation.as_ref(),
                        now,
                        reduced,
                        &mut actions,
                    );
                } else {
                    actions.extend(empty_state(
                        ui,
                        tokens,
                        Icon::Queue,
                        if queue.current.is_some() { "Nothing up next" } else { "Queue is empty" },
                        "Play an album, playlist or use “Add to queue” to fill up next.",
                        Some(("Browse home", Icon::Home, UiAction::Navigate(Route::Home))),
                    ));
                }
                return actions;
            }
            let entries = &queue.up_next;
            let recommendations = &queue.recommendations;
            // The divider stands above the songs autoplay added at the end of
            // the queue, or else above the recommendations that are not in it.
            let divider_at = entries
                .iter()
                .rposition(|entry| entry.source.as_deref() != Some(ytm_api::AUTOPLAY_SOURCE))
                .map_or(0, |last| last + 1);
            let has_divider = divider_at < entries.len() || !recommendations.is_empty();
            // Followed by song, and given up if it left or a dialog is open.
            let mut drag = state.queue_drag.take().and_then(|mut drag| {
                drag.index = find_source(entries, &drag.video_id, drag.index)?;
                (!state.add_to_playlist.is_open() && write_block::current(ui.ctx()).is_none())
                    .then_some(drag)
            });
            let images = &mut state.images;
            let dialog = &mut state.add_to_playlist;
            let force_row = state.force_menu_row;
            let not_interested = &state.not_interested;
            let paused = state.now_playing_paused;
            let q = &state.queue_more;
            let show_footer = q.button_target || q.button_value > 0.001;
            let footer_h = if show_footer { FOOTER_HEIGHT } else { 0.0 };
            let entries_len = entries.len();
            let total_rows = entries_len;
            let entries_height = entries_len as f32 * ROW_HEIGHT;
            let divider_height = if has_divider { RECOMMENDED_SEPARATOR_HEIGHT } else { 0.0 };
            let recommendations_height = divider_height + recommendations.len() as f32 * ROW_HEIGHT;
            let visual_rows = entries_len + recommendations.len() + usize::from(has_divider);
            let rows_height = entries_height + recommendations_height;
            let total_height = rows_height + footer_h;
            let fade_from = q.new_rows_from;
            let fade_t = fade_from.map_or(1.0, |_| {
                if reduced {
                    1.0
                } else {
                    ((now - q.new_rows_started) / ROWS_FADE).clamp(0.0, 1.0) as f32
                }
            });
            let mut clicked_load_more = false;
            let output = ScrollArea::vertical()
                .id_salt("queue-list")
                .auto_shrink([false, false])
                .show_viewport(ui, |ui, viewport| {
                    ui.set_height(total_height);
                    let origin = ui.min_rect().min;
                    let width = ui.available_width();
                    let start =
                        visual_row_start(viewport.min.y, divider_at, has_divider).min(visual_rows);
                    let end = visual_row_end(viewport.max.y, divider_at, has_divider, visual_rows)
                        .max(start);
                    virtual_list::bump_rows(end.saturating_sub(start));
                    // The separator is a row of its own, without a cover.
                    let song =
                        |visual: usize| visual - usize::from(has_divider && visual > divider_at);
                    let songs = entries_len + recommendations.len();
                    let seen = (song(start), song(end).min(songs));
                    look_ahead(ui, images, "queue-list", seen, songs, |index| {
                        let track = match entries.get(index) {
                            Some(entry) => &entry.track,
                            None => recommendations.get(index - entries_len)?,
                        };
                        let url = track.artwork.as_ref()?.url_str()?;
                        Some(ArtworkRequest::new(url, SIZE_ROW))
                    });
                    for visual in start..end {
                        let top = visual_row_top(visual, divider_at, has_divider);
                        if visual == divider_at && has_divider {
                            let rect = Rect::from_min_size(
                                pos2(origin.x, origin.y + top),
                                vec2(width, RECOMMENDED_SEPARATOR_HEIGHT),
                            );
                            paint_recommended_separator(ui, tokens, rect);
                            continue;
                        }
                        let index = visual - usize::from(has_divider && visual > divider_at);
                        if index >= entries_len {
                            let rec_index = index - entries_len;
                            let track = &recommendations[rec_index];
                            let rect = Rect::from_min_size(
                                pos2(origin.x, origin.y + top),
                                vec2(width, TRACK_ROW_HEIGHT),
                            );
                            let row_not_interested = not_interested.contains(&track.video_id);
                            let response = ui
                                .scope_builder(
                                    UiBuilder::new()
                                        .max_rect(rect)
                                        .layout(Layout::top_down(Align::LEFT)),
                                    |row_ui| {
                                        row_ui.set_min_size(rect.size());
                                        row_ui
                                            .push_id(index, |row_ui| {
                                                show_track_row(
                                                    row_ui,
                                                    tokens,
                                                    images,
                                                    track,
                                                    &TrackRowOptions {
                                                        number: None,
                                                        playlist_id: None,
                                                        queue_index: None,
                                                        queue_len: None,
                                                        // Counted on from the queue rows.
                                                        play_queue_index: Some(
                                                            entries_len + rec_index,
                                                        ),
                                                        source: None,
                                                        editable_playlist: None,
                                                        show_album: false,
                                                        show_artwork: true,
                                                        show_like: true,
                                                        is_current: false,
                                                        current_paused: false,
                                                        not_interested: row_not_interested,
                                                        show_play_count: false,
                                                    },
                                                    false,
                                                )
                                            })
                                            .inner
                                    },
                                )
                                .inner;
                            if let Some(action) = response.action {
                                actions.push(action);
                            }
                            if let Some(target) = response.open_playlist_dialog {
                                dialog.open(target);
                            }
                            continue;
                        }
                        let entry: &QueueEntry = &entries[index];
                        let fade =
                            if fade_from.is_some_and(|from| index >= from) { fade_t } else { 1.0 };
                        let offset = if fade < 1.0 { (1.0 - fade) * 4.0 } else { 0.0 };
                        let rect = Rect::from_min_size(
                            pos2(origin.x, origin.y + top + offset),
                            vec2(width, TRACK_ROW_HEIGHT),
                        );
                        let is_current = entry.selected;
                        let dragged = drag.as_ref().is_some_and(|drag| drag.index == index);
                        let row_not_interested = not_interested.contains(&entry.track.video_id);
                        let response = ui
                            .scope_builder(
                                UiBuilder::new()
                                    .max_rect(rect)
                                    .layout(Layout::top_down(Align::LEFT)),
                                |row_ui| {
                                    if dragged {
                                        row_ui.set_opacity(0.35);
                                    } else if fade < 1.0 {
                                        row_ui.set_opacity(fade);
                                    }
                                    row_ui.set_min_size(rect.size());
                                    row_ui
                                        .push_id(index, |row_ui| {
                                            show_track_row(
                                                row_ui,
                                                tokens,
                                                images,
                                                &entry.track,
                                                &TrackRowOptions {
                                                    number: None,
                                                    playlist_id: None,
                                                    queue_index: Some(index),
                                                    queue_len: Some(entries.len()),
                                                    play_queue_index: Some(index),
                                                    source: entry
                                                        .source
                                                        .as_deref()
                                                        .filter(|s| *s != ytm_api::AUTOPLAY_SOURCE),
                                                    editable_playlist: None,
                                                    show_album: false,
                                                    show_artwork: true,
                                                    show_like: true,
                                                    is_current,
                                                    current_paused: is_current && paused,
                                                    not_interested: row_not_interested,
                                                    show_play_count: false,
                                                },
                                                force_row == Some(index),
                                            )
                                        })
                                        .inner
                                },
                            )
                            .inner;
                        if drag.is_none()
                            && let Some(handle) = &response.drag
                            && handle.drag_started_by(PointerButton::Primary)
                        {
                            let press = ui.input(|input| input.pointer.press_origin());
                            drag = Some(QueueDrag {
                                video_id: entry.track.video_id.clone(),
                                index,
                                grab: press.map_or(vec2(60.0, 28.0), |at| at - rect.min),
                                preview: false,
                            });
                            ui.ctx().request_repaint();
                        }
                        if let Some(action) = response.action {
                            actions.push(action);
                        }
                        if let Some(target) = response.open_playlist_dialog {
                            dialog.open(target);
                        }
                    }
                    if let Some(active) = drag.take() {
                        let list = ui.clip_rect();
                        let (cancel, released, at) = ui.input_mut(|input| {
                            let lost = input.events.iter().any(|event| {
                                matches!(event, Event::PointerGone | Event::WindowFocused(false))
                            });
                            let escape = input.consume_key(Modifiers::NONE, Key::Escape);
                            let released = input.pointer.primary_released();
                            let gone = !released && (lost || !input.pointer.primary_down());
                            let cancel = escape || (gone && !active.preview);
                            (cancel, released, input.pointer.latest_pos())
                        });
                        if let Some(at) = at.filter(|_| !cancel) {
                            let divider_y = divider_at as f32 * ROW_HEIGHT;
                            let mut within = at.y - origin.y;
                            if has_divider && within > divider_y {
                                within = (within - RECOMMENDED_SEPARATOR_HEIGHT).max(divider_y);
                            }
                            let gap = gap_at(within, total_rows);
                            if released {
                                if at.x >= list.left()
                                    && at.x <= list.right()
                                    && let Some(to_index) = drop_target(active.index, gap)
                                {
                                    actions.push(UiAction::QueueMove {
                                        from_index: active.index,
                                        to_index,
                                    });
                                }
                                ui.ctx().request_repaint();
                            } else {
                                let half = 1.5;
                                let below = has_divider && gap > divider_at;
                                let skip = if below { RECOMMENDED_SEPARATOR_HEIGHT } else { 0.0 };
                                let y = (origin.y + gap as f32 * ROW_HEIGHT + skip - 1.0)
                                    .clamp(list.top() + half, list.bottom() - half);
                                let accent = accent_text(tokens, bg);
                                ui.painter().circle_filled(pos2(origin.x + 5.0, y), 4.0, accent);
                                ui.painter().line_segment(
                                    [pos2(origin.x + 5.0, y), pos2(origin.x + width - 2.0, y)],
                                    Stroke::new(2.0 * half, accent),
                                );
                                paint_dragged(
                                    ui,
                                    tokens,
                                    images,
                                    &entries[active.index],
                                    at - active.grab - vec2(0.0, 4.0),
                                    width,
                                );
                                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
                                let speed = edge_speed(at.y, list.top(), list.bottom());
                                if (speed < 0.0 && viewport.min.y > 0.0)
                                    || (speed > 0.0 && viewport.max.y < total_height)
                                {
                                    let dt = ui.input(|input| input.stable_dt).min(1.0 / 30.0);
                                    ui.scroll_with_delta_animation(
                                        vec2(0.0, -speed * dt),
                                        egui::style::ScrollAnimation::none(),
                                    );
                                    ui.ctx().request_repaint();
                                }
                                drag = Some(active);
                            }
                        }
                    }
                    if show_footer && viewport.max.y >= rows_height {
                        let footer_rect = Rect::from_min_size(
                            pos2(origin.x, origin.y + rows_height),
                            vec2(width, FOOTER_HEIGHT),
                        );
                        let mut footer_ui = ui.new_child(
                            UiBuilder::new()
                                .max_rect(footer_rect)
                                .layout(Layout::top_down(Align::Center)),
                        );
                        footer_ui.add_space((FOOTER_HEIGHT - BUTTON_SIZE) * 0.5);
                        if draw_load_more(
                            &mut footer_ui,
                            tokens,
                            queue.continuation.is_some(),
                            q.loading,
                            q.spinner_value,
                            q.button_value,
                            now,
                            reduced,
                        ) {
                            clicked_load_more = true;
                        }
                    }
                });
            state.queue_drag = drag;
            state.queue_more.last_scroll_offset = output.state.unclamped_offset().y;
            if clicked_load_more {
                start_load_more(&mut state.queue_more, queue, now, &mut actions);
            }
        }
    }
    actions
}

fn start_load_more(
    q: &mut crate::pages::state::QueueMoreUi,
    queue: &QueuePage,
    now: f64,
    actions: &mut Vec<UiAction>,
) {
    if q.loading || queue.continuation.is_none() {
        return;
    }
    q.loading = true;
    q.spinner_target = true;
    q.spinner_from = q.spinner_value;
    q.spinner_started = now;
    q.last_len = queue.up_next.len();
    q.last_continuation = queue.continuation.as_ref().map(|token| token.as_str().to_owned());
    q.new_rows_from = None;
    actions.push(UiAction::LoadMore);
}

fn footer_in_place(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    continuation: Option<&PageToken>,
    now: f64,
    reduced: bool,
    actions: &mut Vec<UiAction>,
) {
    let q = &mut state.queue_more;
    let mut clicked = false;
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), FOOTER_HEIGHT),
        Layout::top_down(Align::Center),
        |ui| {
            ui.add_space((FOOTER_HEIGHT - BUTTON_SIZE) * 0.5);
            clicked = draw_load_more(
                ui,
                tokens,
                continuation.is_some(),
                q.loading,
                q.spinner_value,
                q.button_value,
                now,
                reduced,
            );
        },
    );
    if clicked && continuation.is_some() && !q.loading {
        q.loading = true;
        q.spinner_target = true;
        q.spinner_from = q.spinner_value;
        q.spinner_started = now;
        actions.push(UiAction::LoadMore);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_load_more(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    has_more: bool,
    loading: bool,
    spinner: f32,
    opacity: f32,
    now: f64,
    reduced: bool,
) -> bool {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.001 {
        return false;
    }
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(BUTTON_SIZE), Sense::click());
    let enabled = has_more && !loading;
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let painter = ui.painter().clone();
    let fill = if pressed {
        tokens.surface_alt.to_color32()
    } else if hovered {
        tokens.surface_raised.to_color32()
    } else {
        tokens.surface_alt.to_color32()
    };
    let ink = text_color(tokens, fill).gamma_multiply(opacity);
    let alpha = opacity;
    let fill = Color32::from_rgba_unmultiplied(
        fill.r(),
        fill.g(),
        fill.b(),
        (f32::from(fill.a()) * alpha).round() as u8,
    );
    painter.circle_filled(rect.center(), BUTTON_SIZE * 0.5, fill);
    let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(20.0));
    if spinner < 0.999 {
        let color = ink.gamma_multiply(1.0 - spinner);
        paint_icon(&painter, icon_rect, Icon::Plus, color);
    }
    if spinner > 0.001 {
        let color = ink.gamma_multiply(spinner);
        let angle = if reduced {
            -std::f32::consts::FRAC_PI_2
        } else {
            -std::f32::consts::FRAC_PI_2 + (now * std::f64::consts::TAU) as f32
        };
        let radius = 8.0;
        let steps = 24;
        let points: Vec<Pos2> = (0..=steps)
            .map(|i| {
                let a = angle + std::f32::consts::TAU * 0.75 * (i as f32 / steps as f32);
                rect.center() + Vec2::angled(a) * radius
            })
            .collect();
        painter.add(Shape::line(points, Stroke::new(2.0, color)));
    }
    if focused {
        paint_focus_ring_radius(&painter, rect, 22, tokens);
    }
    let response = response.hover_tip("Load more songs");
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, "Load more songs"));
    crate::probe_record!(ui.ctx(), "main", "queue.more", rect, focused);
    let keyboard = focused
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        });
    enabled && (response.clicked() || keyboard)
}

fn sync_queue_more(
    ctx: &egui::Context,
    state: &mut PagesState,
    vm: &ViewModel,
    queue: &QueuePage,
    now: f64,
    reduced: bool,
) {
    let cont_key = queue.continuation.as_ref().map(|token| token.as_str().to_owned());
    let len = queue.up_next.len();
    let q = &mut state.queue_more;
    if !q.initialized {
        q.initialized = true;
        q.last_len = len;
        q.last_continuation = cont_key.clone();
        q.button_target = cont_key.is_some();
        q.button_value = if q.button_target { 1.0 } else { 0.0 };
        q.button_from = q.button_value;
        q.spinner_target = q.loading;
        q.spinner_value = if q.loading { 1.0 } else { 0.0 };
        q.spinner_from = q.spinner_value;
        q.last_load_more_seq = vm.load_more_seq;
    }
    let mut finished = None;
    if vm.load_more_seq != q.last_load_more_seq {
        q.last_load_more_seq = vm.load_more_seq;
        if vm.load_more_route.as_ref() == Some(&Route::Queue) && q.loading {
            finished = Some(vm.load_more_ok);
        }
    }
    let content_changed = len != q.last_len || cont_key != q.last_continuation;
    if q.loading && (finished.is_some() || content_changed) {
        let ok = finished.unwrap_or(true);
        q.loading = false;
        if ok && len > q.last_len {
            q.new_rows_from = Some(q.last_len);
            q.new_rows_started = now;
        }
        q.spinner_target = false;
        q.spinner_from = q.spinner_value;
        q.spinner_started = now;
    }
    q.last_len = len;
    q.last_continuation = cont_key.clone();
    let target = cont_key.is_some();
    if target != q.button_target {
        q.button_target = target;
        q.button_from = q.button_value;
        q.button_started = now;
    }
    if q.loading != q.spinner_target {
        q.spinner_target = q.loading;
        q.spinner_from = q.spinner_value;
        q.spinner_started = now;
    }
    let t_spinner =
        if reduced { 1.0 } else { ((now - q.spinner_started) / SPINNER_FADE).clamp(0.0, 1.0) };
    let spinner_to = if q.spinner_target { 1.0 } else { 0.0 };
    q.spinner_value = q.spinner_from + (spinner_to - q.spinner_from) * t_spinner as f32;
    let t_button =
        if reduced { 1.0 } else { ((now - q.button_started) / SPINNER_FADE).clamp(0.0, 1.0) };
    let button_to = if q.button_target { 1.0 } else { 0.0 };
    q.button_value = q.button_from + (button_to - q.button_from) * t_button as f32;
    if let Some(from) = q.new_rows_from {
        let t =
            if reduced { 1.0 } else { ((now - q.new_rows_started) / ROWS_FADE).clamp(0.0, 1.0) };
        if t >= 1.0 || reduced || len <= from {
            q.new_rows_from = None;
        }
    }
    if !reduced && (q.loading || t_spinner < 1.0 || t_button < 1.0 || q.new_rows_from.is_some()) {
        ctx.request_repaint();
    }
}

/// The now-playing card, the "Up next" row and the songs while they load.
fn loading_queue(ui: &mut Ui, tokens: &ThemeTokens) {
    let sk = Skeleton::begin(ui, tokens, "queue-head");
    let card = panel_frame(tokens, 10).fill(tokens.card.to_color32()).stroke(egui::Stroke::NONE);
    card.show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            sk.block(ui, Vec2::splat(52.0), 6);
            ui.vertical(|ui| {
                ui.add_space(4.0);
                // The words share their row with the playing bars.
                ui.horizontal(|ui| sk.line(ui, 110.0, 13.0));
                sk.line(ui, 190.0, 16.0);
                sk.line(ui, 120.0, 13.0);
            });
        });
        ui.set_width(ui.available_width());
    });
    ui.add_space(10.0);
    heading_row(ui, |ui| sk.line(ui, 80.0, 19.0));
    ui.add_space(4.0);
    loading_list(ui, tokens, 6);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entries(ids: &[&str]) -> Vec<QueueEntry> {
        let api = ytm_api::demo::DemoApi::new();
        let page = ytm_api::testing::block_on(ytm_api::MusicApi::queue(
            &api,
            Some("demo_track_01"),
            None,
            None,
            &ytm_api::Cancellation::new(),
        ))
        .unwrap();
        ids.iter()
            .map(|id| {
                let mut entry = page.up_next[0].clone();
                entry.track.video_id = (*id).to_owned();
                entry
            })
            .collect()
    }

    #[test]
    fn the_dragged_song_is_followed_when_the_queue_changes() {
        // A song ahead of it ended, songs were loaded, it was taken out.
        assert_eq!(find_source(&entries(&["b", "c", "d"]), "c", 2), Some(1));
        assert_eq!(find_source(&entries(&["x", "y", "a", "b", "c"]), "c", 2), Some(4));
        assert_eq!(find_source(&entries(&["a", "b"]), "c", 2), None);
        // Of two copies, the nearer one.
        assert_eq!(find_source(&entries(&["c", "a", "b", "c"]), "c", 3), Some(3));
    }

    #[test]
    fn a_gap_becomes_the_index_after_removal() {
        // Up, down, first, last.
        assert_eq!(drop_target(3, 1), Some(1));
        assert_eq!(drop_target(1, 4), Some(3));
        assert_eq!(drop_target(2, 0), Some(0));
        assert_eq!(drop_target(2, 5), Some(4));
        // Both gaps beside a row leave it where it is.
        assert_eq!(drop_target(2, 2), None);
        assert_eq!(drop_target(2, 3), None);
    }

    #[test]
    fn the_gap_follows_the_pointer_and_stays_in_the_list() {
        assert_eq!(gap_at(-500.0, 5), 0);
        assert_eq!(gap_at(ROW_HEIGHT * 0.4, 5), 0);
        assert_eq!(gap_at(ROW_HEIGHT * 0.6, 5), 1);
        assert_eq!(gap_at(1e9, 5), 5);
        // Scrolled: measured from the list's top, not the window's.
        assert_eq!(gap_at(ROW_HEIGHT * 1000.0, 3000), 1000);
    }

    #[test]
    fn the_edges_scroll_and_the_middle_does_not() {
        assert_eq!(edge_speed(300.0, 100.0, 600.0), 0.0);
        assert!(edge_speed(110.0, 100.0, 600.0) < 0.0);
        assert!(edge_speed(590.0, 100.0, 600.0) > 0.0);
        assert_eq!(edge_speed(0.0, 100.0, 600.0), -EDGE_SPEED);
    }
}
