//! Library page with section tabs, signed-out state, sorting/filtering and
//! virtualized lists/grids.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use egui::{RichText, Ui};
use ytm_api::{AccountState, LibraryPage, LibrarySection, MediaItem, Track};

use crate::UiAction;
use crate::pages::common::{
    TrackListOptions, empty_state, error_state, heading_row, load_more_button, loading_card_grid,
    loading_list, page_header, render_card_grid_ordered, render_track_list_ordered,
    signed_out_state,
};
use crate::pages::state::{LibrarySort, PagesState};
use crate::route::{LoadState, Route};
use crate::theme::ThemeTokens;
use crate::widgets::controls::{chip_button, search_field_labeled};
use crate::widgets::icons::Icon;
use crate::widgets::skeleton::Skeleton;
use crate::widgets::style::muted_text;
use crate::widgets::virtual_list;

/// Every library section in tab order.
pub const LIBRARY_SECTIONS: [LibrarySection; 6] = [
    LibrarySection::Songs,
    LibrarySection::Albums,
    LibrarySection::Artists,
    LibrarySection::Playlists,
    LibrarySection::Uploads,
    LibrarySection::Podcasts,
];

/// Short label for a library tab.
pub fn section_label(section: LibrarySection) -> &'static str {
    match section {
        LibrarySection::Songs => "Songs",
        LibrarySection::Albums => "Albums",
        LibrarySection::Artists => "Artists",
        LibrarySection::Playlists => "Playlists",
        LibrarySection::Uploads => "Uploads",
        LibrarySection::Podcasts => "Podcasts",
    }
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let hay = haystack.as_bytes();
        let needle = needle_lower.as_bytes();
        hay.len() >= needle.len()
            && hay.windows(needle.len()).any(|window| window.eq_ignore_ascii_case(needle))
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

fn track_matches(track: &Track, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    contains_ci(&track.title, needle_lower)
        || track.artists.iter().any(|artist| contains_ci(&artist.name, needle_lower))
        || track.album.as_ref().is_some_and(|album| contains_ci(&album.title, needle_lower))
}

fn item_matches(item: &MediaItem, needle_lower: &str) -> bool {
    needle_lower.is_empty()
        || contains_ci(&item.title, needle_lower)
        || contains_ci(&item.subtitle, needle_lower)
}

fn track_sort_key(track: &Track, sort: LibrarySort) -> String {
    match sort {
        LibrarySort::RecentlyAdded | LibrarySort::Duration => String::new(),
        LibrarySort::Title => track.title.to_lowercase(),
        LibrarySort::Artist => track.artist_names().to_lowercase(),
        LibrarySort::Album => {
            track.album.as_ref().map(|album| album.title.to_lowercase()).unwrap_or_default()
        }
    }
}

fn item_sort_key(item: &MediaItem, sort: LibrarySort) -> String {
    match sort {
        LibrarySort::RecentlyAdded | LibrarySort::Duration => String::new(),
        LibrarySort::Title => item.title.to_lowercase(),
        LibrarySort::Artist | LibrarySort::Album => item.subtitle.to_lowercase(),
    }
}

fn data_key(library: &LibraryPage) -> u64 {
    let mut hasher = DefaultHasher::new();
    library.tracks.len().hash(&mut hasher);
    (library.tracks.as_ptr() as usize).hash(&mut hasher);
    if let Some(first) = library.tracks.first() {
        first.video_id.hash(&mut hasher);
        first.title.hash(&mut hasher);
    }
    if let Some(last) = library.tracks.last() {
        last.video_id.hash(&mut hasher);
        last.title.hash(&mut hasher);
    }
    library.items.len().hash(&mut hasher);
    (library.items.as_ptr() as usize).hash(&mut hasher);
    if let Some(first) = library.items.first() {
        first.id.hash(&mut hasher);
        first.title.hash(&mut hasher);
    }
    if let Some(last) = library.items.last() {
        last.id.hash(&mut hasher);
        last.title.hash(&mut hasher);
    }
    hasher.finish()
}

fn rebuild_order(
    library: &LibraryPage,
    section: LibrarySection,
    sort: LibrarySort,
    filter: &str,
) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    let tracks_section = matches!(section, LibrarySection::Songs | LibrarySection::Uploads);
    let mut indices = Vec::new();
    if tracks_section {
        for (index, track) in library.tracks.iter().enumerate() {
            if track_matches(track, &needle) {
                indices.push(index);
            }
        }
        match sort {
            LibrarySort::RecentlyAdded => {}
            LibrarySort::Duration => {
                indices.sort_by(|&a, &b| {
                    library.tracks[a]
                        .duration_secs
                        .unwrap_or(u32::MAX)
                        .cmp(&library.tracks[b].duration_secs.unwrap_or(u32::MAX))
                        .then_with(|| a.cmp(&b))
                });
            }
            _ => {
                let mut keyed: Vec<(String, usize)> = indices
                    .into_iter()
                    .map(|index| (track_sort_key(&library.tracks[index], sort), index))
                    .collect();
                keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                indices = keyed.into_iter().map(|(_, index)| index).collect();
            }
        }
    } else {
        for (index, item) in library.items.iter().enumerate() {
            if item_matches(item, &needle) {
                indices.push(index);
            }
        }
        match sort {
            LibrarySort::RecentlyAdded => {}
            LibrarySort::Duration => {
                indices.sort_by(|&a, &b| {
                    library.items[a]
                        .duration_secs
                        .unwrap_or(u32::MAX)
                        .cmp(&library.items[b].duration_secs.unwrap_or(u32::MAX))
                        .then_with(|| a.cmp(&b))
                });
            }
            _ => {
                let mut keyed: Vec<(String, usize)> = indices
                    .into_iter()
                    .map(|index| (item_sort_key(&library.items[index], sort), index))
                    .collect();
                keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                indices = keyed.into_iter().map(|(_, index)| index).collect();
            }
        }
    }
    indices
}

/// Renders the library page for `section`.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    section: LibrarySection,
    load: &LoadState<LibraryPage>,
    account: &AccountState,
    playing_playlist: Option<&str>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let bg = tokens.background.to_color32();
    page_header(ui, tokens, "Library", Some("Liked songs, saved albums, artists and playlists"));
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        for tab in LIBRARY_SECTIONS {
            let selected = tab == section;
            let chip = chip_button(ui, tokens, section_label(tab), selected, true);
            if chip.clicked() && !selected {
                actions.push(UiAction::Navigate(Route::Library { section: tab }));
            }
        }
    });
    ui.add_space(8.0);

    if let AccountState::SignedOut = account {
        actions.extend(signed_out_state(ui, tokens, false));
        return actions;
    }
    if let AccountState::Expired = account {
        actions.extend(signed_out_state(ui, tokens, true));
        return actions;
    }

    let tracks_section = matches!(section, LibrarySection::Songs | LibrarySection::Uploads);
    match load {
        LoadState::Idle | LoadState::Loading => {
            loading_tools(ui, tokens);
            if tracks_section {
                loading_list(ui, tokens, 7);
            } else {
                loading_card_grid(ui, tokens, 3);
            }
        }
        LoadState::Failed(error) => {
            actions.extend(error_state(ui, tokens, "library", error));
        }
        LoadState::Ready(library) => {
            let source_total =
                if tracks_section { library.tracks.len() } else { library.items.len() };
            let page_key = data_key(library);

            if source_total > 0 {
                let filter_hint = if tracks_section { "Filter songs" } else { "Filter library" };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                    let field_width = (ui.available_width() * 0.34).clamp(150.0, 260.0);
                    let field_id = ui.scope_id().with("library-filter");
                    let _ = search_field_labeled(
                        ui,
                        tokens,
                        field_id,
                        &mut state.library_filter,
                        filter_hint,
                        filter_hint,
                        field_width,
                    );
                    ui.label(RichText::new("Sort").size(13.0).color(muted_text(tokens, bg)));
                    for sort in LibrarySort::ALL {
                        let selected = state.library_sort == sort;
                        if chip_button(ui, tokens, sort.label(), selected, true).clicked()
                            && !selected
                        {
                            state.library_sort = sort;
                        }
                    }
                });
                ui.add_space(4.0);
            }

            let mut cache_key = DefaultHasher::new();
            section.hash(&mut cache_key);
            state.library_filter.hash(&mut cache_key);
            state.library_sort.hash(&mut cache_key);
            page_key.hash(&mut cache_key);
            let layout_changed = state.library_order.begin(cache_key.finish());
            if layout_changed {
                let order =
                    rebuild_order(library, section, state.library_sort, &state.library_filter);
                state.library_order.finish(order);
            }
            let shown_count = state.library_order.indices().len();
            let filter_active = !state.library_filter.trim().is_empty();

            let (one, many) = match section {
                LibrarySection::Songs => ("1 song", "songs"),
                LibrarySection::Uploads => ("1 upload", "uploads"),
                LibrarySection::Albums => ("1 album", "albums"),
                LibrarySection::Artists => ("1 artist", "artists"),
                LibrarySection::Playlists => ("1 playlist", "playlists"),
                LibrarySection::Podcasts => ("1 podcast", "podcasts"),
            };
            let count_label = if filter_active {
                format!("{shown_count} of {source_total} {many}")
            } else if source_total == 1 {
                one.to_owned()
            } else {
                format!("{source_total} {many}")
            };
            heading_row(ui, |ui| {
                ui.label(RichText::new(count_label).size(13.5).color(muted_text(tokens, bg)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(action) =
                        load_more_button(ui, tokens, library.continuation.as_ref())
                    {
                        state.mark_load_more_requested(library.continuation.as_ref(), page_key);
                        actions.push(action);
                    }
                });
            });
            ui.add_space(4.0);
            if source_total == 0 {
                if tracks_section {
                    let (icon, title, message) = match section {
                        LibrarySection::Uploads => (
                            Icon::Plus,
                            "No uploads yet",
                            "Music you upload to YouTube Music appears here.",
                        ),
                        _ => (
                            Icon::Heart,
                            "No liked songs yet",
                            "Songs you like will show up here so you can play them anytime.",
                        ),
                    };
                    actions.extend(empty_state(
                        ui,
                        tokens,
                        icon,
                        title,
                        message,
                        Some(("Browse home", Icon::Home, UiAction::Navigate(Route::Home))),
                    ));
                } else {
                    let (icon, title, message) = match section {
                        LibrarySection::Albums => (
                            Icon::Album,
                            "No saved albums",
                            "Albums you save from YouTube Music appear here.",
                        ),
                        LibrarySection::Artists => (
                            Icon::Artist,
                            "No subscribed artists",
                            "Artists you subscribe to appear here.",
                        ),
                        LibrarySection::Playlists => (
                            Icon::Playlist,
                            "No saved playlists",
                            "Playlists you create or save appear here.",
                        ),
                        _ => (
                            Icon::Playlist,
                            "No podcasts yet",
                            "Podcast shows you save appear here.",
                        ),
                    };
                    actions.extend(empty_state(
                        ui,
                        tokens,
                        icon,
                        title,
                        message,
                        Some(("Browse home", Icon::Home, UiAction::Navigate(Route::Home))),
                    ));
                }
            } else if shown_count == 0 {
                let (icon, title, message) = if tracks_section {
                    (
                        Icon::Search,
                        "No songs match this filter",
                        "Clear or change the filter above to see your songs again.",
                    )
                } else {
                    (
                        Icon::Search,
                        "Nothing matches this filter",
                        "Clear or change the filter above to see your library again.",
                    )
                };
                actions.extend(empty_state(ui, tokens, icon, title, message, None));
            } else if tracks_section {
                let options = TrackListOptions {
                    playlist_id: None,
                    editable_playlist: None,
                    show_album: true,
                    show_numbers: false,
                    show_artwork: true,
                    show_like: true,
                    play_queue_start: Some(0),
                    force_menu_row: state.force_menu_row,
                    id_salt: "library-tracks",
                    current_paused: state.now_playing_paused,
                    not_interested: &state.not_interested,
                };
                let PagesState { images, add_to_playlist, library_order, .. } = state;
                actions.extend(render_track_list_ordered(
                    ui,
                    tokens,
                    images,
                    add_to_playlist,
                    &library.tracks,
                    Some(library_order.indices()),
                    options,
                    now_playing_id,
                ));
            } else {
                let PagesState { images, library_order, .. } = state;
                actions.extend(render_card_grid_ordered(
                    ui,
                    tokens,
                    images,
                    &library.items,
                    Some(library_order.indices()),
                    now_playing_id,
                    playing_playlist,
                    "library-grid",
                ));
            }
            if let Some(action) = state.auto_load_more(
                virtual_list::consume_near_end(ui.ctx()),
                library.continuation.as_ref(),
                page_key,
            ) {
                actions.push(action);
            }
        }
    }
    actions
}

/// Labels for every library tab (test helper).
pub fn all_section_labels() -> Vec<&'static str> {
    LIBRARY_SECTIONS.iter().map(|section| section_label(*section)).collect()
}

/// The filter, sort and count rows while the library loads.
fn loading_tools(ui: &mut Ui, tokens: &ThemeTokens) {
    let sk = Skeleton::begin(ui, tokens, "library-tools");
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        let field = (ui.available_width() * 0.34).clamp(150.0, 260.0);
        sk.block(ui, egui::vec2(field, 36.0), 8);
        sk.line(ui, 26.0, 13.0);
        // The sort chips.
        for width in [128.0, 55.0, 63.0, 68.0, 82.0] {
            sk.block(ui, egui::vec2(width, 30.0), 15);
        }
    });
    ui.add_space(4.0);
    heading_row(ui, |ui| sk.line(ui, 58.0, 13.5));
}
