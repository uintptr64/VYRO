//! Home page: a greeting, the things played often, curated shelves (new
//! releases, genres, mixes) and then YouTube Music's own shelves.

use std::hash::{Hash, Hasher};

use egui::{Id, Rect, ScrollArea, Sense, Ui, pos2, vec2};
use ytm_api::{AccountState, HomePage, ItemKind, LikeState, LikeTarget, MediaItem, Shelf};

use crate::UiAction;
use crate::artwork_prefetch::SIZE_TILE;
use crate::images::ArtworkRequest;
use crate::pages::common::{empty_state, error_state, load_more_button, loading_home, page_header};
use crate::pages::state::PagesState;
use crate::route::LoadState;
use crate::theme::ThemeTokens;
use crate::view_model::{
    HomeCard, Mood, SidebarState, ViewModel, home_media_card_key, home_shelf_key,
};
use crate::widgets::add_to_playlist::PlaylistDialogTarget;
use crate::widgets::card::{card_height, item_action};
use crate::widgets::context_menu::{show_home_card_menu, show_home_shelf_menu};
use crate::widgets::controls::{section_heading, section_heading_response};
use crate::widgets::home_cards::{self, Style};
use crate::widgets::icons::Icon;
use crate::widgets::shelf::show_shelf_with;
use crate::widgets::style::muted_text;
use crate::widgets::tile::{TILE_HEIGHT, TileActions, TileData, TileResponse, show_tile};

/// Widest a tile grid becomes.
const GRID_WIDTH: f32 = 1680.0;
const TILE_GAP: f32 = 8.0;
/// Room kept at the right for the scroll bar.
const SCROLL_GAP: f32 = 12.0;
/// Narrowest useful tile.
const TILE_MIN: f32 = 270.0;

/// Card width for home shelves at the current available width.
///
/// Uses the same grid metrics as library and search so cards keep one size and
/// shelves show whole cards instead of a clipped edge card.
pub fn home_card_width(ui: &Ui) -> f32 {
    crate::pages::common::grid_metrics(ui.available_width()).1
}

/// Columns and tile width of a tile grid.
pub fn tile_columns(available: f32) -> (usize, f32) {
    let width = available.min(GRID_WIDTH);
    let columns = (((width + TILE_GAP) / (TILE_MIN + TILE_GAP)).floor() as usize).clamp(1, 4);
    let tile = (width - TILE_GAP * (columns as f32 - 1.0)) / columns as f32;
    (columns, tile.floor())
}

/// Ratings and what may be changed, shared by every section.
struct Rating<'a> {
    vm: &'a ViewModel,
    signed_out: bool,
    blocked: bool,
}

impl Rating<'_> {
    fn of(&self, video_id: &str, known: LikeState) -> LikeState {
        self.vm.rated.iter().find(|(id, _)| id == video_id).map_or(known, |(_, state)| *state)
    }

    fn actions(&self, video_id: &str, known: LikeState) -> TileActions {
        TileActions { like: self.of(video_id, known), blocked: self.blocked }
    }

    /// Turns the heart and add buttons of one song into actions.
    fn apply(
        &self,
        response: TileResponse,
        song: (&str, &str, &str),
        known: LikeState,
        state: &mut PagesState,
        actions: &mut Vec<UiAction>,
    ) {
        let (video_id, title, artist) = song;
        if (response.like || response.add) && self.signed_out {
            actions.push(UiAction::OpenSignIn);
            return;
        }
        if response.like {
            let next = if self.of(video_id, known) == LikeState::Liked {
                LikeState::Indifferent
            } else {
                LikeState::Liked
            };
            actions.push(UiAction::SetLike {
                target: LikeTarget::Track { video_id: video_id.to_owned() },
                state: next,
            });
        }
        if response.add {
            state.add_to_playlist.open(PlaylistDialogTarget {
                video_id: video_id.to_owned(),
                title: title.to_owned(),
                artist: artist.to_owned(),
            });
        }
    }
}

/// Renders the home page for the given load state.
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    vm: &ViewModel,
    load: &LoadState<HomePage>,
    now_playing_id: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    ScrollArea::vertical().id_salt("home-scroll").auto_shrink([false, false]).show(ui, |ui| {
        // Room for the scroll bar, so it does not lie on the tiles.
        ui.set_max_width(ui.available_width() - SCROLL_GAP);
        let reach = reach(ui);
        let mut ahead = Vec::new();
        page_header(ui, tokens, greeting(ytm_os::local_hour()), None);
        ui.add_space(12.0);
        if vm.mood == Mood::Focus {
            focus_shelf(ui, tokens, state, vm, now_playing_id, &mut actions);
            ui.add_space(16.0);
        }
        curated(ui, tokens, state, vm, &mut actions);
        let mut below = Below { reach, ahead: &mut ahead };
        sections(ui, tokens, state, vm, load, now_playing_id, &mut below, &mut actions);
        state.images.prefetch_ahead(ui.ctx(), Id::unique("home-below").value(), &ahead);
    });
    actions
}

fn greeting(hour: Option<u8>) -> &'static str {
    match hour {
        Some(4..12) => "Good morning",
        Some(12..18) => "Good afternoon",
        Some(_) => "Good evening",
        None => "Welcome back",
    }
}

/// The grid and shelves of the app's own picks. An empty list draws nothing.
fn curated(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    vm: &ViewModel,
    actions: &mut Vec<UiAction>,
) {
    let home = &vm.home;
    let images = &mut state.images;
    if home.loading {
        home_cards::quick_skeleton(ui, tokens);
        ui.add_space(20.0);
        home_cards::shelf_skeleton(ui, tokens);
        return;
    }
    let quick: Vec<HomeCard> =
        home.quick.iter().filter(|card| !vm.hidden_cards.contains(&card.id)).cloned().collect();
    if !quick.is_empty() {
        actions.extend(home_cards::quick_grid(ui, tokens, images, &quick));
        ui.add_space(20.0);
    }
    let genres = if home.genres_are_mixes { "Made for you" } else { "Your genres" };
    for (title, style, cards) in [
        ("New releases", Style::Cover, &home.releases),
        (genres, Style::Genre, &home.genres),
        ("Discover", Style::Cover, &home.discover),
    ] {
        if vm.hidden_shelves.contains(&home_shelf_key(title)) {
            continue;
        }
        let visible: Vec<HomeCard> =
            cards.iter().filter(|card| !vm.hidden_cards.contains(&card.id)).cloned().collect();
        if visible.is_empty() {
            continue;
        }
        actions.extend(home_cards::shelf(ui, tokens, images, title, style, &visible));
    }
}

#[allow(clippy::too_many_arguments)]
fn sections(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    vm: &ViewModel,
    load: &LoadState<HomePage>,
    now_playing_id: Option<&str>,
    below: &mut Below<'_>,
    actions: &mut Vec<UiAction>,
) {
    let signed_out = matches!(vm.account, AccountState::SignedOut);
    let rating = Rating {
        vm,
        signed_out,
        blocked: !signed_out && crate::widgets::write_block::current(ui.ctx()).is_some(),
    };
    let home = match load {
        LoadState::Ready(home) => Some(home),
        _ => None,
    };
    let hidden_shelf = |title: &str| vm.hidden_shelves.contains(&home_shelf_key(title));
    let hidden_item = |item: &MediaItem| {
        vm.hidden_cards.contains(&home_media_card_key(item))
            || item.playable_video_id().is_some_and(|id| vm.not_interested.contains(id))
    };
    let visible_items = |items: &[MediaItem]| -> Vec<MediaItem> {
        items.iter().filter(|item| !hidden_item(item)).cloned().collect()
    };
    let named = |name: &str| {
        home.and_then(|home| {
            home.shelves.iter().position(|shelf| shelf.title.eq_ignore_ascii_case(name))
        })
    };
    let picks = named("Quick picks").filter(|&index| {
        !hidden_shelf("Quick picks")
            && home.is_some_and(|home| {
                let shelf = &home.shelves[index];
                let visible = shelf.items.iter().filter(|item| !hidden_item(item)).count();
                visible > 0 && shelf.items.iter().all(|item| item.playable_video_id().is_some())
            })
    });
    // Our own shelf of releases replaces theirs.
    let releases = named("New releases")
        .filter(|&index| home.is_some_and(|home| !hidden_shelf(&home.shelves[index].title)));
    let ours = !vm.home.releases.is_empty();

    if let (Some(home), Some(index)) = (home, picks) {
        let source = &home.shelves[index];
        let shelf = Shelf {
            title: source.title.clone(),
            subtitle: source.subtitle.clone(),
            items: visible_items(&source.items),
            continuation: source.continuation.clone(),
        };
        let columns = tile_columns(ui.available_width()).0.max(1);
        let count = shelf.items.len().min(columns.max(2) * 3);
        let rows = count.div_ceil(columns);
        let grid = (rows as f32 * (TILE_HEIGHT + TILE_GAP) - TILE_GAP).max(0.0);
        let estimate = 28.0 + 6.0 + grid + 20.0;
        if lazy(ui, state, ("picks", ShelfContent(&shelf)), estimate, below.reach, |ui, state| {
            quick_picks(ui, tokens, state, &rating, &shelf, now_playing_id, actions);
        }) {
            below.covers(&shelf.items, columns * 3, SIZE_TILE);
        }
    }
    match load {
        LoadState::Idle | LoadState::Loading => {
            let width = home_card_width(ui);
            loading_home(ui, tokens, width);
        }
        LoadState::Failed(error) => actions.extend(error_state(ui, tokens, "home", error)),
        LoadState::Ready(home) => {
            if home.shelves.is_empty() {
                actions.extend(empty_state(
                    ui,
                    tokens,
                    Icon::Home,
                    "Nothing to show yet",
                    "YouTube Music didn't send anything for Home. Refresh to try again.",
                    Some(("Refresh", Icon::Retry, UiAction::Refresh)),
                ));
                return;
            }
            let width = home_card_width(ui);
            let focus = vm.mood == Mood::Focus;
            let rest = (0..home.shelves.len()).filter(|&index| {
                Some(index) != picks
                    && Some(index) != releases
                    && !(focus && loud_shelf(&home.shelves[index].title))
                    && !hidden_shelf(&home.shelves[index].title)
            });
            for index in releases.filter(|_| !ours).into_iter().chain(rest) {
                let source = &home.shelves[index];
                let items = visible_items(&source.items);
                if !source.items.is_empty() && items.is_empty() {
                    continue;
                }
                let shelf = Shelf {
                    title: source.title.clone(),
                    subtitle: source.subtitle.clone(),
                    items,
                    continuation: source.continuation.clone(),
                };
                let estimate = 28.0 + 6.0 + card_height(width) + 4.0 + 14.0;
                let key = ("shelf", index, ShelfContent(&shelf));
                let first_screen = (ui.available_width() / width).ceil() as usize;
                if lazy(ui, state, key, estimate, below.reach, |ui, state| {
                    let quick = |item: &MediaItem| {
                        item.playable_video_id().map(|id| rating.actions(id, LikeState::Unknown))
                    };
                    // Shelves may share a title; their scroll positions must not.
                    let response = ui
                        .push_id(index, |ui| {
                            show_shelf_with(
                                ui,
                                tokens,
                                &mut state.images,
                                &shelf,
                                now_playing_id,
                                width,
                                Some(&quick),
                            )
                        })
                        .inner;
                    actions.extend(response.actions);
                    for (like, clicked) in [(true, response.like), (false, response.add)] {
                        let Some(item) = clicked.and_then(|index| shelf.items.get(index)) else {
                            continue;
                        };
                        if let Some(id) = item.playable_video_id() {
                            let pressed = TileResponse {
                                play: false,
                                pause: false,
                                like,
                                add: !like,
                                response: None,
                            };
                            let song = (id, item.title.as_str(), item.subtitle.as_str());
                            rating.apply(pressed, song, LikeState::Unknown, state, actions);
                        }
                    }
                    ui.add_space(14.0);
                }) {
                    below.covers(&shelf.items, first_screen, [width, width]);
                }
            }
            if let Some(action) = load_more_button(ui, tokens, home.continuation.as_ref()) {
                actions.push(action);
            }
            ui.add_space(12.0);
        }
    }
}

/// Shelves clearly about partying or working out are left out in Focus.
fn loud_shelf(title: &str) -> bool {
    let title = title.to_ascii_lowercase();
    [
        "party",
        "workout",
        "gym",
        "hype",
        "club",
        "dance",
        "cardio",
        "pump",
        "beast mode",
        "adrenaline",
        "mosh",
    ]
    .iter()
    .any(|word| title.contains(word))
}

/// The Focus shelf at the top of Home: community playlists in small groups.
fn focus_shelf(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    vm: &ViewModel,
    now_playing_id: Option<&str>,
    actions: &mut Vec<UiAction>,
) {
    section_heading(ui, tokens, "Focus", Some("Community playlists for focus and work"));
    ui.add_space(6.0);
    if vm.focus.groups.is_empty() && matches!(vm.focus.status, SidebarState::Loading) {
        let width = home_card_width(ui);
        loading_home(ui, tokens, width);
        return;
    }
    if vm.focus.groups.is_empty() {
        let message = match &vm.focus.status {
            SidebarState::Loading => "",
            SidebarState::Offline => "Offline. Focus playlists need a connection.",
            SidebarState::Failed(_) => "Couldn't load focus playlists.",
            SidebarState::Ready => "No focus playlists yet.",
        };
        ui.label(
            egui::RichText::new(message)
                .size(13.5)
                .color(muted_text(tokens, tokens.background.to_color32())),
        );
        ui.add_space(4.0);
        if ui.button("Retry").clicked() {
            actions.push(UiAction::RefreshFocus);
        }
        return;
    }
    let width = home_card_width(ui);
    for (index, group) in vm.focus.groups.iter().enumerate() {
        if vm.hidden_shelves.contains(&home_shelf_key(&group.title)) {
            continue;
        }
        let shelf = Shelf {
            title: group.title.clone(),
            subtitle: None,
            items: group
                .playlists
                .iter()
                .map(|playlist| MediaItem {
                    play_count: None,
                    id: playlist.id.clone(),
                    title: playlist.title.clone(),
                    subtitle: match playlist.count {
                        Some(1) => "1 song".to_owned(),
                        Some(count) => format!("{count} songs"),
                        None => "Playlist".to_owned(),
                    },
                    kind: ItemKind::Playlist,
                    artwork: playlist.artwork.clone(),
                    duration_secs: None,
                    video_id: None,
                    browse_id: None,
                    playlist_id: Some(playlist.id.clone()),
                    explicit: false,
                })
                .filter(|item| !vm.hidden_cards.contains(&home_media_card_key(item)))
                .collect(),
            continuation: None,
        };
        if shelf.items.is_empty() {
            continue;
        }
        let response = ui
            .push_id(("focus-shelf", index), |ui| {
                show_shelf_with(ui, tokens, &mut state.images, &shelf, now_playing_id, width, None)
            })
            .inner;
        actions.extend(response.actions);
        ui.add_space(12.0);
    }
}

/// What a shelf's height depends on, so a changed shelf is measured again.
struct ShelfContent<'a>(&'a Shelf);

impl Hash for ShelfContent<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.title.hash(state);
        self.0.subtitle.hash(state);
        self.0.items.len().hash(state);
        for item in &self.0.items {
            item.id.hash(state);
        }
    }
}

/// Pixels of scrolling ahead of the view, each way, that want their covers.
#[derive(Debug, Clone, Copy)]
struct Reach {
    top: f32,
    bottom: f32,
}

/// Covers of sections not built yet but close to scrolling into view.
struct Below<'a> {
    reach: Reach,
    ahead: &'a mut Vec<ArtworkRequest>,
}

impl Below<'_> {
    fn covers(&mut self, items: &[MediaItem], count: usize, size: [f32; 2]) {
        let urls = items.iter().take(count).filter_map(|item| item.artwork.as_ref()?.url_str());
        self.ahead.extend(urls.map(|url| ArtworkRequest::new(url, size)));
    }
}

/// How far the page's look-ahead goes: a screen in the direction of travel,
/// and further the faster it goes.
fn reach(ui: &Ui) -> Reach {
    let id = Id::unique("home-scroll-speed");
    let offset = ui.clip_rect().top() - ui.min_rect().top();
    let now = ui.input(|input| input.time);
    let last = ui.data(|data| data.get_temp::<(f32, f64)>(id));
    ui.data_mut(|data| data.insert_temp(id, (offset, now)));
    let speed = last
        .filter(|(_, at)| now > *at && now - at < 0.25)
        .map_or(0.0, |(was, at)| (offset - was) / (now - at) as f32);
    let screen = ui.clip_rect().height();
    let lead = screen + speed.abs() * 0.25;
    if speed < 0.0 {
        Reach { top: lead, bottom: screen * 0.5 }
    } else {
        Reach { top: screen * 0.5, bottom: lead }
    }
}

/// Renders a section only when it is near the screen; otherwise keeps its room.
/// An unmeasured section below the fold reserves its estimated height instead
/// of building cards and asking for their artwork before it is scrolled to.
/// Returns whether it was left out but is within `reach`: its covers are wanted.
fn lazy(
    ui: &mut Ui,
    state: &mut PagesState,
    key: impl Hash,
    estimate: f32,
    reach: Reach,
    add: impl FnOnce(&mut Ui, &mut PagesState),
) -> bool {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    (ui.available_width().round() as i32).hash(&mut hasher);
    let key = hasher.finish();
    let top = ui.cursor().top();
    // Half a screen of margin keeps keyboard focus and scrolling ahead of the view.
    let near = ui.clip_rect().expand(ui.clip_rect().height() * 0.5);
    // The section holding the keyboard focus stays, or the focus would be lost.
    let focused = ui.memory(|memory| memory.focused());
    let holds_focus = state.home_focus.is_some_and(|(at, id)| at == key && focused == Some(id));
    let height = state.home_heights.get(&key).copied().unwrap_or(estimate);
    if !holds_focus && (top > near.bottom() || top + height < near.top()) {
        let view = ui.clip_rect();
        let wanted = top < view.bottom() + reach.bottom && top + height > view.top() - reach.top;
        ui.allocate_space(vec2(1.0, (height - ui.spacing().item_spacing.y).max(0.0)));
        return wanted;
    }
    ui.scope(|ui| add(ui, state));
    let bottom = ui.cursor().top();
    if let Some(id) = focused
        && ui
            .ctx()
            .read_response(id)
            .is_some_and(|response| (top..bottom).contains(&response.rect.center().y))
    {
        state.home_focus = Some((key, id));
    }
    // Old content leaves entries behind; measuring again is cheap.
    if state.home_heights.len() >= 128 {
        state.home_heights.clear();
    }
    state.home_heights.insert(key, bottom - top);
    false
}

/// Allocates a grid and returns the rectangle of each of `count` tiles.
fn grid(ui: &mut Ui, count: usize) -> impl Iterator<Item = Rect> + use<> {
    let (columns, width) = tile_columns(ui.available_width());
    let rows = count.div_ceil(columns);
    let height = rows as f32 * (TILE_HEIGHT + TILE_GAP) - TILE_GAP;
    let (area, _) = ui.allocate_exact_size(
        vec2(columns as f32 * (width + TILE_GAP) - TILE_GAP, height.max(0.0)),
        Sense::hover(),
    );
    crate::widgets::virtual_list::bump_cards(count);
    (0..count).map(move |index| {
        let column = (index % columns) as f32;
        let row = (index / columns) as f32;
        Rect::from_min_size(
            pos2(
                area.left() + column * (width + TILE_GAP),
                area.top() + row * (TILE_HEIGHT + TILE_GAP),
            ),
            vec2(width, TILE_HEIGHT),
        )
    })
}

fn quick_picks(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    rating: &Rating<'_>,
    shelf: &Shelf,
    now_playing_id: Option<&str>,
    actions: &mut Vec<UiAction>,
) {
    let heading = section_heading_response(ui, tokens, &shelf.title, shelf.subtitle.as_deref());
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("home.shelf.{}", home_shelf_key(&shelf.title)),
        heading.rect,
        heading.has_focus()
    );
    if let Some(action) = show_home_shelf_menu(&heading, tokens, &home_shelf_key(&shelf.title)) {
        actions.push(action);
    }
    ui.add_space(6.0);
    // Three full rows.
    let (columns, _) = tile_columns(ui.available_width());
    let count = shelf.items.len().min(columns.max(2) * 3);
    for (item, rect) in shelf.items.iter().zip(grid(ui, count)) {
        let Some(video_id) = item.playable_video_id() else { continue };
        let name = format!("{} — {}", item.title, item.subtitle);
        let response = show_tile(
            ui,
            tokens,
            &mut state.images,
            rect,
            Id::unique(("quick-pick", video_id)),
            TileData {
                title: &item.title,
                subtitle: &item.subtitle,
                artwork: item.artwork.as_ref(),
                rank: None,
                current: now_playing_id == Some(video_id),
                name: &name,
            },
            Some(rating.actions(video_id, LikeState::Unknown)),
        );
        if let Some(tile_response) = response.response.as_ref()
            && let Some(action) = show_home_card_menu(
                tile_response,
                tokens,
                &home_media_card_key(item),
                Some(video_id),
            )
        {
            actions.push(action);
        }
        if response.pause {
            actions.push(UiAction::PlayPause);
        }
        if response.play {
            actions.extend(item_action(item));
        }
        let song = (video_id, item.title.as_str(), item.subtitle.as_str());
        rating.apply(response, song, LikeState::Unknown, state, actions);
    }
    ui.add_space(20.0);
}

#[cfg(test)]
mod greeting_tests {
    use super::greeting;

    #[test]
    fn the_greeting_follows_the_clock() {
        assert_eq!(greeting(Some(7)), "Good morning");
        assert_eq!(greeting(Some(13)), "Good afternoon");
        assert_eq!(greeting(Some(23)), "Good evening");
        assert_eq!(greeting(Some(1)), "Good evening");
    }
}
