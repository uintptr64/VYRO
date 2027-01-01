//! Search page with as-you-type debounce, result filters and virtualized results.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::Duration;

use egui::{RichText, ScrollArea, Ui};
use ytm_api::{
    AlbumRef, ArtistRef, ItemKind, LikeState, MediaItem, SearchFilter, SearchPage, Track,
};

use crate::UiAction;
use crate::pages::common::{
    blurb, empty_state, error_state, grid_metrics, loading_card_grid, loading_rows, page_header,
};
use crate::pages::state::{PagesState, PendingSearch};
use crate::route::Route;
use crate::theme::ThemeTokens;
use crate::widgets::bidi::display_text;
use crate::widgets::card::{CardOptions, card_height, show_card};
use crate::widgets::controls::{chip_button, icon_button, search_field};
use crate::widgets::icons::Icon;
use crate::widgets::skeleton::Skeleton;
use crate::widgets::style::muted_text;
use crate::widgets::track_row::{TRACK_ROW_HEIGHT, TrackRowOptions, show_track_row};
use crate::widgets::virtual_list::show_rows_layout;

/// All search result filters in display order.
pub const SEARCH_FILTERS: [SearchFilter; 8] = [
    SearchFilter::All,
    SearchFilter::Songs,
    SearchFilter::Videos,
    SearchFilter::Albums,
    SearchFilter::Artists,
    SearchFilter::Playlists,
    SearchFilter::Podcasts,
    SearchFilter::Episodes,
];

/// Short display label for a filter chip.
pub fn filter_label(filter: SearchFilter) -> &'static str {
    match filter {
        SearchFilter::All => "All",
        SearchFilter::Songs => "Songs",
        SearchFilter::Videos => "Videos",
        SearchFilter::Albums => "Albums",
        SearchFilter::Artists => "Artists",
        SearchFilter::Playlists => "Playlists",
        SearchFilter::CommunityPlaylists => "Community playlists",
        SearchFilter::Podcasts => "Podcasts",
        SearchFilter::Episodes => "Episodes",
    }
}

/// What the shell's search field holds, left in egui's memory each frame. When
/// it is there the page draws no field of its own.
#[derive(Debug, Clone, Default)]
pub(crate) struct SearchDraft {
    pub(crate) text: String,
    pub(crate) entered: bool,
}

pub(crate) fn search_draft_id() -> egui::Id {
    egui::Id::unique("ytm-search-draft")
}

/// Renders the search page.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    route_query: &str,
    route_filter: SearchFilter,
    load: &crate::LoadState<SearchPage>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    // Sync external navigation into the editable field.
    if state.search.last_route_query != route_query {
        state.search.input = route_query.to_owned();
        state.search.filter = route_filter;
        state.search.last_route_query = route_query.to_owned();
        state.search.pending = None;
    }
    let now = ui.input(|input| input.time);
    let shell = ui.data(|data| data.get_temp::<SearchDraft>(search_draft_id()));

    {
        let search = &mut state.search;
        page_header(ui, tokens, "Search", None);
        ui.add_space(6.0);
        let field_width = (ui.available_width() - 44.0).clamp(180.0, 540.0);
        let field_id = ui.scope_id().with("search-input");
        let mut search_response = None;
        let mut focus_after_clear = false;
        if shell.is_none() {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let response = search_field(
                    ui,
                    tokens,
                    field_id,
                    &mut search.input,
                    "Search songs, albums, artists, podcasts",
                    field_width,
                );
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    "search.field",
                    response.rect,
                    response.has_focus()
                );
                if !search.input.is_empty() {
                    let clear =
                        icon_button(ui, tokens, Icon::Close, "Clear search", false, true, 30.0);
                    if clear.clicked() {
                        search.input.clear();
                        search.pending = None;
                        focus_after_clear = true;
                    }
                }
                if search.focus_requested {
                    response.request_focus();
                    search.focus_requested = false;
                }
                search_response = Some(response);
            });
            if focus_after_clear && let Some(response) = &search_response {
                response.request_focus();
            }
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
            for filter in SEARCH_FILTERS {
                let selected = search.filter == filter;
                let chip = chip_button(ui, tokens, filter_label(filter), selected, true);
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    &format!("filter.{}", filter_label(filter)),
                    chip.rect(),
                    chip.has_focus()
                );
                if chip.clicked() && !selected {
                    search.filter = filter;
                    search.pending = None;
                    let query = search.input.trim().to_owned();
                    if !query.is_empty() {
                        actions.push(UiAction::Navigate(Route::Search {
                            query: query.clone(),
                            filter,
                        }));
                        search.last_route_query = query;
                    }
                }
            }
        });

        let (changed, entered) = match &shell {
            Some(draft) => {
                let changed = draft.text.trim() != search.input.trim();
                if changed {
                    search.input.clone_from(&draft.text);
                }
                (changed, draft.entered)
            }
            None => search_response.map_or((false, false), |response| {
                let enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
                (response.changed(), response.has_focus() && enter)
            }),
        };
        if changed {
            let query = search.input.trim().to_owned();
            search.pending =
                if query.is_empty() { None } else { Some(PendingSearch { query, since: now }) };
        }
        if entered {
            let query = search.input.trim().to_owned();
            if !query.is_empty() {
                actions.push(UiAction::Navigate(Route::Search {
                    query: query.clone(),
                    filter: search.filter,
                }));
                search.last_route_query = query;
                search.pending = None;
            }
        } else if let Some(pending) = search.pending.clone() {
            let debounce = Duration::from_millis(search.debounce_ms);
            let elapsed = Duration::from_secs_f64((now - pending.since).max(0.0));
            if elapsed >= debounce {
                if actions.is_empty() {
                    actions.push(UiAction::Navigate(Route::Search {
                        query: pending.query.clone(),
                        filter: search.filter,
                    }));
                    search.last_route_query = pending.query;
                }
                search.pending = None;
            } else {
                ui.ctx().request_repaint_after(debounce - elapsed);
            }
        }
    }

    let query = state.search.input.trim().to_owned();
    let filter = state.search.filter;
    if query.is_empty() {
        let prompt = empty_state(
            ui,
            tokens,
            Icon::Search,
            "Search YouTube Music",
            "Type a song, album, artist or podcast above. Results update as you type.",
            None,
        );
        actions.extend(prompt);
        return actions;
    }

    match load {
        crate::LoadState::Idle | crate::LoadState::Loading => {
            let available = ui.available_height().max(120.0);
            ui.allocate_ui(egui::vec2(ui.available_width(), available), |ui| {
                ScrollArea::vertical().id_salt("search-loading").auto_shrink([false, false]).show(
                    ui,
                    |ui| {
                        if !matches!(
                            filter,
                            SearchFilter::Albums
                                | SearchFilter::Artists
                                | SearchFilter::Playlists
                                | SearchFilter::Podcasts
                        ) {
                            // The first section's heading.
                            let sk = Skeleton::begin(ui, tokens, "search-heading");
                            let (heading, _) = ui.allocate_exact_size(
                                egui::vec2(ui.available_width(), 36.0),
                                egui::Sense::hover(),
                            );
                            sk.bar(ui.painter(), heading.left(), heading.top() + 15.0, 90.0, 19.0);
                            loading_rows(ui, tokens, 7);
                        } else {
                            loading_card_grid(ui, tokens, 3);
                        }
                    },
                );
            });
        }
        crate::LoadState::Failed(error) => {
            actions.extend(error_state(ui, tokens, "search results", error));
        }
        crate::LoadState::Ready(page) => {
            let total_items: usize = page.shelves.iter().map(|shelf| shelf.items.len()).sum();
            if total_items == 0 || page.shelves.is_empty() {
                let action = (filter != SearchFilter::All).then(|| {
                    (
                        "Search all",
                        Icon::Search,
                        UiAction::Navigate(Route::Search {
                            query: query.clone(),
                            filter: SearchFilter::All,
                        }),
                    )
                });
                actions.extend(empty_state(
                    ui,
                    tokens,
                    Icon::Search,
                    &format!("No results for \"{}\"", blurb(&query, 48)),
                    if filter == SearchFilter::All {
                        "Try a different spelling or fewer words."
                    } else {
                        "No matches in this filter. Try another category or search all."
                    },
                    action,
                ));
                return actions;
            }
            actions.extend(render_results(ui, tokens, state, page, filter, now_playing_id));
        }
    }
    actions
}

enum ResultRow<'a> {
    Heading { title: &'a str, subtitle: Option<&'a str>, count: usize },
    Track(&'a MediaItem, bool),
    Cards(&'a [MediaItem]),
}

/// Kind of a cached search result row group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchGroupKind {
    Heading,
    Tracks,
    Cards,
}

/// A run of rows in the cached search layout. One heading or many compact
/// track rows or card grid rows; `first_row` is the first virtual row index.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SearchGroup {
    pub(crate) kind: SearchGroupKind,
    pub(crate) shelf: usize,
    pub(crate) start: usize,
    pub(crate) count: usize,
    pub(crate) rows: usize,
    pub(crate) first_row: usize,
    pub(crate) show_play_counts: bool,
}

fn is_track_result(item: &MediaItem) -> bool {
    matches!(item.kind, ItemKind::Song | ItemKind::Video | ItemKind::Episode | ItemKind::Upload)
        && item.playable_video_id().is_some()
}

fn result_row_at<'a>(
    page: &'a SearchPage,
    groups: &[SearchGroup],
    columns: usize,
    index: usize,
) -> Option<ResultRow<'a>> {
    let columns = columns.max(1);
    let pos = groups.partition_point(|group| group.first_row + group.rows <= index);
    let group = groups.get(pos)?;
    if index < group.first_row || index >= group.first_row + group.rows {
        return None;
    }
    let shelf = page.shelves.get(group.shelf)?;
    let row = index - group.first_row;
    match group.kind {
        SearchGroupKind::Heading => Some(ResultRow::Heading {
            title: &shelf.title,
            subtitle: shelf.subtitle.as_deref(),
            count: shelf.items.len(),
        }),
        SearchGroupKind::Tracks => shelf
            .items
            .get(group.start + row)
            .map(|item| ResultRow::Track(item, group.show_play_counts)),
        SearchGroupKind::Cards => {
            let start = group.start + row * columns;
            let end = (start + columns).min(group.start + group.count).min(shelf.items.len());
            shelf.items.get(start..end).map(ResultRow::Cards)
        }
    }
}

fn render_results(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    page: &SearchPage,
    filter: SearchFilter,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let (columns, card_width) = grid_metrics(ui.available_width());
    let mut key_hasher = DefaultHasher::new();
    std::mem::discriminant(&filter).hash(&mut key_hasher);
    columns.hash(&mut key_hasher);
    card_width.to_bits().hash(&mut key_hasher);
    page.shelves.as_ptr().addr().hash(&mut key_hasher);
    page.shelves.len().hash(&mut key_hasher);
    for shelf in &page.shelves {
        shelf.items.as_ptr().addr().hash(&mut key_hasher);
        shelf.items.len().hash(&mut key_hasher);
        shelf.title.hash(&mut key_hasher);
        shelf.subtitle.is_some().hash(&mut key_hasher);
    }
    let (layout, groups) = (&mut state.search_layout, &mut state.search_groups);
    let layout_changed = layout.begin(key_hasher.finish());
    if layout_changed {
        groups.clear();
        let mut first_row = 0usize;
        for (shelf_index, shelf) in page.shelves.iter().enumerate() {
            if !shelf.title.is_empty() {
                groups.push(SearchGroup {
                    kind: SearchGroupKind::Heading,
                    shelf: shelf_index,
                    start: 0,
                    count: 0,
                    rows: 1,
                    first_row,
                    show_play_counts: false,
                });
                layout.push_height(36.0);
                first_row += 1;
            }
            let mut item_index = 0usize;
            while item_index < shelf.items.len() {
                if is_track_result(&shelf.items[item_index]) {
                    let start = item_index;
                    while item_index < shelf.items.len()
                        && is_track_result(&shelf.items[item_index])
                    {
                        item_index += 1;
                    }
                    let count = item_index - start;
                    let show_play_counts = shelf.items[start..item_index].iter().any(|item| {
                        item.play_count.as_ref().is_some_and(|c| !c.text.trim().is_empty())
                    });
                    groups.push(SearchGroup {
                        kind: SearchGroupKind::Tracks,
                        shelf: shelf_index,
                        start,
                        count,
                        rows: count,
                        first_row,
                        show_play_counts,
                    });
                    for _ in 0..count {
                        layout.push_height(TRACK_ROW_HEIGHT + 2.0);
                    }
                    first_row += count;
                } else {
                    let start = item_index;
                    while item_index < shelf.items.len()
                        && !is_track_result(&shelf.items[item_index])
                    {
                        item_index += 1;
                    }
                    let count = item_index - start;
                    let rows = count.div_ceil(columns.max(1));
                    groups.push(SearchGroup {
                        kind: SearchGroupKind::Cards,
                        shelf: shelf_index,
                        start,
                        count,
                        rows,
                        first_row,
                        show_play_counts: false,
                    });
                    for _ in 0..rows {
                        layout.push_height(card_height(card_width) + 10.0);
                    }
                    first_row += rows;
                }
            }
        }
        layout.finish(0.0);
    }
    let images = &mut state.images;
    let dialog = &mut state.add_to_playlist;
    let force_menu_row = state.force_menu_row;
    let _ =
        show_rows_layout(ui, "search-results", layout, |row_ui, index, _rect| match result_row_at(
            page, groups, columns, index,
        ) {
            Some(ResultRow::Heading { title, subtitle, count }) => {
                row_ui.add_space(2.0);
                row_ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(display_text(title).as_ref())
                            .size(19.0)
                            .family(crate::widgets::fonts::face(
                                ui.ctx(),
                                crate::widgets::fonts::Weight::Bold,
                            ))
                            .color(crate::widgets::style::text_color(
                                tokens,
                                tokens.background.to_color32(),
                            )),
                    );
                    ui.label(
                        RichText::new(format!("{count}"))
                            .size(13.0)
                            .color(muted_text(tokens, tokens.background.to_color32())),
                    );
                    if let Some(subtitle) = subtitle {
                        ui.label(
                            RichText::new(display_text(subtitle).as_ref())
                                .size(13.0)
                                .color(muted_text(tokens, tokens.background.to_color32())),
                        );
                    }
                });
            }
            Some(ResultRow::Track(item, show_play_count)) => {
                let track = media_item_to_track(item);
                let response = show_track_row(
                    row_ui,
                    tokens,
                    images,
                    &track,
                    &TrackRowOptions {
                        number: None,
                        playlist_id: item.playlist_id.as_deref(),
                        queue_index: None,
                        queue_len: None,
                        play_queue_index: None,
                        source: None,
                        editable_playlist: None,
                        show_album: false,
                        show_artwork: true,
                        show_like: true,
                        is_current: now_playing_id == Some(track.video_id.as_str()),
                        current_paused: state.now_playing_paused,
                        not_interested: state.not_interested.contains(&track.video_id),
                        show_play_count,
                    },
                    force_menu_row == Some(index),
                );
                if let Some(action) = response.action {
                    actions.push(action);
                }
                if let Some(target) = response.open_playlist_dialog {
                    dialog.open(target);
                }
            }
            Some(ResultRow::Cards(items)) => {
                crate::widgets::virtual_list::bump_cards(items.len());
                let mut visible_prefetch = Vec::new();
                row_ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    for item in items {
                        let current = now_playing_id.is_some_and(|id| {
                            item.playable_video_id() == Some(id) || item.id == id
                        });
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
                if !visible_prefetch.is_empty() {
                    actions.push(UiAction::PrefetchVisible { routes: visible_prefetch });
                }
            }
            None => {}
        });
    actions
}

fn media_item_to_track(item: &MediaItem) -> Track {
    let artist =
        if item.subtitle.is_empty() { "Unknown artist".to_owned() } else { item.subtitle.clone() };
    Track {
        video_id: item.playable_video_id().unwrap_or(&item.id).to_owned(),
        title: item.title.clone(),
        artists: vec![ArtistRef { id: None, name: artist }],
        album: item
            .kind
            .eq(&ItemKind::Album)
            .then(|| AlbumRef { id: item.browse_id.clone(), title: item.title.clone() }),
        duration_secs: item.duration_secs,
        artwork: item.artwork.clone(),
        explicit: item.explicit,
        is_video: item.kind == ItemKind::Video,
        like: LikeState::Indifferent,
        in_library: false,
        set_video_id: None,
        play_count: item.play_count.clone(),
    }
}

/// A helper used by tests to check filter labels cover every variant.
pub fn all_filter_labels() -> Vec<&'static str> {
    SEARCH_FILTERS.iter().map(|filter| filter_label(*filter)).collect()
}
