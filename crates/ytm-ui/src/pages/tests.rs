//! Interaction tests that drive pages/widgets with synthetic pointer/keyboard
//! input and assert the emitted `UiAction`s and AccessKit names.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use egui::{
    CentralPanel, Context, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, pos2, vec2,
};
use ytm_api::testing::block_on;
use ytm_api::{
    AccountState, AlbumPage, ApiError, ArtistRef, Cancellation, DemoApi, HomePage, ItemKind,
    LibraryPage, LibrarySection, LikeState, LikeTarget, LyricsLink, MediaItem, MusicApi, PageToken,
    PlaylistEdit, PlaylistPage, QueueEntry, QueuePage, SearchFilter, Shelf, Track,
};
use ytm_core::{
    LikeStatus, PlayerState, Queue, RepeatMode, Track as CoreTrack, VideoState, VideoType,
};
use ytm_lyrics::{LyricLine, PlainLyrics, TimedLyrics};

use crate::pages::{self, PagesState};
use crate::route::{ContentState, LoadState, LoadedPage, Route};
use crate::theme::ThemeTokens;
use crate::view_model::{HomeCard, HomeOpen, PlayerAvailability, ViewModel};
use crate::widgets::add_to_playlist::{PlaylistChoice, PlaylistDialogTarget};
use crate::widgets::player_bar::{PlayerBarState, show_player_bar};
use crate::{UiAction, UiEvent};

#[derive(Debug, Clone)]
struct NodeInfo {
    label: String,
    rect: Rect,
    disabled: bool,
    description: Option<String>,
}

fn test_ctx() -> Context {
    let ctx = Context::default();
    ctx.set_pixels_per_point(1.0);
    ctx.enable_accesskit();
    ctx
}

thread_local! {
    /// Window height of the current test; raise it to reach lower Home sections.
    static SCREEN_HEIGHT: std::cell::Cell<f32> = const { std::cell::Cell::new(700.0) };
    /// Window width of the current test; lower it to exercise narrow layouts.
    static SCREEN_WIDTH: std::cell::Cell<f32> = const { std::cell::Cell::new(1000.0) };
}

fn screen_input(time: f64, events: Vec<Event>) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(
            Pos2::ZERO,
            vec2(SCREEN_WIDTH.get(), SCREEN_HEIGHT.get()),
        )),
        time: Some(time),
        events,
        ..Default::default()
    }
}

fn extract_nodes(output: &egui::FullOutput) -> Vec<NodeInfo> {
    let mut nodes = Vec::new();
    if let Some(update) = &output.platform_output.accesskit_update {
        for (_, node) in &update.nodes {
            let label = node.label().or_else(|| node.value());
            if let (Some(label), Some(bounds)) = (label, node.bounds()) {
                nodes.push(NodeInfo {
                    label: label.to_owned(),
                    rect: Rect::from_min_max(
                        pos2(bounds.x0 as f32, bounds.y0 as f32),
                        pos2(bounds.x1 as f32, bounds.y1 as f32),
                    ),
                    disabled: node.is_disabled(),
                    description: node.description().map(str::to_owned),
                });
            }
        }
    }
    nodes
}

fn frame_with_text_field(
    ctx: &Context,
    vm: &ViewModel,
    state: &mut PagesState,
    text: &mut String,
    time: f64,
    events: Vec<Event>,
    request_focus: bool,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let mut output = ctx.run_ui(screen_input(time, events), |ui| {
        CentralPanel::default().show(ui, |ui| {
            let response = ui.add(egui::TextEdit::singleline(text));
            if request_focus {
                response.request_focus();
            }
            actions = pages::render(ui, vm, state);
        });
    });
    output.textures_delta.clear();
    actions
}

fn frame(
    ctx: &Context,
    vm: &ViewModel,
    state: &mut PagesState,
    time: f64,
    events: Vec<Event>,
) -> (Vec<NodeInfo>, Vec<UiAction>) {
    let mut actions = Vec::new();
    let mut output = ctx.run_ui(screen_input(time, events), |ui| {
        CentralPanel::default().show(ui, |ui| {
            actions = pages::render(ui, vm, state);
        });
    });
    let nodes = extract_nodes(&output);
    output.textures_delta.clear();
    (nodes, actions)
}

fn frame_with_texts(
    ctx: &Context,
    vm: &ViewModel,
    state: &mut PagesState,
    time: f64,
    events: Vec<Event>,
) -> (Vec<NodeInfo>, Vec<UiAction>, Vec<String>) {
    let mut actions = Vec::new();
    let mut output = ctx.run_ui(screen_input(time, events), |ui| {
        CentralPanel::default().show(ui, |ui| {
            actions = pages::render(ui, vm, state);
        });
    });
    let nodes = extract_nodes(&output);
    let mut texts = Vec::new();
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    walk(shape, out);
                }
            }
            _ => {}
        }
    }
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut texts);
    }
    output.textures_delta.clear();
    (nodes, actions, texts)
}

fn click_pos(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

fn secondary_click_pos(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Secondary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

fn right_click_node(
    ctx: &Context,
    vm: &ViewModel,
    state: &mut PagesState,
    time: f64,
    label: &str,
) -> (Vec<NodeInfo>, Vec<UiAction>) {
    let (nodes, _) = frame(ctx, vm, state, time, vec![]);
    let node = nodes
        .iter()
        .find(|node| node.label == label)
        .unwrap_or_else(|| panic!("missing accessible node {label:?}; have {:?}", labels(&nodes)));
    let visible = node.rect.intersect(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0)));
    let pos = if visible.is_positive() { visible.center() } else { node.rect.center() };
    // Let hover-only buttons (the play disc) appear before the right-click, as
    // they do for a real pointer.
    let _ = frame(ctx, vm, state, time + 0.01, vec![Event::PointerMoved(pos)]);
    let _ = frame(ctx, vm, state, time + 0.02, vec![secondary_click_pos(pos, true)]);
    let _ = frame(ctx, vm, state, time + 0.03, vec![secondary_click_pos(pos, false)]);
    frame(ctx, vm, state, time + 0.04, vec![])
}

fn click_node(
    ctx: &Context,
    vm: &ViewModel,
    state: &mut PagesState,
    time: f64,
    label: &str,
) -> (Vec<NodeInfo>, Vec<UiAction>) {
    let (nodes, _) = frame(ctx, vm, state, time, vec![]);
    let node = nodes
        .iter()
        .find(|node| node.label == label)
        .unwrap_or_else(|| panic!("missing accessible node {label:?}; have {:?}", labels(&nodes)));
    let visible = node.rect.intersect(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0)));
    let pos = if visible.is_positive() { visible.center() } else { node.rect.center() };
    let (_, _) =
        frame(ctx, vm, state, time + 0.01, vec![Event::PointerMoved(pos), click_pos(pos, true)]);
    let (nodes, actions) = frame(ctx, vm, state, time + 0.02, vec![click_pos(pos, false)]);
    (nodes, actions)
}

fn click_label_contains(
    ctx: &Context,
    vm: &ViewModel,
    state: &mut PagesState,
    time: f64,
    needle: &str,
) -> (Vec<NodeInfo>, Vec<UiAction>) {
    let (nodes, _) = frame(ctx, vm, state, time, vec![]);
    let node = nodes
        .iter()
        .find(|node| node.label.contains(needle))
        .unwrap_or_else(|| panic!("missing node containing {needle:?}; have {:?}", labels(&nodes)));
    let visible = node.rect.intersect(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0)));
    let pos = if visible.is_positive() { visible.center() } else { node.rect.center() };
    let _ =
        frame(ctx, vm, state, time + 0.01, vec![Event::PointerMoved(pos), click_pos(pos, true)]);
    let (nodes, actions) = frame(ctx, vm, state, time + 0.02, vec![click_pos(pos, false)]);
    (nodes, actions)
}

fn labels(nodes: &[NodeInfo]) -> Vec<&str> {
    nodes.iter().map(|node| node.label.as_str()).collect()
}

fn key_event(key: Key, modifiers: Modifiers) -> Event {
    Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
}

fn demo_vm() -> ViewModel {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = ViewModel::new(ThemeTokens::dark());
    let account = block_on(api.account(&cancel)).unwrap();
    vm.apply_event(UiEvent::Account(account));
    vm.apply_event(UiEvent::PlayerState(Box::new(default_player_state())));
    vm.player.availability = PlayerAvailability::Running;
    vm
}

fn default_player_state() -> PlayerState {
    let track = CoreTrack {
        id: "demo_track_02".to_owned(),
        title: "Quiet Signals".to_owned(),
        author: "Nova Vale".to_owned(),
        channel_id: "UCdemo_01".to_owned(),
        album: None,
        album_id: None,
        like_status: LikeStatus::Indifferent,
        thumbnails: Vec::new(),
        duration_seconds: 200,
        is_live: false,
        video_type: VideoType::MusicAudio,
        metadata_filled: true,
        podcast: None,
    };
    PlayerState {
        track_state: VideoState::Paused,
        video_progress: 40.0,
        volume: 60,
        queue: Some(Queue {
            items: Vec::new(),
            automix_items: Vec::new(),
            selected_item_index: 0,
            autoplay: true,
            is_generating: false,
            is_infinite: false,
            shuffle_enabled: false,
            repeat_mode: RepeatMode::All,
        }),
        track: Some(track),
        ..Default::default()
    }
}

fn load_home(vm: &mut ViewModel) {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let route = Route::Home;
    vm.navigate(route.clone());
    let page = block_on(api.home(None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Home(page));
}

fn load_album(vm: &mut ViewModel) {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let route = Route::Album { id: "MPREb_demo_01".to_owned() };
    vm.navigate(route.clone());
    let page = block_on(api.album("MPREb_demo_01", &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Album(page));
}

fn load_playlist(vm: &mut ViewModel) {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let route = Route::Playlist { id: "PLdemo_roadtrip".to_owned() };
    vm.navigate(route.clone());
    let page = block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Playlist(page));
}

fn page_track(video_id: &str, title: &str, artists: Vec<ArtistRef>) -> Track {
    Track {
        video_id: video_id.to_owned(),
        title: title.to_owned(),
        artists,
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

#[test]
fn album_page_emits_actions_and_exposes_accessible_names() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_album(&mut vm);
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let names = labels(&nodes);
    assert!(names.contains(&"Play"), "missing Play in {names:?}");
    assert!(names.contains(&"Remove album like"), "missing album like button in {names:?}");
    assert!(
        names.iter().any(|name| name.contains("Silver Horizons")),
        "missing track row: {names:?}"
    );

    let (_, actions) = click_node(&ctx, &vm, &mut state, 1.0, "Play");
    assert!(
        matches!(
            actions.as_slice(),
            [UiAction::PlayTrack { video_id, queue_index: Some(0), .. }] if video_id == "demo_track_01"
        ),
        "{actions:?}"
    );

    let (_, actions) = click_node(&ctx, &vm, &mut state, 2.0, "Remove album like");
    assert!(
        matches!(
            actions.as_slice(),
            [UiAction::SetLike { target: LikeTarget::Album { browse_id }, state: LikeState::Indifferent }] if browse_id == "MPREb_demo_01"
        ),
        "{actions:?}"
    );

    let (_, actions) = click_label_contains(&ctx, &vm, &mut state, 3.0, "Silver Horizons —");
    assert!(
        matches!(
            actions.as_slice(),
            [UiAction::PlayTrack { video_id, queue_index: Some(0), .. }] if video_id == "demo_track_01"
        ),
        "{actions:?}"
    );
}

#[test]
fn home_in_focus_shows_the_focus_shelf_first_and_hides_loud_shelves() {
    use crate::view_model::{FocusGroupVm, FocusVm, Mood, SidebarPlaylist, SidebarState};
    SCREEN_HEIGHT.set(2400.0);
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_home(&mut vm);
    let song = |title: &str, id: &str| MediaItem {
        play_count: None,
        id: id.to_owned(),
        title: title.to_owned(),
        subtitle: "Song • Artist".to_owned(),
        kind: ItemKind::Song,
        artwork: None,
        duration_secs: Some(180),
        video_id: Some(id.to_owned()),
        browse_id: None,
        playlist_id: None,
        explicit: false,
    };
    if let ContentState::Home(LoadState::Ready(page)) = &mut vm.content {
        page.shelves.push(Shelf {
            title: "Party mix".to_owned(),
            subtitle: None,
            items: vec![song("Loud one", "loud1")],
            continuation: None,
        });
        page.shelves.push(Shelf {
            title: "Calm picks".to_owned(),
            subtitle: None,
            items: vec![song("Calm one", "calm1")],
            continuation: None,
        });
    }
    vm.apply_event(UiEvent::Focus(Box::new(FocusVm {
        status: SidebarState::Ready,
        groups: vec![FocusGroupVm {
            title: "Deep focus".to_owned(),
            playlists: vec![SidebarPlaylist {
                id: "PLfocus1".to_owned(),
                title: "Focus track".to_owned(),
                count: Some(40),
                artwork: None,
            }]
            .into(),
        }]
        .into(),
    })));
    vm.apply_event(UiEvent::Mood(Mood::Focus));
    let mut state = PagesState::new();
    let (nodes, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(texts.iter().any(|text| text == "Focus"), "{texts:?}");
    assert!(texts.iter().any(|text| text == "Deep focus"), "{texts:?}");
    assert!(texts.iter().any(|text| text == "Focus track"), "{texts:?}");
    assert!(!texts.iter().any(|text| text == "Party mix"), "{texts:?}");
    assert!(texts.iter().any(|text| text == "Calm picks"), "{texts:?}");
    let focus_top = nodes
        .iter()
        .find(|node| node.label.starts_with("Focus track — "))
        .map(|node| node.rect.top())
        .expect("focus playlist card");
    let home_top = nodes
        .iter()
        .find(|node| node.label == "Silver Horizons — Nova Vale")
        .map(|node| node.rect.top())
        .expect("home card");
    assert!(focus_top < home_top, "Focus shelf is not at the top: {focus_top} >= {home_top}");

    let (_, actions) = click_node(&ctx, &vm, &mut state, 1.0, "Focus track — 40 songs");
    assert!(
        matches!(
            actions.as_slice(),
            [UiAction::Navigate(Route::Playlist { id })] if id == "PLfocus1"
        ),
        "{actions:?}"
    );
}

#[test]
fn home_cards_play_and_navigate() {
    SCREEN_HEIGHT.set(2400.0);
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_home(&mut vm);
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(
        nodes.iter().any(|node| node.label == "Silver Horizons — Nova Vale"),
        "home cards need accessible names: {:?}",
        labels(&nodes)
    );
    let (_, actions) = click_node(&ctx, &vm, &mut state, 1.0, "Silver Horizons — Nova Vale");
    assert!(
        matches!(
            actions.as_slice(),
            [UiAction::PlayTrack { video_id, .. }] if video_id == "demo_track_01"
        ),
        "{actions:?}"
    );
    let (_, actions) = click_node(&ctx, &vm, &mut state, 2.0, "Midnight Atlas — Nova Vale");
    assert!(
        matches!(
            actions.as_slice(),
            [UiAction::Navigate(Route::Album { id })] if id == "MPREb_demo_01"
        ),
        "{actions:?}"
    );
}

fn curated_home_vm() -> ViewModel {
    let mut vm = demo_vm();
    load_home(&mut vm);
    let mut home = crate::pages::home_demo::demo_home();
    home.genres_are_mixes = true;
    let card = |id: &str, title: &str| HomeCard {
        id: id.to_owned(),
        title: title.to_owned(),
        subtitle: "Mix".to_owned(),
        covers: Vec::new(),
        open: HomeOpen::Page(Route::Playlist { id: id.trim_start_matches("pl:").to_owned() }),
        play: Some(id.trim_start_matches("pl:").to_owned()),
    };
    home.genres =
        vec![card("pl:PLamapiano", "Amapiano Hits 2026"), card("pl:PLnaija", "Naija Hits 2026")]
            .into();
    vm.apply_event(UiEvent::Home(Box::new(home)));
    vm
}

#[test]
fn home_card_and_shelf_menus_hide_curated_cards_and_shelves() {
    SCREEN_HEIGHT.set(1600.0);
    let ctx = test_ctx();
    let mut vm = curated_home_vm();
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(nodes.iter().any(|node| node.label == "Amapiano Hits 2026 — Mix"));

    let (nodes, _) = right_click_node(&ctx, &vm, &mut state, 1.0, "Amapiano Hits 2026 — Mix");
    let names = labels(&nodes);
    assert!(names.contains(&"Not interested"), "{names:?}");
    assert!(names.contains(&"Hide this card"), "{names:?}");
    let (_, actions) = click_node(&ctx, &vm, &mut state, 1.2, "Not interested");
    assert_eq!(
        actions,
        vec![UiAction::HideHomeCard { card: "pl:PLamapiano".into(), video_id: None }]
    );

    // Applying the hidden card removes it from the shelf.
    let cards = Arc::new(["pl:PLamapiano".to_owned()].into_iter().collect());
    vm.apply_event(UiEvent::HomeHidden { shelves: Default::default(), cards });
    let (nodes, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 1.4, vec![]);
    assert!(!nodes.iter().any(|node| node.label == "Amapiano Hits 2026 — Mix"));
    assert!(nodes.iter().any(|node| node.label == "Naija Hits 2026 — Mix"));
    assert!(texts.iter().any(|text| text == "Made for you"), "{texts:?}");

    let (nodes, _) = right_click_node(&ctx, &vm, &mut state, 2.0, "More options for Made for you");
    assert!(labels(&nodes).contains(&"Hide this shelf"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 2.2, "Hide this shelf");
    assert_eq!(actions, vec![UiAction::HideHomeShelf { shelf: "made for you".into() }]);

    let shelves = Arc::new(["made for you".to_owned()].into_iter().collect());
    vm.apply_event(UiEvent::HomeHidden { shelves, cards: Default::default() });
    let (nodes, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 2.4, vec![]);
    assert!(!nodes.iter().any(|node| node.label == "Naija Hits 2026 — Mix"));
    assert!(!texts.iter().any(|text| text == "Made for you"), "{texts:?}");
}

#[test]
fn home_card_menu_on_youtube_shelf_records_video_and_hides_shelf() {
    SCREEN_HEIGHT.set(2400.0);
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_home(&mut vm);
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(nodes.iter().any(|node| node.label == "Silver Horizons — Nova Vale"));

    let (nodes, _) = right_click_node(&ctx, &vm, &mut state, 1.0, "Silver Horizons — Nova Vale");
    assert!(labels(&nodes).contains(&"Not interested"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 1.2, "Not interested");
    assert_eq!(
        actions,
        vec![UiAction::HideHomeCard {
            card: "video:demo_track_01".into(),
            video_id: Some("demo_track_01".into()),
        }]
    );

    // The existing hidden-song set also removes the song card.
    vm.apply_event(UiEvent::NotInterested(Arc::new(
        ["demo_track_01".to_owned()].into_iter().collect(),
    )));
    let (nodes, _, _) = frame_with_texts(&ctx, &vm, &mut state, 1.4, vec![]);
    assert!(!nodes.iter().any(|node| node.label == "Silver Horizons — Nova Vale"));

    let (nodes, _) = right_click_node(&ctx, &vm, &mut state, 2.0, "More options for Quick picks");
    assert!(labels(&nodes).contains(&"Hide this shelf"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 2.2, "Hide this shelf");
    assert_eq!(actions, vec![UiAction::HideHomeShelf { shelf: "quick picks".into() }]);

    let shelves = Arc::new(["quick picks".to_owned()].into_iter().collect());
    vm.apply_event(UiEvent::HomeHidden { shelves, cards: Default::default() });
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 2.4, vec![]);
    assert!(!texts.iter().any(|text| text == "Quick picks"), "{texts:?}");
    assert!(!texts.iter().any(|text| text == "Silver Horizons"), "{texts:?}");
}

#[test]
fn library_playlist_cards_show_playing_state_and_toggle() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Library { section: LibrarySection::Playlists };
    vm.navigate(route.clone());
    let page = block_on(api.library(LibrarySection::Playlists, None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Library(page));
    vm.library.playing_id = Some("PLdemo_roadtrip".into());
    vm.player.state.track_state = VideoState::Playing;
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let card = nodes
        .iter()
        .find(|node| node.label == "Road Trip Mix — Playlist • 24 songs")
        .expect("playlist card");
    let pos = card.rect.center();
    let _ = frame(&ctx, &vm, &mut state, 0.1, vec![Event::PointerMoved(pos)]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.2, vec![]);
    assert!(nodes.iter().any(|node| node.label == "Pause Road Trip Mix"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.3, "Pause Road Trip Mix");
    assert_eq!(actions, vec![UiAction::PlayPause]);

    vm.player.state.track_state = VideoState::Paused;
    let _ = frame(&ctx, &vm, &mut state, 0.4, vec![Event::PointerMoved(pos)]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.5, vec![]);
    assert!(nodes.iter().any(|node| node.label == "Play Road Trip Mix"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.6, "Play Road Trip Mix");
    assert_eq!(actions, vec![UiAction::PlayPause]);

    vm.library.playing_id = Some("PLdemo_evening".into());
    vm.player.state.track_state = VideoState::Playing;
    let _ = frame(&ctx, &vm, &mut state, 0.7, vec![Event::PointerMoved(pos)]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.8, vec![]);
    assert!(nodes.iter().any(|node| node.label == "Play Road Trip Mix"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.9, "Play Road Trip Mix");
    assert_eq!(actions, vec![UiAction::PlayPlaylist { playlist_id: "PLdemo_roadtrip".into() }]);
}

#[test]
fn search_debounces_and_emits_navigate_after_delay() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Search { query: "silver".to_owned(), filter: SearchFilter::All };
    vm.navigate(route.clone());
    let page = block_on(api.search("silver", SearchFilter::All, None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Search(page));
    let mut state = PagesState::new();
    state.search.input = "silver".to_owned();
    state.search.last_route_query = "silver".to_owned();
    state.search.focus_requested = true;

    let (nodes, actions) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(actions.is_empty(), "{actions:?}");
    assert!(
        nodes.iter().any(|node| node.label == "Search YouTube Music"),
        "search field should be exposed to accesskit: {:?}",
        labels(&nodes)
    );
    // Type one character; no navigation before the debounce deadline.
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.05, vec![Event::Text("g".to_owned())]);
    assert!(actions.is_empty(), "debounce must not fire immediately: {actions:?}");
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.2, vec![]);
    assert!(actions.is_empty(), "debounce must not fire at 200ms: {actions:?}");
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.5, vec![]);
    assert!(
        matches!(
            actions.as_slice(),
            [UiAction::Navigate(Route::Search { query, filter: SearchFilter::All })] if query == "silverg"
        ),
        "{actions:?}"
    );
}

#[test]
fn player_bar_controls_and_sliders_emit_actions() {
    let ctx = test_ctx();
    let vm = demo_vm();
    let mut bar_state = PlayerBarState::default();
    let mut run = |time: f64, events: Vec<Event>| -> (Vec<NodeInfo>, Vec<UiAction>) {
        let mut actions = Vec::new();
        let mut output = ctx.run_ui(screen_input(time, events), |ui| {
            CentralPanel::default().show(ui, |ui| {
                actions = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
            });
        });
        let nodes = extract_nodes(&output);
        output.textures_delta.clear();
        (nodes, actions)
    };
    let (nodes, _) = run(0.0, vec![]);
    for expected in [
        "Play",
        "Shuffle",
        "Previous track",
        "Next track",
        "Repeat all",
        "Like current track",
        "Queue",
        "Lyrics",
        "Seek",
        "Volume",
    ] {
        assert!(labels(&nodes).contains(&expected), "missing {expected:?}: {:?}", labels(&nodes));
    }
    let click = |run: &mut dyn FnMut(f64, Vec<Event>) -> (Vec<NodeInfo>, Vec<UiAction>),
                 nodes: &[NodeInfo],
                 label: &str,
                 time: f64|
     -> Vec<UiAction> {
        let node = nodes.iter().find(|node| node.label == label).expect(label);
        let pos = node.rect.center();
        let _ = run(time, vec![Event::PointerMoved(pos), click_pos(pos, true)]);
        run(time + 0.01, vec![click_pos(pos, false)]).1
    };

    let actions = click(&mut run, &nodes, "Play", 1.0);
    assert_eq!(actions, vec![UiAction::PlayPause]);
    let actions = click(&mut run, &nodes, "Like current track", 2.0);
    assert!(
        matches!(actions.as_slice(), [UiAction::SetLike { target: LikeTarget::Track { video_id }, state: LikeState::Liked }] if video_id == "demo_track_02")
    );
    let actions = click(&mut run, &nodes, "Shuffle", 3.0);
    assert_eq!(actions, vec![UiAction::ToggleShuffle]);
    let actions = click(&mut run, &nodes, "Next track", 4.0);
    assert_eq!(actions, vec![UiAction::Next]);
    let actions = click(&mut run, &nodes, "Repeat all", 5.0);
    assert_eq!(actions, vec![UiAction::CycleRepeatMode]);
    let actions = click(&mut run, &nodes, "Queue", 6.0);
    assert_eq!(actions, vec![UiAction::Navigate(Route::Queue)]);
    let actions = click(&mut run, &nodes, "Lyrics", 7.0);
    assert_eq!(
        actions,
        vec![UiAction::Navigate(Route::Lyrics { video_id: "demo_track_02".to_owned() })]
    );
    let actions = click(&mut run, &nodes, "Mute", 9.0);
    assert_eq!(actions, vec![UiAction::ToggleMute]);

    // Seek rail: click at 25% of its bounds produces a clamped SeekTo.
    let seek = nodes.iter().find(|node| node.label == "Seek").unwrap();
    let seek_pos = pos2(seek.rect.left() + seek.rect.width() * 0.25, seek.rect.center().y);
    let _ = run(10.0, vec![Event::PointerMoved(seek_pos), click_pos(seek_pos, true)]);
    let (_, actions) = run(10.01, vec![click_pos(seek_pos, false)]);
    assert!(
        matches!(actions.as_slice(), [UiAction::SeekTo(seconds)] if *seconds > 10.0 && *seconds < 190.0),
        "{actions:?}"
    );

    let volume = nodes.iter().find(|node| node.label == "Volume").unwrap();
    let volume_pos = pos2(volume.rect.left() + volume.rect.width() * 0.25, volume.rect.center().y);
    let _ = run(11.0, vec![Event::PointerMoved(volume_pos), click_pos(volume_pos, true)]);
    let (_, actions) = run(11.01, vec![click_pos(volume_pos, false)]);
    assert!(matches!(actions.as_slice(), [UiAction::SetVolume(_)]), "{actions:?}");
}

#[test]
fn player_bar_cover_opens_the_tracks_album() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    vm.player.state.track.as_mut().unwrap().album_id = Some("MPREb_demo_01".into());
    let mut bar_state = PlayerBarState::default();
    let (nodes, _) = frame_with_bar(&ctx, &vm, &mut bar_state, 0.0, vec![]);
    let cover = nodes.iter().find(|node| node.label == "Open album").expect("cover button");
    let pos = cover.rect.center();
    let _ = frame_with_bar(
        &ctx,
        &vm,
        &mut bar_state,
        0.01,
        vec![Event::PointerMoved(pos), click_pos(pos, true)],
    );
    let (_, actions) = frame_with_bar(&ctx, &vm, &mut bar_state, 0.02, vec![click_pos(pos, false)]);
    assert_eq!(actions, vec![UiAction::Navigate(Route::Album { id: "MPREb_demo_01".to_owned() })]);
    let plain_ctx = test_ctx();
    let plain = demo_vm();
    let mut plain_state = PlayerBarState::default();
    let (plain_nodes, _) = frame_with_bar(&plain_ctx, &plain, &mut plain_state, 0.0, vec![]);
    // Without an id the cover still asks for the album; a podcast episode does not.
    assert!(plain_nodes.iter().any(|node| node.label == "Open album"));
    let mut episode = demo_vm();
    episode.player.state.track.as_mut().unwrap().podcast = Some("Show".into());
    let (nodes, _) =
        frame_with_bar(&test_ctx(), &episode, &mut PlayerBarState::default(), 0.0, vec![]);
    assert!(!nodes.iter().any(|node| node.label == "Open album"));
}

#[test]
fn player_bar_speed_control_shows_current_speed_and_emits_change() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    vm.player.speed = 1.0;
    let mut bar_state = PlayerBarState::default();
    let mut run =
        |vm: &ViewModel, time: f64, events: Vec<Event>| -> (Vec<NodeInfo>, Vec<UiAction>) {
            let mut actions = Vec::new();
            let mut output = ctx.run_ui(screen_input(time, events), |ui| {
                CentralPanel::default().show(ui, |ui| {
                    actions = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
                });
            });
            let nodes = extract_nodes(&output);
            output.textures_delta.clear();
            (nodes, actions)
        };
    let (nodes, _) = run(&vm, 0.0, vec![]);
    let button = nodes
        .iter()
        .find(|node| node.label.starts_with("Playback speed"))
        .unwrap_or_else(|| panic!("no speed control: {:?}", labels(&nodes)));
    assert_eq!(button.label, "Playback speed: 1x");
    let pos = button.rect.center();
    let _ = run(&vm, 1.0, vec![Event::PointerMoved(pos), click_pos(pos, true)]);
    let _ = run(&vm, 1.01, vec![click_pos(pos, false)]);
    let (nodes, _) = run(&vm, 1.02, vec![]);
    for label in ["0.5x", "0.75x", "1x", "1.25x", "1.5x", "1.75x", "2x"] {
        assert!(labels(&nodes).contains(&label), "menu missing {label}: {:?}", labels(&nodes));
    }
    let choice = nodes.iter().find(|node| node.label == "1.5x").expect("1.5x choice");
    let choice_pos = choice.rect.center();
    let _ = run(&vm, 2.0, vec![Event::PointerMoved(choice_pos), click_pos(choice_pos, true)]);
    let (_, actions) = run(&vm, 2.01, vec![click_pos(choice_pos, false)]);
    assert_eq!(actions, vec![UiAction::SetPlaybackSpeed(1.5)]);

    vm.player.speed = 1.5;
    let (nodes, _) = run(&vm, 3.0, vec![]);
    assert!(nodes.iter().any(|node| node.label == "Playback speed: 1.5x"), "{:?}", labels(&nodes));
}

#[test]
fn player_bar_handles_ads_honestly() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    vm.player.state.ad_playing = true;
    vm.player.state.track_state = VideoState::Playing;
    let mut bar_state = PlayerBarState::default();
    let (nodes, _) = frame_with_bar(&ctx, &vm, &mut bar_state, 0.0, vec![]);
    assert!(!labels(&nodes).contains(&"Seek"), "ad must not expose a seek slider");
    let next = nodes.iter().find(|node| node.label == "Next track").expect("next button");
    let pos = next.rect.center();
    let _ = frame_with_bar(
        &ctx,
        &vm,
        &mut bar_state,
        0.01,
        vec![Event::PointerMoved(pos), click_pos(pos, true)],
    );
    let (_, actions) = frame_with_bar(&ctx, &vm, &mut bar_state, 0.02, vec![click_pos(pos, false)]);
    assert!(actions.is_empty(), "next must be disabled during an ad: {actions:?}");
}

#[test]
fn player_bar_unavailable_shows_reason_and_retry_host_action() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let reason = "Playback stopped unexpectedly several times. Use Try again to restart it.";
    vm.player.availability = PlayerAvailability::Unavailable { reason: reason.to_owned() };
    let mut bar_state = PlayerBarState::default();
    let (nodes, _) = frame_with_bar(&ctx, &vm, &mut bar_state, 0.0, vec![]);
    let labels = labels(&nodes);
    assert!(labels.contains(&"Playback unavailable"), "{labels:?}");
    assert!(labels.contains(&reason), "{labels:?}");
    assert!(labels.contains(&"Try again"), "{labels:?}");
    let retry = nodes.iter().find(|node| node.label == "Try again").expect("Try again button");
    let pos = retry.rect.center();
    let _ = frame_with_bar(
        &ctx,
        &vm,
        &mut bar_state,
        0.01,
        vec![Event::PointerMoved(pos), click_pos(pos, true)],
    );
    let (_, actions) = frame_with_bar(&ctx, &vm, &mut bar_state, 0.02, vec![click_pos(pos, false)]);
    assert_eq!(actions, vec![UiAction::RetryStream]);
}

fn frame_with_bar(
    ctx: &Context,
    vm: &ViewModel,
    bar_state: &mut PlayerBarState,
    time: f64,
    events: Vec<Event>,
) -> (Vec<NodeInfo>, Vec<UiAction>) {
    let mut actions = Vec::new();
    let mut output = ctx.run_ui(screen_input(time, events), |ui| {
        CentralPanel::default().show(ui, |ui| {
            actions = show_player_bar(ui, &vm.player, &vm.theme, bar_state);
        });
    });
    let nodes = extract_nodes(&output);
    output.textures_delta.clear();
    (nodes, actions)
}

#[test]
fn lyrics_timed_highlight_click_seeks_and_plain_has_no_highlight() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let video_id = "demo_track_02";
    let route = Route::Lyrics { video_id: video_id.to_owned() };
    vm.navigate(route.clone());
    vm.set_page(
        route,
        LoadedPage::Lyrics(Some(LyricsLink {
            video_id: video_id.to_owned(),
            browse_id: "MPLYt_demo_track_02".to_owned(),
            title: Some("Lyrics: Quiet Signals".to_owned()),
        })),
    );
    vm.player.state.video_progress = 42.0;
    let mut state = PagesState::new();
    state.set_lyrics(
        video_id,
        ytm_lyrics::Lyrics::Timed(TimedLyrics {
            video_id: video_id.to_owned(),
            source: Some("Source: Demo lyrics".to_owned()),
            lines: vec![
                LyricLine { text: "First line".to_owned(), start_ms: 0, end_ms: 20_000 },
                LyricLine {
                    text: "We keep the quiet signals on".to_owned(),
                    start_ms: 40_000,
                    end_ms: 48_000,
                },
                LyricLine { text: "Last line".to_owned(), start_ms: 60_000, end_ms: 70_000 },
            ],
        }),
    );
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(
        labels(&nodes).contains(&"Seek to line: We keep the quiet signals on"),
        "{:?}",
        labels(&nodes)
    );
    let (_, actions) =
        click_node(&ctx, &vm, &mut state, 1.0, "Seek to line: We keep the quiet signals on");
    assert!(
        matches!(actions.as_slice(), [UiAction::SeekTo(seconds)] if (*seconds - 40.0).abs() < 0.01),
        "{actions:?}"
    );

    state.set_lyrics(
        video_id,
        ytm_lyrics::Lyrics::Plain(PlainLyrics {
            video_id: video_id.to_owned(),
            source: None,
            lines: vec!["Plain line one".to_owned(), "Plain line two".to_owned()],
        }),
    );
    let (nodes, _) = frame(&ctx, &vm, &mut state, 2.0, vec![]);
    assert!(!labels(&nodes).iter().any(|label| label.starts_with("Seek to line:")));
    assert!(labels(&nodes).contains(&"Plain line one"), "{:?}", labels(&nodes));
}

#[test]
fn signed_out_and_offline_states_emit_useful_actions() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    vm.apply_event(UiEvent::Account(AccountState::SignedOut));
    let route = Route::Library { section: LibrarySection::Songs };
    vm.navigate(route.clone());
    vm.set_error(route, ApiError::NotSignedIn);
    let mut state = PagesState::new();
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.0, "Sign in");
    assert_eq!(actions, vec![UiAction::OpenSignIn]);

    let route = Route::Home;
    vm.navigate(route.clone());
    vm.set_error(route, ApiError::Offline);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 1.0, vec![]);
    assert!(labels(&nodes).contains(&"Try again"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 2.0, "Try again");
    assert_eq!(actions, vec![UiAction::Refresh]);
}

#[test]
fn add_to_playlist_dialog_emits_add_and_create_actions() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_playlist(&mut vm);
    let mut state = PagesState::new();
    state.set_playlist_choices(vec![PlaylistChoice {
        id: "p1".to_owned(),
        title: "Road Trip".to_owned(),
        artwork: None,
        count: None,
    }]);
    state.add_to_playlist.open(PlaylistDialogTarget {
        video_id: "v1".to_owned(),
        title: "Song".to_owned(),
        artist: "Artist".to_owned(),
    });
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.1, vec![]);
    assert!(labels(&nodes).contains(&"Road Trip"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 1.0, "Road Trip");
    assert_eq!(
        actions,
        vec![UiAction::AddToPlaylist { playlist_id: "p1".to_owned(), video_id: "v1".to_owned() }]
    );

    state.add_to_playlist.open(PlaylistDialogTarget {
        video_id: "v1".to_owned(),
        title: "Song".to_owned(),
        artist: "Artist".to_owned(),
    });
    state.add_to_playlist.new_name = "Fresh Mix".to_owned();
    let (_, actions) = click_node(&ctx, &vm, &mut state, 2.0, "Create & add");
    match actions.as_slice() {
        [UiAction::CreatePlaylist(request)] => {
            assert_eq!(request.title, "Fresh Mix");
            assert_eq!(request.video_ids, vec!["v1".to_owned()]);
        }
        other => panic!("expected CreatePlaylist, got {other:?}"),
    }
}

#[test]
fn keyboard_shortcuts_emit_actions_and_request_search_focus() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_album(&mut vm);
    load_home(&mut vm); // history can now go back to the album
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);

    let (_, actions) =
        frame(&ctx, &vm, &mut state, 1.0, vec![key_event(Key::Space, Modifiers::NONE)]);
    assert_eq!(without_prefetch(actions), vec![UiAction::PlayPause]);
    let (_, actions) =
        frame(&ctx, &vm, &mut state, 2.0, vec![key_event(Key::ArrowRight, Modifiers::NONE)]);
    let actions = without_prefetch(actions);
    assert!(
        matches!(actions.as_slice(), [UiAction::SeekTo(seconds)] if (*seconds - 45.0).abs() < 0.01),
        "{actions:?}"
    );
    let (_, actions) =
        frame(&ctx, &vm, &mut state, 3.0, vec![key_event(Key::ArrowUp, Modifiers::NONE)]);
    assert_eq!(without_prefetch(actions), vec![UiAction::SetVolume(65)]);
    let (_, actions) =
        frame(&ctx, &vm, &mut state, 4.0, vec![key_event(Key::ArrowLeft, Modifiers::ALT)]);
    assert_eq!(without_prefetch(actions), vec![UiAction::Back]);
    let (_, actions) =
        frame(&ctx, &vm, &mut state, 5.0, vec![key_event(Key::F, Modifiers::COMMAND)]);
    let actions = without_prefetch(actions);
    assert!(
        matches!(actions.as_slice(), [UiAction::Navigate(Route::Search { .. })]),
        "{actions:?}"
    );
    assert!(state.search.focus_requested);
}

#[test]
fn search_page_autofocuses_and_typing_suppresses_global_shortcuts() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    load_home(&mut vm);
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);

    // Navigate to Search like the shell/controller after pressing Enter in the
    // global search box or clicking Explore.
    let route = Route::Search { query: "daft".to_owned(), filter: SearchFilter::All };
    vm.navigate(route.clone());
    let page = block_on(api.search("daft", SearchFilter::All, None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Search(page));
    let (nodes, actions) = frame(&ctx, &vm, &mut state, 1.0, vec![]);
    assert!(actions.is_empty(), "{actions:?}");
    assert!(
        nodes.iter().any(|node| node.label == "Search YouTube Music"),
        "search field should be exposed to accesskit: {:?}",
        labels(&nodes)
    );
    assert!(!state.search.focus_requested, "entry focus request should be consumed");
    assert!(ctx.memory(|memory| memory.focused()).is_some(), "inline search field autofocus");

    // Space in the focused field must insert a space, never emit PlayPause.
    let (_, actions) = frame(
        &ctx,
        &vm,
        &mut state,
        1.05,
        vec![key_event(Key::Space, Modifiers::NONE), Event::Text(" ".to_owned())],
    );
    assert!(actions.is_empty(), "Space in search field emitted {actions:?}");
    assert_eq!(state.search.input, "daft ");

    // Arrows/history/search-focus shortcuts are also ignored while typing.
    let (_, actions) = frame(
        &ctx,
        &vm,
        &mut state,
        1.10,
        vec![
            key_event(Key::ArrowRight, Modifiers::NONE),
            key_event(Key::ArrowUp, Modifiers::NONE),
            key_event(Key::ArrowLeft, Modifiers::ALT),
        ],
    );
    assert!(actions.is_empty(), "typing leaked global actions {actions:?}");

    let (_, actions) = frame(
        &ctx,
        &vm,
        &mut state,
        1.15,
        vec![
            key_event(Key::F, Modifiers::COMMAND),
            key_event(Key::Slash, Modifiers::NONE),
            Event::Text("/".to_owned()),
        ],
    );
    assert!(actions.is_empty(), "typing leaked global actions {actions:?}");
    assert!(state.search.input.contains(' '), "{:?}", state.search.input);
    assert!(state.search.input.contains('/'), "{:?}", state.search.input);
    assert!(!state.search.focus_requested);

    // Enter/Escape are local to the field/dialog flow, never playback keys.
    let (_, actions) = frame(
        &ctx,
        &vm,
        &mut state,
        1.20,
        vec![key_event(Key::Enter, Modifiers::NONE), key_event(Key::Escape, Modifiers::NONE)],
    );
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            UiAction::PlayPause
                | UiAction::SeekTo(_)
                | UiAction::SetVolume(_)
                | UiAction::Back
                | UiAction::Forward
        )),
        "Enter/Escape emitted global actions {actions:?}"
    );
}

#[test]
fn any_focused_text_field_suppresses_global_shortcuts_and_inserts_space() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_album(&mut vm);
    load_home(&mut vm); // history can go back
    let mut state = PagesState::new();
    let mut text = String::new();

    let actions = frame_with_text_field(&ctx, &vm, &mut state, &mut text, 0.0, vec![], true);
    assert!(actions.is_empty(), "{actions:?}");
    assert!(ctx.text_edit_focused(), "text field should own focus");

    let actions = frame_with_text_field(
        &ctx,
        &vm,
        &mut state,
        &mut text,
        1.0,
        vec![key_event(Key::Space, Modifiers::NONE), Event::Text(" ".to_owned())],
        false,
    );
    let actions = without_prefetch(actions);
    assert!(actions.is_empty(), "Space emitted {actions:?}");
    assert_eq!(text, " ");

    let actions = frame_with_text_field(
        &ctx,
        &vm,
        &mut state,
        &mut text,
        1.1,
        vec![
            key_event(Key::ArrowLeft, Modifiers::NONE),
            key_event(Key::ArrowRight, Modifiers::NONE),
            key_event(Key::ArrowUp, Modifiers::NONE),
            key_event(Key::ArrowDown, Modifiers::NONE),
            key_event(Key::ArrowLeft, Modifiers::ALT),
        ],
        false,
    );
    let actions = without_prefetch(actions);
    assert!(actions.is_empty(), "arrows emitted {actions:?}");
    assert_eq!(text, " ");

    let actions = frame_with_text_field(
        &ctx,
        &vm,
        &mut state,
        &mut text,
        1.2,
        vec![
            key_event(Key::F, Modifiers::COMMAND),
            key_event(Key::Slash, Modifiers::NONE),
            Event::Text("/".to_owned()),
        ],
        false,
    );
    let actions = without_prefetch(actions);
    assert!(actions.is_empty(), "shortcuts emitted {actions:?}");
    assert_eq!(text.len(), 2, "both typed characters should be inserted: {text:?}");
    assert!(text.contains(' '), "{text:?}");
    assert!(text.contains('/'), "{text:?}");
    assert!(!state.search.focus_requested);

    let actions = frame_with_text_field(
        &ctx,
        &vm,
        &mut state,
        &mut text,
        1.3,
        vec![key_event(Key::Enter, Modifiers::NONE), key_event(Key::Escape, Modifiers::NONE)],
        false,
    );
    let actions = without_prefetch(actions);
    assert!(actions.is_empty(), "Enter/Escape emitted {actions:?}");
}

#[test]
fn add_to_playlist_dialog_field_typing_space_does_not_toggle_playback() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_home(&mut vm);
    let mut state = PagesState::new();
    state.add_to_playlist.open(PlaylistDialogTarget {
        video_id: "v1".to_owned(),
        title: "Song".to_owned(),
        artist: "Artist".to_owned(),
    });
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (_, actions) = frame(
        &ctx,
        &vm,
        &mut state,
        0.1,
        vec![key_event(Key::Space, Modifiers::NONE), Event::Text(" ".to_owned())],
    );
    assert!(!actions.iter().any(|action| matches!(action, UiAction::PlayPause)), "{actions:?}");
    assert_eq!(state.add_to_playlist.new_name, " ");
}

#[test]
fn search_focus_shortcut_focuses_inline_field_when_it_lost_focus() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Search { query: "daft".to_owned(), filter: SearchFilter::All };
    vm.navigate(route.clone());
    let page = block_on(api.search("daft", SearchFilter::All, None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Search(page));
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(ctx.memory(|memory| memory.focused()).is_some());

    ctx.memory_mut(|memory| memory.stop_text_input());
    assert!(!ctx.text_edit_focused());

    let (_, actions) =
        frame(&ctx, &vm, &mut state, 1.0, vec![key_event(Key::F, Modifiers::COMMAND)]);
    assert!(actions.is_empty(), "{actions:?}");
    assert!(ctx.memory(|memory| memory.focused()).is_some(), "Ctrl+F should refocus inline field");
    assert!(!state.search.focus_requested);
    assert!(ctx.input(|input| !input.key_pressed(Key::F)), "shortcut should be consumed");
}

#[test]
fn five_thousand_track_album_page_only_builds_visible_rows() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Album { id: "long".to_owned() };
    vm.navigate(route.clone());
    let mut tracks = Vec::with_capacity(5000);
    for index in 0..5000usize {
        tracks.push(Track {
            video_id: format!("long_{index:05}"),
            title: format!("Track {:04} Long Title", index + 1),
            artists: vec![ArtistRef { id: None, name: "Demo Artist".to_owned() }],
            album: None,
            duration_secs: Some(180),
            artwork: Some(ytm_api::Artwork::generated(index as u64 + 1, 256)),
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        });
    }
    let album = AlbumPage {
        id: "long".to_owned(),
        title: "Long Album".to_owned(),
        artists: vec![ArtistRef { id: None, name: "Demo Artist".to_owned() }],
        year: Some(2026),
        description: None,
        artwork: None,
        track_count: 5000,
        duration_secs: 900_000,
        like: LikeState::Indifferent,
        in_library: false,
        tracks,
        continuation: None,
        play_count: None,
    };
    vm.set_page(route, LoadedPage::Album(album));
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    // The best of several frames: a busy machine can stall any single one.
    let elapsed = (1..=5)
        .map(|tick| {
            let started = std::time::Instant::now();
            let _ = frame(&ctx, &vm, &mut state, f64::from(tick) * 0.01, vec![]);
            started.elapsed()
        })
        .min()
        .expect("frames");
    let row_count = nodes.iter().filter(|node| node.label.contains("Track 0")).count();
    assert!(row_count > 0 && row_count < 40, "built {row_count} rows for 5000 tracks");
    assert!(elapsed.as_millis() < 500, "frame took {elapsed:?}");
    let (_, actions) = click_label_contains(&ctx, &vm, &mut state, 1.0, "Track 0001 Long Title —");
    assert!(
        matches!(actions.as_slice(), [UiAction::PlayTrack { video_id, .. }] if video_id == "long_00000"),
        "{actions:?}"
    );
}

#[test]
fn context_menu_emits_queue_add_from_track_row() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_album(&mut vm);
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let more = nodes
        .iter()
        .find(|node| node.label == "More options for Silver Horizons")
        .expect("kebab button");
    let pos = more.rect.center();
    let _ =
        frame(&ctx, &vm, &mut state, 0.01, vec![Event::PointerMoved(pos), click_pos(pos, true)]);
    let _ = frame(&ctx, &vm, &mut state, 0.02, vec![click_pos(pos, false)]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.03, vec![]);
    assert!(labels(&nodes).contains(&"Add to queue"), "menu did not open: {:?}", labels(&nodes));
    let item = nodes.iter().find(|node| node.label == "Add to queue").unwrap();
    let pos = item.rect.center();
    let _ =
        frame(&ctx, &vm, &mut state, 0.04, vec![Event::PointerMoved(pos), click_pos(pos, true)]);
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.05, vec![click_pos(pos, false)]);
    assert_eq!(actions, vec![UiAction::QueueAdd { video_id: "demo_track_01".to_owned() }]);
}

#[test]
fn long_home_shelf_builds_only_visible_cards() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Home;
    vm.navigate(route.clone());
    let items: Vec<MediaItem> = (0..200)
        .map(|index| MediaItem {
            id: format!("item_{index}"),
            title: format!("Shelf Item {index}"),
            subtitle: "Artist".to_owned(),
            kind: ItemKind::Album,
            artwork: Some(ytm_api::Artwork::generated(index as u64 + 1, 256)),
            duration_secs: None,
            video_id: None,
            browse_id: Some(format!("album_{index}")),
            playlist_id: None,
            explicit: false,
            play_count: None,
        })
        .collect();
    vm.set_page(
        route,
        LoadedPage::Home(HomePage {
            shelves: vec![Shelf {
                title: "Huge Shelf".to_owned(),
                subtitle: None,
                items,
                continuation: Some(PageToken::new("more")),
            }],
            continuation: None,
        }),
    );
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let card_count = nodes.iter().filter(|node| node.label.contains("Shelf Item")).count();
    assert!(card_count > 0 && card_count < 40, "built {card_count} nodes for 200 items");
}

#[test]
fn unicode_titles_render_without_boxes_or_panics() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Album { id: "unicode".to_owned() };
    vm.navigate(route.clone());
    let tracks = vec![
        Track {
            video_id: "jp".to_owned(),
            title: "夜に駆ける".to_owned(),
            artists: vec![ArtistRef { id: None, name: "YOASOBI".to_owned() }],
            album: None,
            duration_secs: Some(200),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        },
        Track {
            video_id: "kr".to_owned(),
            title: "봄날".to_owned(),
            artists: vec![ArtistRef { id: None, name: "방탄소년단".to_owned() }],
            album: None,
            duration_secs: Some(240),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        },
        Track {
            video_id: "zh".to_owned(),
            title: "晴天".to_owned(),
            artists: vec![ArtistRef { id: None, name: "周杰伦".to_owned() }],
            album: None,
            duration_secs: Some(269),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        },
        Track {
            video_id: "ar".to_owned(),
            title: "مرحبا بالعالم".to_owned(),
            artists: vec![ArtistRef { id: None, name: "موسيقى".to_owned() }],
            album: None,
            duration_secs: Some(180),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        },
        Track {
            video_id: "emoji".to_owned(),
            title: "🎵✨🌙🎧".to_owned(),
            artists: vec![ArtistRef { id: None, name: "Emoji Artist".to_owned() }],
            album: None,
            duration_secs: Some(100),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        },
    ];
    vm.set_page(
        route,
        LoadedPage::Album(AlbumPage {
            id: "unicode".to_owned(),
            title: "東京 · 서울 · 晴天 · مرحبا · 🎵".to_owned(),
            artists: vec![ArtistRef { id: None, name: "Various".to_owned() }],
            year: Some(2026),
            description: None,
            artwork: None,
            track_count: 5,
            duration_secs: 989,
            like: LikeState::Indifferent,
            in_library: false,
            tracks,
            continuation: None,
            play_count: None,
        }),
    );
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let names = labels(&nodes);
    assert!(names.iter().any(|label| label.contains("夜に駆ける")), "{names:?}");
    assert!(names.iter().any(|label| label.contains("봄날")), "{names:?}");
    assert!(names.iter().any(|label| label.contains("晴天")), "{names:?}");
    assert!(names.iter().any(|label| label.contains("مرحبا بالعالم")), "{names:?}");
    assert!(names.iter().any(|label| label.contains("🎵✨🌙🎧")), "{names:?}");
}

fn without_prefetch(actions: Vec<UiAction>) -> Vec<UiAction> {
    actions
        .into_iter()
        .filter(|action| {
            !matches!(action, UiAction::PrefetchVisible { .. } | UiAction::PrefetchRoute { .. })
        })
        .collect()
}

fn card_prefetch_routes(actions: &[UiAction]) -> Vec<Route> {
    actions
        .iter()
        .flat_map(|action| match action {
            UiAction::PrefetchVisible { routes } => routes.clone(),
            _ => Vec::new(),
        })
        .collect()
}

#[test]
fn visible_library_album_cards_prefetch_after_settle_and_fast_scroll_does_not_flood() {
    SCREEN_WIDTH.set(1000.0);
    SCREEN_HEIGHT.set(700.0);
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let items: Vec<MediaItem> = (0..80)
        .map(|index| MediaItem {
            id: format!("MPREb_grid_{index:02}"),
            title: format!("Grid Album {index:02}"),
            subtitle: "Album • Artist".to_owned(),
            kind: ItemKind::Album,
            artwork: None,
            duration_secs: None,
            video_id: None,
            browse_id: Some(format!("MPREb_grid_{index:02}")),
            playlist_id: None,
            explicit: false,
            play_count: None,
        })
        .collect();
    let route = Route::Library { section: LibrarySection::Albums };
    vm.navigate(route.clone());
    vm.set_page(
        route,
        LoadedPage::Library(LibraryPage {
            section: LibrarySection::Albums,
            items,
            tracks: Vec::new(),
            continuation: None,
        }),
    );
    let mut state = PagesState::new();
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(card_prefetch_routes(&actions).is_empty(), "no prefetch before settle");
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.15, vec![]);
    assert!(card_prefetch_routes(&actions).is_empty(), "still settling");
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.30, vec![]);
    let first = card_prefetch_routes(&actions);
    assert!(!first.is_empty(), "visible album cards are prefetched");
    assert!(first.len() < 40, "only on-screen cards: {:?}", first.len());
    assert!(
        first
            .iter()
            .all(|route| matches!(route, Route::Album { id } if id.starts_with("MPREb_grid_"))),
        "{first:?}"
    );
    assert!(
        first.iter().any(|route| matches!(route, Route::Album { id } if id == "MPREb_grid_00")),
        "top card is first: {first:?}"
    );
    assert!(
        !first.iter().any(|route| matches!(route, Route::Album { id } if id == "MPREb_grid_79")),
        "far offscreen cards are not queued: {first:?}"
    );
    let mut unique = first.clone();
    unique.sort_by_key(|route| format!("{route:?}"));
    unique.dedup();
    assert_eq!(unique.len(), first.len(), "no duplicate card routes");

    // Fast scrolling: cards that only flash through frames must not prefetch.
    let wheel = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -2500.0),
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    };
    let (_, actions) =
        frame(&ctx, &vm, &mut state, 0.4, vec![Event::PointerMoved(pos2(300.0, 300.0)), wheel]);
    assert!(card_prefetch_routes(&actions).is_empty());
    for step in 1..=6 {
        let (_, actions) = frame(&ctx, &vm, &mut state, 0.4 + 0.02 * step as f64, vec![]);
        assert!(
            card_prefetch_routes(&actions).is_empty(),
            "fast scroll frame {step} prefetched too early"
        );
    }
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.4 + 0.30, vec![]);
    let after_scroll = card_prefetch_routes(&actions);
    assert!(!after_scroll.is_empty(), "settled visible cards after scrolling prefetch");
    assert!(after_scroll.len() < 40, "bounded to the visible window: {:?}", after_scroll.len());
    assert!(
        !after_scroll
            .iter()
            .any(|route| matches!(route, Route::Album { id } if id == "MPREb_grid_00")),
        "scrolled-away top card is not prefetched again: {after_scroll:?}"
    );
}

#[test]
fn home_visible_album_and_playlist_cards_prefetch_but_artists_do_not() {
    SCREEN_WIDTH.set(1280.0);
    SCREEN_HEIGHT.set(1800.0);
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_home(&mut vm);
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let _ = frame(&ctx, &vm, &mut state, 0.15, vec![]);
    let (_, actions) = frame(&ctx, &vm, &mut state, 0.30, vec![]);
    let routes = card_prefetch_routes(&actions);
    assert!(!routes.is_empty(), "Home visible cards prefetch");
    assert!(
        routes.iter().all(|route| matches!(route, Route::Album { .. } | Route::Playlist { .. })),
        "only album/playlist pages: {routes:?}"
    );
}

#[test]
fn scrolling_and_hovering_do_not_leave_repaints_requested() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_home(&mut vm);
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let scroll = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -160.0),
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    };
    let _ =
        frame(&ctx, &vm, &mut state, 0.1, vec![Event::PointerMoved(pos2(350.0, 200.0)), scroll]);
    for step in 0..30 {
        let _ = frame(&ctx, &vm, &mut state, 0.2 + f64::from(step) * 0.016, vec![]);
    }
    let mut actions = Vec::new();
    let mut output = ctx.run_ui(screen_input(1.2, vec![]), |ui| {
        CentralPanel::default().show(ui, |ui| {
            actions = pages::render(ui, &vm, &mut state);
        });
    });
    let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    output.textures_delta.clear();
    assert!(actions.is_empty());
    assert!(
        delay > std::time::Duration::from_secs(1),
        "idle pages requested a repaint in {delay:?}: {:?}",
        ctx.repaint_causes()
    );
}

#[test]
fn player_bar_fits_at_640_pixels_without_losing_transport() {
    let ctx = test_ctx();
    let vm = demo_vm();
    let mut bar_state = PlayerBarState::default();
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640.0, 480.0))),
        time: Some(0.0),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        CentralPanel::default().show(ui, |ui| {
            let _ = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
        });
    });
    let nodes = extract_nodes(&output);
    output.textures_delta.clear();
    let names = labels(&nodes);
    for expected in [
        "Play",
        "Seek",
        "Shuffle",
        "Previous track",
        "Next track",
        "Repeat all",
        "Queue",
        "Lyrics",
        "Mute",
    ] {
        assert!(names.contains(&expected), "missing {expected:?} at 640: {names:?}");
    }
    assert!(!names.contains(&"Volume"), "volume rail should collapse below 720 px");
    for node in &nodes {
        assert!(
            node.rect.left() >= -1.0 && node.rect.right() <= 641.0,
            "node {:?} leaves the 640 px bar: {:?}",
            node.label,
            node.rect
        );
    }
}

#[test]
fn player_bar_long_metadata_elides_with_full_accessible_text_and_tooltip() {
    let ctx = test_ctx();
    ctx.all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    let mut vm = demo_vm();
    let long_title = "A Very Long Song Title That Cannot Possibly Fit In The Player Bar";
    let long_artist = "Lucas & Steve, LAWRENT & Izzy Bizu, Another Very Long Artist Name";
    let track = vm.player.state.track.as_mut().expect("demo track");
    track.title = long_title.to_owned();
    track.author = long_artist.to_owned();
    let mut bar_state = PlayerBarState::default();
    let mut run = |width: f32, time: f64, events: Vec<Event>| {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 480.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut output = ctx.run_ui(input, |ui| {
            CentralPanel::default().show(ui, |ui| {
                actions = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
            });
        });
        let nodes = extract_nodes(&output);
        let mut rows: Vec<(String, Rect)> = Vec::new();
        let mut jobs: Vec<String> = Vec::new();
        fn walk(shape: &egui::Shape, rows: &mut Vec<(String, Rect)>, jobs: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => {
                    jobs.push(text.galley.text().to_owned());
                    let shown = text.galley.rows.iter().map(|row| row.text()).collect::<String>();
                    rows.push((shown, Rect::from_min_size(text.pos, text.galley.size())));
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, rows, jobs);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut rows, &mut jobs);
        }
        output.textures_delta.clear();
        (nodes, rows, jobs, actions)
    };

    for width in [360.0_f32, 480.0, 640.0, 760.0, 1000.0, 1440.0] {
        let (nodes, rows, _, _) = run(width, 0.0, Vec::new());
        let song = nodes
            .iter()
            .find(|node| node.label.starts_with("About the playing song"))
            .unwrap_or_else(|| panic!("{width}: missing song button: {:?}", labels(&nodes)));
        assert!(song.label.contains(long_title), "{width}: {}", song.label);
        assert!(song.label.contains(long_artist), "{width}: {}", song.label);
        assert!(
            rows.iter()
                .any(|(text, _)| { text.starts_with("A Very Long") && text.ends_with('…') }),
            "{width}: title should elide: {:?}",
            rows.iter().map(|(text, _)| text).collect::<Vec<_>>()
        );
        assert!(
            rows.iter()
                .any(|(text, _)| { text.starts_with("Lucas & Steve") && text.ends_with('…') }),
            "{width}: artist should elide: {:?}",
            rows.iter().map(|(text, _)| text).collect::<Vec<_>>()
        );
        let play = nodes.iter().find(|node| node.label == "Play").expect("play button");
        assert!(
            song.rect.right() <= play.rect.left() + 0.5,
            "{width}: song overlaps transport: {:?} vs {:?}",
            song.rect,
            play.rect
        );
        for node in &nodes {
            assert!(
                node.rect.left() >= -1.0 && node.rect.right() <= width + 1.0,
                "{width}: node {:?} leaves the bar: {:?}",
                node.label,
                node.rect
            );
        }
        for (text, rect) in &rows {
            assert!(rect.right() <= width + 0.5, "{width}: text {text:?} overflows: {rect:?}");
        }
    }

    // Hovering the cut metadata shows the full title and artist.
    let (nodes, _, _, _) = run(640.0, 0.0, Vec::new());
    let at = nodes
        .iter()
        .find(|node| node.label.starts_with("About the playing song"))
        .expect("song button")
        .rect
        .center();
    let mut jobs = Vec::new();
    for step in 0..4 {
        let (_, _, seen, _) =
            run(640.0, 0.2 + f64::from(step) * 0.1, vec![Event::PointerMoved(at)]);
        jobs.extend(seen);
    }
    assert!(
        jobs.iter().any(|text| text.contains(long_title) && text.contains(long_artist)),
        "hover tooltip should show full title and artist: {jobs:?}"
    );
}

#[test]
fn queue_context_menu_moves_entries() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Queue;
    vm.navigate(route.clone());
    let page = block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Queue(page));
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (_, _) =
        click_label_contains(&ctx, &vm, &mut state, 0.1, "More options for Electric Horizons");
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.2, "Move up");
    assert_eq!(actions, vec![UiAction::QueueMove { from_index: 1, to_index: 0 }]);
}

fn queue_fixture(entries: usize, continuation: bool) -> (Route, LoadedPage) {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut page = block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).unwrap();
    let all = page.up_next.clone();
    page.up_next = (0..entries)
        .map(|index| {
            let mut entry = all[index % all.len()].clone();
            if index >= all.len() {
                entry.track.video_id = format!("extra_{index}");
                entry.track.title = format!("Extra {index}");
            }
            entry
        })
        .collect();
    page.continuation = continuation.then(|| PageToken::new("queue-more"));
    (Route::Queue, LoadedPage::Queue(page))
}

#[test]
fn queue_page_clear_button_and_load_more_footer() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let (route, page) = queue_fixture(2, true);
    vm.navigate(route.clone());
    vm.set_page(route.clone(), page);
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let names = labels(&nodes);
    assert!(names.contains(&"Clear queue"), "missing Clear queue: {names:?}");
    assert!(names.contains(&"Load more songs"), "missing Load more songs: {names:?}");
    assert!(!names.contains(&"Load more"), "old header Load more still present: {names:?}");
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.1, "Clear queue");
    assert_eq!(actions, vec![UiAction::ClearQueue]);

    let (_, first) = click_node(&ctx, &vm, &mut state, 0.5, "Load more songs");
    assert_eq!(first, vec![UiAction::LoadMore]);
    let (_, second) = click_node(&ctx, &vm, &mut state, 0.6, "Load more songs");
    assert!(second.is_empty(), "second click during loading emitted {second:?}");

    // Nothing more to load: no footer button, and no Clear queue when empty.
    let ctx2 = test_ctx();
    let mut vm2 = demo_vm();
    let (route, mut page) = queue_fixture(0, false);
    if let LoadedPage::Queue(queue) = &mut page {
        queue.continuation = None;
    }
    vm2.navigate(route.clone());
    vm2.set_page(route, page);
    let mut state2 = PagesState::new();
    let (nodes, _) = frame(&ctx2, &vm2, &mut state2, 0.0, vec![]);
    let names = labels(&nodes);
    assert!(!names.contains(&"Clear queue"), "Clear queue shown on empty queue: {names:?}");
    assert!(!names.contains(&"Load more songs"), "Load more shown without continuation: {names:?}");
}

#[test]
fn queue_load_more_fades_new_rows_and_stops_repainting() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let (route, page) = queue_fixture(2, true);
    vm.navigate(route.clone());
    vm.set_page(route.clone(), page);
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.1, "Load more songs");
    assert_eq!(actions, vec![UiAction::LoadMore]);
    assert!(state.queue_more.loading);

    let (_, loaded) = queue_fixture(4, true);
    vm.set_page(route.clone(), loaded);
    vm.apply_event(UiEvent::LoadMoreFinished { route, ok: true });
    for step in 0..24 {
        let _ = frame(&ctx, &vm, &mut state, 0.2 + f64::from(step) * 0.016, vec![]);
    }
    assert!(!state.queue_more.loading);
    assert!(state.queue_more.new_rows_from.is_none());
    assert!(state.queue_more.spinner_value < 0.01);

    let immediate = Arc::new(AtomicUsize::new(0));
    let delayed = Arc::new(AtomicUsize::new(0));
    let immediate_observer = immediate.clone();
    let delayed_observer = delayed.clone();
    ctx.set_repaint_observer(move |info| {
        if info.delay == Duration::ZERO {
            immediate_observer.fetch_add(1, Ordering::SeqCst);
        } else {
            delayed_observer.fetch_add(1, Ordering::SeqCst);
        }
    });
    for step in 0..6 {
        let _ = frame(&ctx, &vm, &mut state, 0.8 + f64::from(step) * 0.016, vec![]);
    }
    assert_eq!(immediate.swap(0, Ordering::SeqCst), 0, "queue kept requesting repaints");
    assert_eq!(delayed.swap(0, Ordering::SeqCst), 0, "queue kept requesting delayed repaints");
}

#[test]
fn queue_load_more_keeps_scroll_position() {
    let ctx = test_ctx();
    SCREEN_HEIGHT.with(|height| height.set(420.0));
    let mut vm = demo_vm();
    let (route, page) = queue_fixture(8, true);
    vm.navigate(route.clone());
    vm.set_page(route.clone(), page);
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let scroll = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -2000.0),
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    };
    let _ =
        frame(&ctx, &vm, &mut state, 0.1, vec![Event::PointerMoved(pos2(500.0, 250.0)), scroll]);
    for step in 0..30 {
        let _ = frame(&ctx, &vm, &mut state, 0.2 + f64::from(step) * 0.016, vec![]);
    }
    let before = state.queue_more.last_scroll_offset;
    assert!(before > 0.0, "queue did not scroll: {before}");
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.8, "Load more songs");
    assert_eq!(actions, vec![UiAction::LoadMore]);
    let (_, loaded) = queue_fixture(12, true);
    vm.set_page(route.clone(), loaded);
    vm.apply_event(UiEvent::LoadMoreFinished { route, ok: true });
    for step in 0..20 {
        let _ = frame(&ctx, &vm, &mut state, 0.9 + f64::from(step) * 0.016, vec![]);
    }
    let after = state.queue_more.last_scroll_offset;
    assert!((after - before).abs() < 0.5, "scroll jumped from {before} to {after}");
    SCREEN_HEIGHT.with(|height| height.set(700.0));
}

#[test]
fn queue_load_more_respects_reduced_motion() {
    let ctx = test_ctx();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let mut vm = demo_vm();
    let (route, page) = queue_fixture(2, true);
    vm.navigate(route.clone());
    vm.set_page(route, page);
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.1, "Load more songs");
    assert_eq!(actions, vec![UiAction::LoadMore]);
    let _ = frame(&ctx, &vm, &mut state, 0.2, vec![]);
    assert_eq!(state.queue_more.spinner_value, 1.0);
    let immediate = Arc::new(AtomicUsize::new(0));
    let count = immediate.clone();
    ctx.set_repaint_observer(move |info| {
        if info.delay == Duration::ZERO {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    for step in 0..6 {
        let _ = frame(&ctx, &vm, &mut state, 0.3 + f64::from(step) * 0.016, vec![]);
    }
    assert_eq!(immediate.swap(0, Ordering::SeqCst), 0, "reduced-motion spinner repainted");
}

#[test]
fn song_menu_order_play_next_and_not_interested() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_album(&mut vm);
    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.01, vec![]);
    let menu_left = nodes
        .iter()
        .find(|node| node.label == "Not interested")
        .expect("Not interested")
        .rect
        .left();
    let in_menu = |label: &str| {
        nodes.iter().find(|node| node.label == label && (node.rect.left() - menu_left).abs() < 2.0)
    };
    let like_label = if in_menu("Like").is_some() { "Like" } else { "Remove from liked songs" };
    for label in [
        "Play",
        "Play next",
        "Add to queue",
        "Add to playlist…",
        like_label,
        "Dislike",
        "Not interested",
    ] {
        assert!(in_menu(label).is_some(), "menu missing {label:?}: {:?}", labels(&nodes));
    }
    let top =
        |label: &str| in_menu(label).unwrap_or_else(|| panic!("{label} not in menu")).rect.top();
    let order = [
        "Play",
        "Play next",
        "Add to queue",
        "Add to playlist…",
        like_label,
        "Dislike",
        "Not interested",
    ];
    for pair in order.windows(2) {
        assert!(top(pair[0]) < top(pair[1]), "{} not above {}", pair[0], pair[1]);
    }
    assert!(
        (top("Play next") - top("Play")).abs() <= 40.0,
        "menu rows are not compact: {}",
        top("Play next") - top("Play")
    );
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.2, "Play next");
    assert_eq!(
        actions,
        vec![UiAction::PlayNext { video_id: "demo_track_01".into(), queue_index: None }]
    );
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.4, "Not interested");
    assert_eq!(
        actions,
        vec![UiAction::SetNotInterested {
            video_id: "demo_track_01".into(),
            on: true,
            queue_index: None
        }]
    );
}

#[test]
fn song_menu_playing_and_paused_current_song() {
    let ctx = test_ctx();
    for (state_kind, want_resume) in [(VideoState::Playing, false), (VideoState::Paused, true)] {
        let mut vm = demo_vm();
        load_album(&mut vm);
        let mut player = default_player_state();
        player.track.as_mut().unwrap().id = "demo_track_01".into();
        player.track_state = state_kind;
        vm.apply_event(UiEvent::PlayerState(Box::new(player)));
        let mut state = PagesState::new();
        state.force_menu_row = Some(0);
        let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
        let (nodes, _) = frame(&ctx, &vm, &mut state, 0.01, vec![]);
        let menu_left = nodes
            .iter()
            .find(|node| node.label == "Not interested")
            .expect("Not interested")
            .rect
            .left();
        let in_menu = |label: &str| {
            nodes
                .iter()
                .any(|node| node.label == label && (node.rect.left() - menu_left).abs() < 2.0)
        };
        assert!(!in_menu("Play"), "playing song menu has Play: {:?}", labels(&nodes));
        assert!(!in_menu("Play next"), "current song menu has Play next: {:?}", labels(&nodes));
        assert_eq!(in_menu("Resume"), want_resume, "{:?}", labels(&nodes));
        assert!(
            in_menu("Not interested"),
            "playing song menu lacks Not interested: {:?}",
            labels(&nodes)
        );
        if want_resume {
            let (_, actions) = click_node(&ctx, &vm, &mut state, 0.2, "Resume");
            assert_eq!(actions, vec![UiAction::Play]);
        }
    }
}

#[test]
fn queue_row_menu_play_next_and_not_interested_use_entry() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let (route, page) = queue_fixture(3, false);
    let entry_id = match &page {
        LoadedPage::Queue(queue) => queue.up_next[1].track.video_id.clone(),
        _ => unreachable!(),
    };
    vm.navigate(route.clone());
    vm.set_page(route, page);
    let mut state = PagesState::new();
    state.force_menu_row = Some(1);
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.1, "Play next");
    assert_eq!(
        actions,
        vec![UiAction::PlayNext { video_id: entry_id.clone(), queue_index: Some(1) }]
    );
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.3, "Not interested");
    assert_eq!(
        actions,
        vec![UiAction::SetNotInterested { video_id: entry_id, on: true, queue_index: Some(1) }]
    );
}

#[test]
fn queue_duplicate_song_entry_still_offers_play() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let (route, page) = queue_fixture(2, false);
    let mut player = default_player_state();
    player.track.as_mut().unwrap().id = "demo_track_01".into();
    player.track_state = VideoState::Playing;
    vm.apply_event(UiEvent::PlayerState(Box::new(player)));
    vm.navigate(route.clone());
    vm.set_page(route, page);
    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.01, vec![]);
    let names = labels(&nodes);
    assert!(names.contains(&"Play"), "duplicate queue entry should keep Play: {names:?}");
    assert!(names.contains(&"Play next"), "duplicate queue entry should keep Play next: {names:?}");
}

#[test]
fn menu_opens_upwards_and_fits_near_the_bottom() {
    let ctx = test_ctx();
    SCREEN_HEIGHT.with(|height| height.set(560.0));
    let mut vm = demo_vm();
    load_album(&mut vm);
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let kebab = nodes
        .iter()
        .filter(|node| node.label.starts_with("More options for "))
        .max_by(|a, b| a.rect.top().total_cmp(&b.rect.top()))
        .expect("kebab");
    let pos = kebab.rect.center();
    let _ =
        frame(&ctx, &vm, &mut state, 0.01, vec![Event::PointerMoved(pos), click_pos(pos, true)]);
    let _ = frame(&ctx, &vm, &mut state, 0.02, vec![click_pos(pos, false)]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.03, vec![]);
    let not_interested = nodes
        .iter()
        .find(|node| node.label == "Not interested")
        .unwrap_or_else(|| panic!("menu did not open: {:?}", labels(&nodes)));
    assert!(
        not_interested.rect.top() >= 0.0 && not_interested.rect.bottom() <= 560.0,
        "menu does not fit the minimum height: {:?}",
        not_interested.rect
    );
    assert!(
        not_interested.rect.top() < kebab.rect.top(),
        "menu should open upwards near the bottom: menu {:?}, anchor {:?}",
        not_interested.rect,
        kebab.rect
    );
    SCREEN_HEIGHT.with(|height| height.set(700.0));
}

#[test]
fn idle_home_page_requests_no_repaints_with_observer() {
    let ctx = test_ctx();
    let vm = idle_home_vm();
    let mut state = PagesState::new();
    // Let the one-time visible-card prefetch settle and send its action first.
    for step in 0..32 {
        let _ = frame(&ctx, &vm, &mut state, f64::from(step) * 0.016, vec![]);
    }
    let immediate = Arc::new(AtomicUsize::new(0));
    let delayed = Arc::new(AtomicUsize::new(0));
    let immediate_observer = immediate.clone();
    let delayed_observer = delayed.clone();
    ctx.set_repaint_observer(move |info| {
        if info.delay == Duration::ZERO {
            immediate_observer.fetch_add(1, Ordering::SeqCst);
        } else {
            delayed_observer.fetch_add(1, Ordering::SeqCst);
        }
    });
    for step in 0..6 {
        let _ = frame(&ctx, &vm, &mut state, 0.6 + f64::from(step) * 0.016, vec![]);
    }
    assert_eq!(immediate.swap(0, Ordering::SeqCst), 0, "idle home requested immediate repaints");
    assert_eq!(delayed.swap(0, Ordering::SeqCst), 0, "idle home requested delayed repaints");
}

fn idle_home_vm() -> ViewModel {
    let mut vm = demo_vm();
    load_home(&mut vm);
    vm
}

#[test]
fn search_all_renders_songs_as_compact_rows_and_other_kinds_as_cards() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Search { query: "mixed".to_owned(), filter: SearchFilter::All };
    vm.navigate(route.clone());
    use ytm_api::{MediaItem, SearchPage, Shelf};
    let song = MediaItem {
        id: "song1".to_owned(),
        title: "Compact Song".to_owned(),
        subtitle: "Artist One".to_owned(),
        kind: ItemKind::Song,
        artwork: None,
        duration_secs: Some(200),
        video_id: Some("song1".to_owned()),
        browse_id: None,
        playlist_id: None,
        explicit: false,
        play_count: Some(ytm_api::PlayCount::new("2.6B plays", Some(2_600_000_000))),
    };
    let album = MediaItem {
        id: "MPREb_1".to_owned(),
        title: "Card Album".to_owned(),
        subtitle: "Album • Artist One".to_owned(),
        kind: ItemKind::Album,
        artwork: None,
        duration_secs: None,
        video_id: None,
        browse_id: Some("MPREb_1".to_owned()),
        playlist_id: None,
        explicit: false,
        play_count: None,
    };
    let playlist = MediaItem {
        id: "PL1".to_owned(),
        title: "Card Playlist".to_owned(),
        subtitle: "Playlist • YouTube Music • 2 songs".to_owned(),
        kind: ItemKind::Playlist,
        artwork: None,
        duration_secs: None,
        video_id: None,
        browse_id: None,
        playlist_id: Some("PL1".to_owned()),
        explicit: false,
        play_count: None,
    };
    vm.set_page(
        route,
        LoadedPage::Search(SearchPage {
            query: "mixed".to_owned(),
            filter: SearchFilter::All,
            shelves: vec![Shelf {
                title: "Top results".to_owned(),
                subtitle: None,
                items: vec![song, album, playlist],
                continuation: None,
            }],
            continuation: None,
        }),
    );
    let mut state = PagesState::new();
    state.search.input = "mixed".to_owned();
    state.search.last_route_query = "mixed".to_owned();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let names = labels(&nodes);
    // Song row is a compact track button with duration in its accessible name.
    assert!(
        names.iter().any(|name| {
            name.contains("Compact Song") && name.contains("2.6B plays") && name.contains("3:20")
        }),
        "song should be a compact track row with play count and duration: {names:?}"
    );
    // Album and playlist remain cards with their subtitles.
    assert!(names.iter().any(|name| name.contains("Card Album")), "{names:?}");
    assert!(names.iter().any(|name| name.contains("Card Playlist")), "{names:?}");
    // Only one search field exists on the page (the duplicate top-bar field is
    // hidden by the shell on this route; the page field remains).
    let search_fields = names.iter().filter(|name| name.contains("Search YouTube Music")).count();
    assert_eq!(search_fields, 1, "expected one search field: {names:?}");
}

#[test]
fn explore_page_navigates_to_details_and_renders_fixture_shelves() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Explore;
    vm.navigate(route.clone());
    let page = block_on(api.explore(&cancel)).unwrap();
    vm.set_page(route, LoadedPage::Explore(page));
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let names = labels(&nodes);
    assert!(names.contains(&"Explore"), "{names:?}");
    assert!(names.contains(&"New releases"), "{names:?}");
    assert!(names.contains(&"Charts"), "{names:?}");
    assert!(names.iter().any(|name| name.contains("New albums & singles")), "{names:?}");
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.1, "New releases");
    assert!(
        matches!(actions.as_slice(), [UiAction::Navigate(Route::ExploreDetail { browse_id, title, .. })]
            if browse_id == "FEmusic_new_releases" && title == "New releases"),
        "{actions:?}"
    );
    // Detail page shows its shelves.
    let detail = Route::ExploreDetail {
        browse_id: "FEmusic_new_releases".to_owned(),
        params: None,
        title: "New releases".to_owned(),
    };
    vm.navigate(detail.clone());
    let page = block_on(api.explore_detail("FEmusic_new_releases", None, &cancel)).unwrap();
    vm.set_page(detail, LoadedPage::Explore(page));
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.2, vec![]);
    let names = labels(&nodes);
    assert!(names.iter().any(|name| name.contains("Albums & singles")), "{names:?}");
    assert!(names.iter().any(|name| name.contains("Music videos")), "{names:?}");
}

fn card_action_for_key(key: Key) -> Option<UiAction> {
    use crate::widgets::card::{CardOptions, show_card};
    use ytm_api::{Artwork, ItemKind, MediaItem};
    let ctx = test_ctx();
    let tokens = ThemeTokens::dark();
    let item = MediaItem {
        id: "MPREb_kbd".to_owned(),
        title: "Keyboard Album".to_owned(),
        subtitle: "Album • Artist".to_owned(),
        kind: ItemKind::Album,
        artwork: Some(Artwork::generated(7, 128)),
        duration_secs: None,
        video_id: None,
        browse_id: Some("MPREb_kbd".to_owned()),
        playlist_id: None,
        explicit: false,
        play_count: None,
    };
    let mut store = crate::images::ArtworkStore::default();
    let mut actions = Vec::new();
    let mut run = |time: f64, events: Vec<Event>| -> Vec<UiAction> {
        let mut out_actions = Vec::new();
        let mut output = ctx.run_ui(screen_input(time, events), |ui| {
            CentralPanel::default().show(ui, |ui| {
                let response = show_card(
                    ui,
                    &tokens,
                    &mut store,
                    &item,
                    CardOptions {
                        width: 140.0,
                        show_subtitle: true,
                        is_current: false,
                        quick: None,
                    },
                );
                out_actions = response.action.into_iter().collect();
            });
        });
        output.textures_delta.clear();
        out_actions
    };
    let _ = run(0.0, vec![]);
    let _ = run(0.1, vec![key_event(Key::Tab, Modifiers::NONE)]);
    actions.extend(run(0.2, vec![key_event(key, Modifiers::NONE)]));
    assert!(ctx.memory(|memory| memory.focused().is_some()), "card should take keyboard focus");
    actions.into_iter().next()
}

#[test]
fn cards_activate_with_enter_and_space() {
    for key in [Key::Enter, Key::Space] {
        let action = card_action_for_key(key);
        assert!(
            matches!(action, Some(UiAction::Navigate(Route::Album { ref id })) if id == "MPREb_kbd"),
            "{key:?} should activate card, got {action:?}"
        );
    }
}

#[test]
fn all_pages_expose_named_interactive_nodes() {
    use egui::accesskit::Role;
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut pages: Vec<(Route, LoadedPage)> = vec![
        (Route::Home, LoadedPage::Home(block_on(api.home(None, &cancel)).unwrap())),
        (Route::Explore, LoadedPage::Explore(block_on(api.explore(&cancel)).unwrap())),
        (
            Route::ExploreDetail {
                browse_id: "FEmusic_new_releases".to_owned(),
                params: None,
                title: "New releases".to_owned(),
            },
            LoadedPage::Explore(
                block_on(api.explore_detail("FEmusic_new_releases", None, &cancel)).unwrap(),
            ),
        ),
        (
            Route::Artist { id: "UCdemo_01".to_owned() },
            LoadedPage::Artist(block_on(api.artist("UCdemo_01", &cancel)).unwrap()),
        ),
        (
            Route::Album { id: "MPREb_demo_01".to_owned() },
            LoadedPage::Album(block_on(api.album("MPREb_demo_01", &cancel)).unwrap()),
        ),
        (
            Route::Playlist { id: "PLdemo_roadtrip".to_owned() },
            LoadedPage::Playlist(block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).unwrap()),
        ),
        (
            Route::Search { query: "silver".to_owned(), filter: SearchFilter::All },
            LoadedPage::Search(
                block_on(api.search("silver", SearchFilter::All, None, &cancel)).unwrap(),
            ),
        ),
        (
            Route::Library { section: LibrarySection::Songs },
            LoadedPage::Library(
                block_on(api.library(LibrarySection::Songs, None, &cancel)).unwrap(),
            ),
        ),
        (Route::History, LoadedPage::History(block_on(api.history(None, &cancel)).unwrap())),
        (
            Route::Queue,
            LoadedPage::Queue(
                block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).unwrap(),
            ),
        ),
        (
            Route::Lyrics { video_id: "demo_track_02".to_owned() },
            LoadedPage::Lyrics(block_on(api.lyrics_link("demo_track_02", &cancel)).unwrap()),
        ),
    ];
    let ctx = test_ctx();
    for (route, page) in pages.drain(..) {
        let mut vm = demo_vm();
        vm.navigate(route.clone());
        vm.set_page(route.clone(), page);
        let mut state = PagesState::new();
        if let Route::Search { query, .. } = &route {
            state.search.input = query.clone();
            state.search.last_route_query = query.clone();
        }
        let mut output = ctx.run_ui(screen_input(0.0, vec![]), |ui| {
            CentralPanel::default().show(ui, |ui| {
                let _ = pages::render(ui, &vm, &mut state);
            });
        });
        output.textures_delta.clear();
        let update = output.platform_output.accesskit_update.as_ref().expect("accesskit update");
        for (_, node) in &update.nodes {
            let role = node.role();
            if matches!(
                role,
                Role::Button
                    | Role::CheckBox
                    | Role::Slider
                    | Role::TextInput
                    | Role::SearchInput
                    | Role::Link
                    | Role::MenuItem
                    | Role::ComboBox
                    | Role::Tab
            ) {
                let name = node.label().or_else(|| node.value());
                assert!(
                    name.is_some_and(|name| !name.trim().is_empty()),
                    "unnamed interactive {role:?} on {}: {node:?}",
                    route.title()
                );
            }
        }
    }
}

#[test]
fn explore_tab_order_starts_with_its_navigation_links() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Explore;
    vm.navigate(route.clone());
    vm.set_page(route, LoadedPage::Explore(block_on(api.explore(&cancel)).unwrap()));
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (_, actions) =
        frame(&ctx, &vm, &mut state, 0.1, vec![key_event(Key::Tab, Modifiers::NONE)]);
    assert!(actions.is_empty());
    let (_, actions) =
        frame(&ctx, &vm, &mut state, 0.2, vec![key_event(Key::Enter, Modifiers::NONE)]);
    assert!(
        matches!(actions.as_slice(), [UiAction::Navigate(Route::ExploreDetail { browse_id, .. })]
            if browse_id == "FEmusic_new_releases"),
        "first Tab+Enter should open New releases, got {actions:?}"
    );
}

fn sample_routes() -> Vec<Route> {
    vec![
        Route::Home,
        Route::Explore,
        Route::ExploreDetail {
            browse_id: "FEmusic_new_releases".to_owned(),
            params: None,
            title: "New releases".to_owned(),
        },
        Route::Search { query: "silver".to_owned(), filter: SearchFilter::All },
        Route::Artist { id: "UCdemo_01".to_owned() },
        Route::Album { id: "MPREb_demo_01".to_owned() },
        Route::Playlist { id: "PLdemo_roadtrip".to_owned() },
        Route::Library { section: LibrarySection::Songs },
        Route::Library { section: LibrarySection::Albums },
        Route::History,
        Route::Queue,
        Route::Lyrics { video_id: "demo_track_02".to_owned() },
    ]
}

fn empty_page_for(
    route: &Route,
    api: &DemoApi,
    cancel: &Cancellation,
) -> (LoadedPage, &'static str) {
    match route {
        Route::Home => (
            LoadedPage::Home(HomePage { shelves: Vec::new(), continuation: None }),
            "Nothing to show yet",
        ),
        Route::Explore => {
            let mut page = block_on(api.explore(cancel)).unwrap();
            page.navigation.clear();
            page.categories.clear();
            page.shelves.clear();
            (LoadedPage::Explore(page), "Nothing to explore yet")
        }
        Route::ExploreDetail { browse_id, .. } => {
            let mut page = block_on(api.explore_detail(browse_id, None, cancel)).unwrap();
            page.navigation.clear();
            page.categories.clear();
            page.shelves.clear();
            (LoadedPage::Explore(page), "Nothing to explore yet")
        }
        Route::Search { query, filter } => (
            LoadedPage::Search(ytm_api::SearchPage {
                query: query.clone(),
                filter: *filter,
                shelves: Vec::new(),
                continuation: None,
            }),
            "No results for",
        ),
        Route::Artist { id } => {
            let mut page = block_on(api.artist(id, cancel)).unwrap();
            page.top_tracks.clear();
            page.albums.clear();
            page.singles.clear();
            page.related.clear();
            (LoadedPage::Artist(page), "No music yet")
        }
        Route::Album { id } => {
            let mut page = block_on(api.album(id, cancel)).unwrap();
            page.tracks.clear();
            page.track_count = 0;
            (LoadedPage::Album(page), "No tracks on this album")
        }
        Route::Playlist { id } => {
            let mut page = block_on(api.playlist(id, None, cancel)).unwrap();
            page.tracks.clear();
            page.track_count = 0;
            (LoadedPage::Playlist(page), "No tracks in this playlist")
        }
        Route::Library { section }
            if matches!(section, LibrarySection::Songs | LibrarySection::Uploads) =>
        {
            (
                LoadedPage::Library(ytm_api::LibraryPage {
                    section: *section,
                    items: Vec::new(),
                    tracks: Vec::new(),
                    continuation: None,
                }),
                if matches!(section, LibrarySection::Uploads) {
                    "No uploads yet"
                } else {
                    "No liked songs yet"
                },
            )
        }
        Route::Library { section } => (
            LoadedPage::Library(ytm_api::LibraryPage {
                section: *section,
                items: Vec::new(),
                tracks: Vec::new(),
                continuation: None,
            }),
            match section {
                LibrarySection::Albums => "No saved albums",
                LibrarySection::Artists => "No subscribed artists",
                LibrarySection::Playlists => "No saved playlists",
                _ => "No podcasts yet",
            },
        ),
        Route::History => (
            LoadedPage::History(ytm_api::HistoryPage { groups: Vec::new(), continuation: None }),
            "No listening history yet",
        ),
        Route::Queue => (
            LoadedPage::Queue(ytm_api::QueuePage {
                own_uploads: Vec::new(),
                episodes: Vec::new(),
                current: None,
                up_next: Vec::new(),
                continuation: None,
                album_versions: Vec::new(),
                recommendations: Vec::new(),
            }),
            "Queue is empty",
        ),
        Route::Lyrics { .. } => (LoadedPage::Lyrics(None), "No lyrics available"),
        _ => (
            LoadedPage::Home(HomePage { shelves: Vec::new(), continuation: None }),
            "Nothing to show yet",
        ),
    }
}

#[test]
fn every_page_renders_loading_error_offline_and_empty_states() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    // egui's animations assume a clock that only moves forward.
    for (index, route) in sample_routes().into_iter().enumerate() {
        let start = index as f64 * 10.0;
        // Loading skeleton.
        let mut vm = demo_vm();
        vm.navigate(route.clone());
        let mut state = PagesState::new();
        let (_, actions) = frame(&ctx, &vm, &mut state, start + 0.0, vec![]);
        assert!(actions.is_empty(), "loading {route:?} emitted {actions:?}");

        // Error.
        let mut vm = demo_vm();
        vm.navigate(route.clone());
        vm.set_error(route.clone(), ApiError::Network("test interruption".to_owned()));
        let mut state = PagesState::new();
        let (nodes, _) = frame(&ctx, &vm, &mut state, start + 1.0, vec![]);
        let names = labels(&nodes);
        assert!(names.iter().any(|name| name.contains("Try again")), "error {route:?}: {names:?}");
        assert!(names.contains(&"Can't connect"), "error {route:?}: {names:?}");

        // Offline.
        let mut vm = demo_vm();
        vm.navigate(route.clone());
        vm.set_error(route.clone(), ApiError::Offline);
        let mut state = PagesState::new();
        let (nodes, _) = frame(&ctx, &vm, &mut state, start + 2.0, vec![]);
        let names = labels(&nodes);
        assert!(
            names.iter().any(|name| name.contains("Try again")),
            "offline {route:?}: {names:?}"
        );
        assert!(names.contains(&"You're offline"), "offline {route:?}: {names:?}");

        // Empty.
        let (page, expected) = empty_page_for(&route, &api, &cancel);
        let mut vm = demo_vm();
        vm.navigate(route.clone());
        vm.set_page(route.clone(), page);
        let mut state = PagesState::new();
        let (nodes, _) = frame(&ctx, &vm, &mut state, start + 3.0, vec![]);
        let names = labels(&nodes);
        assert!(
            names.iter().any(|name| name.contains(expected)),
            "empty {route:?} missing {expected:?}: {names:?}"
        );
    }
}

#[test]
fn signed_out_and_expired_pages_show_the_right_state() {
    let ctx = test_ctx();
    let cancel = Cancellation::new();
    let api = DemoApi::new();
    for (account, expected) in [
        (AccountState::SignedOut, "Sign in to YouTube Music"),
        (AccountState::Expired, "Your sign-in expired"),
    ] {
        for route in [
            Route::Library { section: LibrarySection::Songs },
            Route::Library { section: LibrarySection::Albums },
            Route::History,
        ] {
            let mut vm = demo_vm();
            vm.apply_event(UiEvent::Account(account.clone()));
            vm.navigate(route.clone());
            let (page, _) = empty_page_for(&route, &api, &cancel);
            vm.set_page(route.clone(), page);
            let mut state = PagesState::new();
            let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
            let names = labels(&nodes);
            assert!(names.contains(&expected), "{route:?} {account:?}: {names:?}");
            assert!(names.contains(&"Sign in"), "{route:?}: {names:?}");
        }
    }
    // Public content remains readable while signed out, but writes are disabled.
    let mut vm = demo_vm();
    load_playlist(&mut vm);
    vm.apply_event(UiEvent::Account(AccountState::SignedOut));
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 1.0, vec![]);
    assert!(labels(&nodes).contains(&"Play"));
    let save = nodes.iter().find(|n| n.label == "Saved").expect("saved button");
    assert!(save.disabled, "Save must be disabled while signed out");
}

#[test]
fn account_status_blocks_writes_with_disabled_buttons_and_reasons() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_playlist(&mut vm);
    vm.apply_event(UiEvent::AccountStatus {
        checking: true,
        unconfirmed: false,
        context_invalid: false,
    });
    let mut state = PagesState::new();
    let (nodes, actions, _) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(
        actions.iter().all(|action| matches!(action, UiAction::LoadMore)),
        "blocked playlist emitted a write action: {actions:?}"
    );
    for label in ["Saved", "Remove playlist like", "Delete playlist"] {
        let node = nodes.iter().find(|n| n.label == label).unwrap_or_else(|| panic!("{label}"));
        assert!(node.disabled, "{label} should be disabled: {nodes:?}");
    }
    let play = nodes.iter().find(|n| n.label == "Play").expect("Play");
    assert!(!play.disabled, "Playback stays available while account is checked");
    let save = nodes.iter().find(|n| n.label == "Saved").unwrap();
    assert!(
        save.description.as_deref().is_some_and(
            |d| d.contains("Your account is still being checked. Try again in a moment.")
        ),
        "disabled Save should carry the reason: {:?}",
        save.description
    );
    let pos = save.rect.center();
    let _ = frame_with_texts(&ctx, &vm, &mut state, 0.1, vec![Event::PointerMoved(pos)]);
    let mut texts = Vec::new();
    for (index, step) in (2..=10).enumerate() {
        let (_, _, frame_texts) =
            frame_with_texts(&ctx, &vm, &mut state, 0.1 + step as f64 * 0.1, vec![]);
        texts.extend(frame_texts);
        let _ = index;
    }
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Your account is still being checked. Try again in a moment.")),
        "disabled Save should explain why on hover: {texts:?}"
    );
    let _ = click_node(&ctx, &vm, &mut state, 1.2, "Saved");
    let (_, actions) = click_node(&ctx, &vm, &mut state, 1.5, "Delete playlist");
    assert!(actions.is_empty(), "disabled Delete playlist emitted {actions:?}");

    vm.apply_event(UiEvent::AccountStatus {
        checking: false,
        unconfirmed: true,
        context_invalid: false,
    });
    let mut state = PagesState::new();
    let (nodes, _, _) = frame_with_texts(&ctx, &vm, &mut state, 2.0, vec![]);
    let save = nodes.iter().find(|n| n.label == "Saved").unwrap();
    assert!(save.disabled);
    assert!(
        save.description.as_deref().is_some_and(
            |d| d.contains("Signed in, but the account could not be confirmed yet. Try again.")
        ),
        "{:?}",
        save.description
    );

    // Track row like and playlist edit menu entries are disabled too.
    let mut vm = demo_vm();
    load_album(&mut vm);
    vm.apply_event(UiEvent::AccountStatus {
        checking: false,
        unconfirmed: true,
        context_invalid: false,
    });
    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 3.0, vec![]);
    let like = nodes
        .iter()
        .find(|n| n.label == "Like track" || n.label == "Remove from liked songs")
        .expect("track like button");
    assert!(like.disabled, "track like should be disabled");
    for label in ["Add to playlist…", "Like", "Remove from liked songs"] {
        if let Some(node) = nodes.iter().find(|n| n.label == label) {
            assert!(node.disabled, "{label} menu entry should be disabled: {nodes:?}");
        }
    }

    // Add-to-playlist dialog disables create while writes are blocked.
    state.force_menu_row = None;
    state.add_to_playlist.open(PlaylistDialogTarget {
        video_id: "v1".to_owned(),
        title: "Song".to_owned(),
        artist: "Artist".to_owned(),
    });
    state.add_to_playlist.new_name = "Blocked Mix".to_owned();
    let _ = frame_with_texts(&ctx, &vm, &mut state, 4.0, vec![]);
    let (nodes, _actions, texts) = frame_with_texts(&ctx, &vm, &mut state, 4.05, vec![]);
    assert!(texts.iter().any(|t| t.contains("Likes and playlist changes are off:")), "{texts:?}");
    let create = nodes.iter().find(|n| n.label == "Create & add").expect("create");
    assert!(create.disabled);
    let _ = click_node(&ctx, &vm, &mut state, 4.2, "Create & add");
    let (_, actions) = frame(&ctx, &vm, &mut state, 4.4, vec![]);
    assert!(actions.is_empty(), "blocked create emitted {actions:?}");
}

#[test]
fn lyrics_manual_scroll_pauses_follow_and_button_resumes() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let video_id = "demo_track_02";
    let route = Route::Lyrics { video_id: video_id.to_owned() };
    let mut vm = demo_vm();
    vm.navigate(route.clone());
    let link = block_on(api.lyrics_link(video_id, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Lyrics(link));
    let mut state = PagesState::new();
    let lines: Vec<LyricLine> = (0..80)
        .map(|index| LyricLine {
            text: format!("line {index:02} with some words"),
            start_ms: index as u64 * 1000,
            end_ms: (index as u64 + 1) * 1000,
        })
        .collect();
    state.set_lyrics(
        video_id,
        ytm_lyrics::Lyrics::Timed(TimedLyrics {
            video_id: video_id.to_owned(),
            source: None,
            lines,
        }),
    );
    vm.player.state.video_progress = 5.0;
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(state.lyrics_follow);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.1, vec![]);
    assert!(!labels(&nodes).contains(&"Follow lyrics"));
    // Manual wheel scroll pauses automatic following.
    let scroll = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, 300.0),
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    };
    let _ =
        frame(&ctx, &vm, &mut state, 0.2, vec![Event::PointerMoved(pos2(500.0, 350.0)), scroll]);
    assert!(!state.lyrics_follow, "manual scroll should pause auto-follow");
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.3, vec![]);
    let names = labels(&nodes);
    assert!(names.contains(&"Follow lyrics"), "{names:?}");
    assert!(names.contains(&"Auto-scroll paused"), "{names:?}");
    // Playback advances but stay paused.
    vm.player.state.video_progress = 70.0;
    let _ = frame(&ctx, &vm, &mut state, 0.4, vec![]);
    assert!(!state.lyrics_follow);
    // Click Follow lyrics to resume.
    let _ = click_node(&ctx, &vm, &mut state, 0.5, "Follow lyrics");
    let _ = frame(&ctx, &vm, &mut state, 0.6, vec![]);
    assert!(state.lyrics_follow);
}

#[test]
fn lyrics_missing_empty_and_long_rtl_states_render() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let video_id = "demo_track_02";
    let route = Route::Lyrics { video_id: video_id.to_owned() };
    let mut vm = demo_vm();
    vm.navigate(route.clone());
    vm.set_page(route.clone(), LoadedPage::Lyrics(None));
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(labels(&nodes).contains(&"No lyrics available"));
    // Timed document with long lines and RTL text wraps within the viewport.
    let link = block_on(api.lyrics_link(video_id, &cancel)).unwrap();
    vm.set_page(route, LoadedPage::Lyrics(link));
    let mut line_texts = vec![
        "This is a deliberately very long lyric line that must wrap across several visual lines without clipping at the right edge of the window".to_owned(),
        "שלום עולם זהו שיר ארוך מאוד עם מילים בעברית שמתפרשות על כמה שורות במסך הצר".to_owned(),
        "مرحبا بالعالم هذه كلمات أغنية طويلة جداً يجب أن تلتف على عدة أسطر داخل العمود".to_owned(),
    ];
    let lines = line_texts
        .drain(..)
        .enumerate()
        .map(|(index, text)| LyricLine {
            text,
            start_ms: index as u64 * 1000,
            end_ms: (index as u64 + 1) * 1000,
        })
        .collect();
    state.set_lyrics(
        video_id,
        ytm_lyrics::Lyrics::Timed(TimedLyrics {
            video_id: video_id.to_owned(),
            source: None,
            lines,
        }),
    );
    vm.player.state.video_progress = 0.0;
    let (_, _, _) = frame_with_texts(&ctx, &vm, &mut state, 1.0, vec![]);
    // All rendered text stays inside the 1000 px test viewport.
    let mut output = ctx.run_ui(screen_input(1.1, vec![]), |ui| {
        CentralPanel::default().show(ui, |ui| {
            let _ = pages::render(ui, &vm, &mut state);
        });
    });
    fn check(shape: &egui::Shape, out_of_bounds: &mut bool) {
        match shape {
            egui::Shape::Text(text) => {
                let rect = text.galley.rect.translate(text.pos.to_vec2());
                if rect.left() < -1.0 || rect.right() > 1001.0 {
                    *out_of_bounds = true;
                }
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    check(shape, out_of_bounds);
                }
            }
            _ => {}
        }
    }
    let mut out_of_bounds = false;
    for clipped in &output.shapes {
        check(&clipped.shape, &mut out_of_bounds);
    }
    output.textures_delta.clear();
    assert!(!out_of_bounds, "long/RTL lyrics overflowed the viewport");
}

fn album_with_first_track_like(like: LikeState) -> ViewModel {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut vm = demo_vm();
    let route = Route::Album { id: "MPREb_demo_01".to_owned() };
    vm.navigate(route.clone());
    let mut album = block_on(api.album("MPREb_demo_01", &cancel)).unwrap();
    album.tracks.truncate(1);
    album.tracks[0].like = like;
    vm.set_page(route, LoadedPage::Album(album));
    vm
}

#[test]
fn context_menu_removes_dislike_and_switches_directly() {
    let ctx = test_ctx();
    let cases = [
        (LikeState::Disliked, "Remove dislike", LikeState::Indifferent),
        (LikeState::Disliked, "Like", LikeState::Liked),
        (LikeState::Liked, "Remove from liked songs", LikeState::Indifferent),
        (LikeState::Liked, "Dislike", LikeState::Disliked),
        (LikeState::Indifferent, "Like", LikeState::Liked),
        (LikeState::Indifferent, "Dislike", LikeState::Disliked),
    ];
    let mut time = 0.0;
    for (start, click, want) in cases {
        time += 2.0;
        let vm = album_with_first_track_like(start);
        let mut state = PagesState::new();
        state.force_menu_row = Some(0);
        let _ = frame(&ctx, &vm, &mut state, time, vec![]);
        let (nodes, _) = frame(&ctx, &vm, &mut state, time + 0.01, vec![]);
        let names = labels(&nodes);
        if start == LikeState::Disliked {
            assert!(
                names.contains(&"Remove dislike"),
                "disliked menu must offer removal: {names:?}"
            );
            assert!(
                !names.contains(&"Dislike"),
                "disliked menu must not offer Dislike again: {names:?}"
            );
        } else {
            assert!(names.contains(&"Dislike"), "menu missing Dislike for {start:?}: {names:?}");
            assert!(!names.contains(&"Remove dislike"), "unexpected Remove dislike for {start:?}");
        }
        let (_, actions) = click_node(&ctx, &vm, &mut state, time + 0.1, click);
        assert!(
            matches!(
                actions.as_slice(),
                [UiAction::SetLike { target: LikeTarget::Track { video_id }, state }]
                    if video_id == "demo_track_01" && *state == want
            ),
            "{start:?} + {click:?}: expected {want:?}, got {actions:?}"
        );
    }
}

#[test]
fn player_bar_row_and_queue_agree_on_disliked_track() {
    let ctx = test_ctx();
    // Player bar: a disliked track is not liked; clicking Like switches directly.
    let mut vm = demo_vm();
    vm.player.state.track.as_mut().expect("demo track").like_status = LikeStatus::Dislike;
    let mut bar_state = PlayerBarState::default();
    let mut actions = Vec::new();
    let mut output = ctx.run_ui(screen_input(0.0, vec![]), |ui| {
        CentralPanel::default().show(ui, |ui| {
            actions = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
        });
    });
    let nodes = extract_nodes(&output);
    output.textures_delta.clear();
    let names = labels(&nodes);
    assert!(names.contains(&"Like current track"), "{names:?}");
    assert!(!names.contains(&"Remove from liked songs"), "{names:?}");
    assert!(!names.contains(&"Remove dislike"), "player bar has no dislike control: {names:?}");
    let pos = nodes.iter().find(|n| n.label == "Like current track").unwrap().rect.center();
    let mut output = ctx.run_ui(
        screen_input(0.01, vec![Event::PointerMoved(pos), click_pos(pos, true)]),
        |ui| {
            CentralPanel::default().show(ui, |ui| {
                let _ = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
            });
        },
    );
    output.textures_delta.clear();
    let mut output = ctx.run_ui(screen_input(0.02, vec![click_pos(pos, false)]), |ui| {
        CentralPanel::default().show(ui, |ui| {
            actions = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
        });
    });
    output.textures_delta.clear();
    assert!(
        matches!(actions.as_slice(), [UiAction::SetLike { target: LikeTarget::Track { video_id }, state: LikeState::Liked }] if video_id == "demo_track_02"),
        "{actions:?}"
    );

    // Row and queue row: same not-liked control, direct switch to Like, menu removes dislike.
    let route = Route::Queue;
    let mut vm = album_with_first_track_like(LikeState::Disliked);
    let album = match &vm.content {
        ContentState::Album { load: LoadState::Ready(album), .. } => album.clone(),
        other => panic!("album not ready: {other:?}"),
    };
    vm.navigate(route.clone());
    vm.set_page(
        route,
        LoadedPage::Queue(ytm_api::QueuePage {
            current: None,
            up_next: vec![ytm_api::QueueEntry {
                track: album.tracks[0].clone(),
                selected: false,
                source: None,
            }],
            continuation: None,
            album_versions: Vec::new(),
            own_uploads: Vec::new(),
            episodes: Vec::new(),
            recommendations: Vec::new(),
        }),
    );
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 1.0, vec![]);
    let names = labels(&nodes);
    assert!(names.contains(&"Like track"), "{names:?}");
    assert!(!names.contains(&"Remove from liked songs"), "{names:?}");
    let (_, actions) = click_node(&ctx, &vm, &mut state, 1.1, "Like track");
    assert!(
        matches!(actions.as_slice(), [UiAction::SetLike { target: LikeTarget::Track { video_id }, state: LikeState::Liked }] if video_id == "demo_track_01"),
        "{actions:?}"
    );
    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let _ = frame(&ctx, &vm, &mut state, 2.0, vec![]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 2.01, vec![]);
    assert!(labels(&nodes).contains(&"Remove dislike"), "{:?}", labels(&nodes));
    let (_, actions) = click_node(&ctx, &vm, &mut state, 2.1, "Remove dislike");
    assert!(
        matches!(actions.as_slice(), [UiAction::SetLike { target: LikeTarget::Track { video_id }, state: LikeState::Indifferent }] if video_id == "demo_track_01"),
        "{actions:?}"
    );
}

#[test]
fn unknown_rating_does_not_claim_like_or_dislike_state() {
    let ctx = test_ctx();
    let vm = album_with_first_track_like(LikeState::Unknown);
    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.01, vec![]);
    let names = labels(&nodes);
    assert!(names.contains(&"Like"), "unknown menu should offer Like: {names:?}");
    assert!(names.contains(&"Dislike"), "unknown menu should offer Dislike: {names:?}");
    assert!(!names.contains(&"Remove from liked songs"), "{names:?}");
    assert!(!names.contains(&"Remove dislike"), "{names:?}");
    let like =
        nodes.iter().find(|n| n.label == "Like track").expect("row like button for unknown rating");
    assert!(!like.disabled);
    assert!(!names.contains(&"Remove from liked songs"));
}

/// Frames egui asks for over 60 simulated seconds of the player bar.
fn player_bar_frames(state: VideoState, minimized: bool, hover: Option<&str>) -> usize {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    vm.player.state.track_state = state;
    let mut bar_state = PlayerBarState::default();
    let input = |time: f64, events: Vec<Event>| {
        let mut input = screen_input(time, events);
        if minimized {
            input.viewports.insert(
                egui::ViewportId::ROOT,
                egui::ViewportInfo { minimized: Some(true), ..Default::default() },
            );
        }
        input
    };
    let mut run = |time: f64, events: Vec<Event>| {
        let mut output = ctx.run_ui(input(time, events), |ui| {
            CentralPanel::default().show(ui, |ui| {
                let _ = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
            });
        });
        output.textures_delta.clear();
        let nodes = extract_nodes(&output);
        (output.viewport_output[&egui::ViewportId::ROOT].repaint_delay, nodes)
    };
    // Settle first-frame work (fonts, layout).
    let mut nodes = Vec::new();
    for step in 0..20 {
        nodes = run(f64::from(step) * 0.25, vec![]).1;
    }
    let mut events = hover
        .map(|label| {
            let node = nodes.iter().find(|node| node.label == label).expect("hover target");
            vec![Event::PointerMoved(node.rect.center())]
        })
        .unwrap_or_default();
    let (mut time, mut frames) = (10.0, 0);
    loop {
        let delay = run(time, std::mem::take(&mut events)).0;
        // A frame at the start is the input or setup itself.
        time += delay.as_secs_f64().max(1.0 / 60.0);
        if time >= 70.0 {
            return frames;
        }
        frames += 1;
    }
}

#[test]
fn a_minute_of_playback_costs_few_repaints() {
    let playing = player_bar_frames(VideoState::Playing, false, None);
    assert!(playing <= 2, "the player's own reports wake it, got {playing}");
    assert!(player_bar_frames(VideoState::Paused, false, None) <= 2);
    assert!(player_bar_frames(VideoState::Playing, true, None) <= 2);
    // Hover fades and the tooltip end; nothing keeps running.
    let hovered = player_bar_frames(VideoState::Paused, false, Some("Queue"));
    assert!(hovered <= 40, "hover kept repainting: {hovered}");
}

fn load_podcast(vm: &mut ViewModel, episodes: usize) {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut page = block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).unwrap();
    page.id = "MPSPPLdemo_show".to_owned();
    page.tracks.truncate(episodes);
    page.tracks.iter_mut().for_each(|track| track.duration_secs = Some(4 * 3600));
    page.podcast = Some(
        ytm_api::PodcastDetails {
            playlist_id: "PLdemo_show".to_owned(),
            episodes: page
                .tracks
                .iter()
                .map(|track| ytm_api::EpisodeInfo {
                    video_id: track.video_id.clone(),
                    length: Some("4 hr".to_owned()),
                    ..Default::default()
                })
                .collect(),
            skipped: 0,
        }
        .into(),
    );
    let route = Route::Playlist { id: page.id.clone() };
    vm.navigate(route.clone());
    vm.set_page(route, LoadedPage::Playlist(page));
}

/// A show opens as "Podcast", and a row of a four-hour episode plays it from
/// the show's own list.
#[test]
fn a_podcast_page_plays_and_queues_its_episodes() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_podcast(&mut vm, 3);
    assert_eq!(vm.route.title(), "Podcast");
    let mut state = PagesState::new();
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(texts.iter().any(|text| text == "PODCAST"), "{texts:?}");

    let (_, actions) = click_label_contains(&ctx, &vm, &mut state, 1.0, "Play Silver");
    assert!(
        matches!(&actions[..], [UiAction::PlayTrack { playlist_id: Some(list), .. }]
            if list == "PLdemo_show"),
        "{actions:?}"
    );
    let (_, actions) = click_node(&ctx, &vm, &mut state, 2.0, "Add to queue");
    assert!(matches!(&actions[..], [UiAction::QueueAdd { .. }]), "{actions:?}");
}

/// What a sidebar tile of a saved show opens: the plain playlist route with the
/// show's page id, which is drawn as a podcast from the first frame.
#[test]
fn a_saved_show_from_the_sidebar_opens_the_podcast_page() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Playlist { id: "MPSPPLdemo_show".to_owned() };
    vm.navigate(route.clone());
    assert_eq!(route.title(), "Podcast");
    vm.set_error(route, ytm_api::ApiError::Offline);
    let mut state = PagesState::new();
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(texts.iter().any(|text| text == "Podcast"), "{texts:?}");
    assert!(texts.iter().any(|text| text.contains("podcast")), "{texts:?}");
}

#[test]
fn a_show_without_episodes_has_an_empty_state() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_podcast(&mut vm, 0);
    let mut state = PagesState::new();
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(texts.iter().any(|text| text == "No episodes yet"), "{texts:?}");
}

#[test]
fn playlist_edit_menu_sends_set_video_ids_and_hides_uneditable_and_liked_rows() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let cancel = Cancellation::new();

    // Editable playlist: Remove sends the row's own setVideoId; Move down sends
    // both the moved row's and the successor's setVideoId.
    let route = Route::Playlist { id: "PLdemo_roadtrip".to_owned() };
    let page = block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).unwrap();
    let first_set = page.tracks[0].set_video_id.clone().expect("first set id");
    let third_set = page.tracks[2].set_video_id.clone().expect("third set id");
    let mut vm = demo_vm();
    vm.navigate(route.clone());
    vm.set_page(route, LoadedPage::Playlist(page));
    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.1, "Remove from playlist");
    assert_eq!(
        actions,
        vec![UiAction::EditPlaylist {
            playlist_id: "PLdemo_roadtrip".to_owned(),
            edit: PlaylistEdit::RemoveVideo {
                video_id: "demo_track_01".to_owned(),
                set_video_id: Some(first_set.clone()),
            },
        }]
    );

    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let _ = frame(&ctx, &vm, &mut state, 0.2, vec![]);
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.3, "Move down");
    assert_eq!(
        actions,
        vec![UiAction::EditPlaylist {
            playlist_id: "PLdemo_roadtrip".to_owned(),
            edit: PlaylistEdit::MoveVideo {
                video_id: "demo_track_01".to_owned(),
                before_video_id: Some("demo_track_03".to_owned()),
                set_video_id: Some(first_set),
                before_set_video_id: Some(third_set),
            },
        }]
    );

    // Another person's / read-only playlist: no edit entries at all.
    let route = Route::Playlist { id: "PLdemo_discover".to_owned() };
    let page = block_on(api.playlist("PLdemo_discover", None, &cancel)).unwrap();
    assert!(!page.editable);
    let mut vm = demo_vm();
    vm.navigate(route.clone());
    vm.set_page(route, LoadedPage::Playlist(page));
    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let _ = frame(&ctx, &vm, &mut state, 0.4, vec![]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.41, vec![]);
    let names = labels(&nodes);
    assert!(!names.contains(&"Remove from playlist"), "{names:?}");
    assert!(!names.contains(&"Move up"), "{names:?}");
    assert!(!names.contains(&"Move down"), "{names:?}");

    // Liked songs: removal is removing the like, never a playlist edit.
    let ctx = test_ctx();
    let mut liked = block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).unwrap();
    liked.id = "LM".to_owned();
    liked.editable = true;
    liked.tracks.truncate(2);
    liked.tracks[0].like = LikeState::Liked;
    let route = Route::Playlist { id: "LM".to_owned() };
    let mut vm = demo_vm();
    vm.navigate(route.clone());
    vm.set_page(route, LoadedPage::Playlist(liked));
    let mut state = PagesState::new();
    state.force_menu_row = Some(0);
    let _ = frame(&ctx, &vm, &mut state, 0.5, vec![]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.51, vec![]);
    let names = labels(&nodes);
    assert!(!names.contains(&"Remove from playlist"), "{names:?}");
    assert!(!names.contains(&"Move up"), "{names:?}");
    assert!(!names.contains(&"Move down"), "{names:?}");
    assert!(names.contains(&"Remove from liked songs"), "{names:?}");
    state.force_menu_row = None;
    let _ = frame(&ctx, &vm, &mut state, 0.55, vec![]);
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.6, "Remove from liked songs");
    assert_eq!(
        actions,
        vec![UiAction::SetLike {
            target: LikeTarget::Track { video_id: "demo_track_01".to_owned() },
            state: LikeState::Indifferent,
        }]
    );
}

fn album_with_counts(counts: Vec<Option<&str>>, header: Option<&str>) -> AlbumPage {
    let tracks = counts
        .into_iter()
        .enumerate()
        .map(|(index, count)| Track {
            video_id: format!("track_{index}"),
            title: format!("Narrow Track {index}"),
            artists: vec![ArtistRef { id: None, name: "Artist".to_owned() }],
            album: None,
            duration_secs: Some(200),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            play_count: count.map(|text| {
                let value = match text {
                    "12M plays" => 12_000_000,
                    "10M plays" => 10_000_000,
                    "20M plays" => 20_000_000,
                    "25M plays" => 25_000_000,
                    _ => 1_000_000,
                };
                ytm_api::PlayCount::new(text, Some(value))
            }),
            set_video_id: None,
        })
        .collect::<Vec<_>>();
    let track_count = tracks.len() as u32;
    AlbumPage {
        id: "MPREb_narrow".to_owned(),
        title: "Narrow Album".to_owned(),
        artists: vec![ArtistRef { id: None, name: "Artist".to_owned() }],
        year: Some(2026),
        description: None,
        artwork: None,
        track_count,
        duration_secs: 400,
        like: LikeState::Indifferent,
        in_library: false,
        tracks,
        continuation: None,
        play_count: header.map(|text| ytm_api::PlayCount::new(text, Some(1_000_000))),
    }
}

#[test]
fn narrow_album_rows_hide_the_play_count_column_before_the_title() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Album { id: "MPREb_narrow".to_owned() };
    vm.navigate(route.clone());
    // One track with a count but track_count 2 hides the album-header sum,
    // so the only "12M plays" text is the row column.
    let mut album = album_with_counts(vec![Some("12M plays")], None);
    album.track_count = 2;
    vm.set_page(route, LoadedPage::Album(album));
    let mut state = PagesState::new();
    SCREEN_WIDTH.set(1000.0);
    let (nodes, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(texts.iter().any(|text| text == "12M plays"), "wide row texts: {texts:?}");
    assert!(
        nodes
            .iter()
            .any(|node| node.label.contains("Narrow Track 0") && node.label.contains("12M plays")),
        "wide accessible names: {:?}",
        labels(&nodes)
    );

    SCREEN_WIDTH.set(520.0);
    let (nodes, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.1, vec![]);
    assert!(
        !texts.iter().any(|text| text == "12M plays"),
        "narrow rows must drop the count column: {texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "Narrow Track 0"),
        "title must still be shown when narrow: {texts:?}"
    );
    assert!(
        nodes
            .iter()
            .any(|node| node.label.contains("Narrow Track 0") && !node.label.contains("12M plays")),
        "narrow accessible names: {:?}",
        labels(&nodes)
    );
    SCREEN_WIDTH.set(1000.0);
}

#[test]
fn album_header_shows_header_count_or_sum_and_hides_on_missing_part() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let mut state = PagesState::new();

    let route = Route::Album { id: "MPREb_header".to_owned() };
    vm.navigate(route.clone());
    vm.set_page(
        route.clone(),
        LoadedPage::Album(album_with_counts(vec![None, None], Some("12M plays"))),
    );
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(
        texts.iter().any(|text| text.contains("12M plays") && !text.contains("about")),
        "header count: {texts:?}"
    );

    vm.set_page(
        route.clone(),
        LoadedPage::Album(album_with_counts(vec![Some("20M plays"), Some("25M plays")], None)),
    );
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.1, vec![]);
    assert!(texts.iter().any(|text| text.contains("about 45M plays")), "album sum: {texts:?}");

    vm.set_page(route, LoadedPage::Album(album_with_counts(vec![Some("10M plays"), None], None)));
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.2, vec![]);
    assert!(
        !texts.iter().any(|text| text.contains("about ")),
        "missing part must hide the sum: {texts:?}"
    );
}

#[test]
fn player_bar_without_thumbnail_draws_the_cached_fallback_cover() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    if let Some(track) = vm.player.state.track.as_mut() {
        track.thumbnails.clear();
    }
    let mut bar_state = PlayerBarState::default();
    for step in 0..2 {
        let mut output = ctx.run_ui(screen_input(f64::from(step) * 0.01, vec![]), |ui| {
            CentralPanel::default().show(ui, |ui| {
                let _ = show_player_bar(ui, &vm.player, &vm.theme, &mut bar_state);
            });
        });
        output.textures_delta.clear();
    }
    assert_eq!(bar_state.images.stats().cover_draws, 1);
}

/// Runs a press at `from`, a move to `to`, then `end`, and returns every action.
fn drag(
    state: &mut PagesState,
    ctx: &Context,
    vm: &ViewModel,
    from: Pos2,
    to: Pos2,
    end: Event,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let start = ctx.input(|input| input.time);
    let steps = [
        vec![Event::PointerMoved(from)],
        vec![click_pos(from, true)],
        vec![Event::PointerMoved(to)],
        vec![],
        vec![end],
        vec![click_pos(to, false)],
    ];
    for (step, events) in steps.into_iter().enumerate() {
        let time = start + 1.0 + step as f64 * 0.05;
        actions.extend(frame(ctx, vm, state, time, events).1);
    }
    // A press also asks for the song ahead of the click; not what a drag does.
    actions.retain(|action| !matches!(action, UiAction::PrepareTrack { .. }));
    actions
}

#[test]
fn queue_rows_are_dragged_by_the_cover_only() {
    let ctx = test_ctx();
    let api = DemoApi::new();
    let mut vm = demo_vm();
    vm.navigate(Route::Queue);
    let page =
        block_on(api.queue(Some("demo_track_01"), None, None, &Cancellation::new())).unwrap();
    let first = page.up_next[0].track.title.clone();
    let id = page.up_next[0].track.video_id.clone();
    vm.set_page(Route::Queue, LoadedPage::Queue(page));
    let mut state = PagesState::new();
    let _ = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.1, vec![]);
    let row = nodes
        .iter()
        .find(|node| node.label.starts_with(&format!("{first} — ")))
        .expect("first queue row")
        .rect;
    let cover = pos2(row.left() + 60.0, row.center().y);
    let below = cover + vec2(0.0, 58.0 * 2.0 + 14.0);
    let release = || click_pos(below, false);

    // A click on the cover still plays, and so does the second of a pair.
    for time in [0.2, 0.4] {
        let _ = frame(
            &ctx,
            &vm,
            &mut state,
            time,
            vec![Event::PointerMoved(cover), click_pos(cover, true)],
        );
        let (_, actions) = frame(&ctx, &vm, &mut state, time + 0.05, vec![click_pos(cover, false)]);
        assert!(
            matches!(&actions[..], [UiAction::PlayTrack { video_id, .. }] if *video_id == id),
            "{actions:?}"
        );
    }
    // Two rows down is the gap below the third row.
    let actions = drag(&mut state, &ctx, &vm, cover, below, release());
    assert_eq!(actions, vec![UiAction::QueueMove { from_index: 0, to_index: 2 }]);
    // Back to where it was.
    let near = cover + vec2(30.0, 0.0);
    let actions = drag(&mut state, &ctx, &vm, cover, near, click_pos(near, false));
    assert_eq!(actions, vec![]);
    // Escape and a lost pointer move nothing.
    let escape = Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    assert_eq!(drag(&mut state, &ctx, &vm, cover, below, escape), vec![]);
    assert_eq!(drag(&mut state, &ctx, &vm, cover, below, Event::PointerGone), vec![]);
    // The title is no handle.
    let title = pos2(row.left() + 160.0, row.center().y);
    let actions = drag(&mut state, &ctx, &vm, title, title + vec2(0.0, 116.0), release());
    assert!(!actions.iter().any(|a| matches!(a, UiAction::QueueMove { .. })), "{actions:?}");
}

#[test]
fn large_playlist_scrolling_loads_the_next_page_without_a_load_more_button() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Playlist { id: "PLlarge".to_owned() };
    vm.navigate(route.clone());
    let tracks: Vec<Track> = (0..120)
        .map(|index| {
            page_track(
                &format!("large_{index:03}"),
                &format!("Large Track {index:03}"),
                vec![ArtistRef { id: Some("UClarge".to_owned()), name: "Large Artist".to_owned() }],
            )
        })
        .collect();
    vm.set_page(
        route,
        LoadedPage::Playlist(PlaylistPage {
            id: "PLlarge".to_owned(),
            title: "Large Playlist".to_owned(),
            description: None,
            author: None,
            artwork: None,
            track_count: 240,
            duration_secs: 240 * 200,
            like: LikeState::Indifferent,
            in_library: false,
            editable: true,
            tracks,
            continuation: Some(PageToken::new("large-next-page")),
            podcast: None,
            play_count: None,
            recommendations: Vec::new(),
        }),
    );
    let mut state = PagesState::new();
    let (nodes, actions) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(actions.is_empty(), "{actions:?}");
    assert!(
        !labels(&nodes).iter().any(|label| label.contains("Load more")),
        "{:?}",
        labels(&nodes)
    );

    let wheel = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -1_000_000.0),
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    };
    let mut actions = Vec::new();
    for step in 0..20 {
        let events = if step == 0 {
            vec![Event::PointerMoved(pos2(500.0, 500.0)), wheel.clone()]
        } else {
            vec![]
        };
        let (nodes, next) = frame(&ctx, &vm, &mut state, 0.1 + f64::from(step) * 0.02, events);
        assert!(
            !labels(&nodes).iter().any(|label| label.contains("Load more")),
            "playlist showed a Load more button: {:?}",
            labels(&nodes)
        );
        actions.extend(next);
        if actions.contains(&UiAction::LoadMore) {
            break;
        }
    }
    assert!(
        actions.contains(&UiAction::LoadMore),
        "scrolling to the end of a large playlist did not request the next page: {actions:?}"
    );
}

#[test]
fn playlist_artist_names_open_the_artist_page_without_playing_the_row() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Playlist { id: "PLartists".to_owned() };
    vm.navigate(route.clone());
    let tracks = vec![
        page_track(
            "track_one",
            "Row One",
            vec![
                ArtistRef { id: Some("UC_ONE".to_owned()), name: "Artist One".to_owned() },
                ArtistRef { id: Some("UC_TWO".to_owned()), name: "Artist Two".to_owned() },
            ],
        ),
        page_track(
            "track_two",
            "Row Two",
            vec![ArtistRef { id: None, name: "Plain Artist".to_owned() }],
        ),
    ];
    vm.set_page(
        route,
        LoadedPage::Playlist(PlaylistPage {
            id: "PLartists".to_owned(),
            title: "Artist Links".to_owned(),
            description: None,
            author: None,
            artwork: None,
            track_count: 2,
            duration_secs: 400,
            like: LikeState::Indifferent,
            in_library: false,
            editable: true,
            tracks,
            continuation: None,
            podcast: None,
            play_count: None,
            recommendations: Vec::new(),
        }),
    );
    let mut state = PagesState::new();

    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.1, "Artist One");
    assert_eq!(actions, vec![UiAction::Navigate(Route::Artist { id: "UC_ONE".to_owned() })]);
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.2, "Artist Two");
    assert_eq!(actions, vec![UiAction::Navigate(Route::Artist { id: "UC_TWO".to_owned() })]);

    // Clicking elsewhere on the row still plays it, including a row whose
    // artist has no id (plain text, no navigation).
    let (_, actions) = click_label_contains(&ctx, &vm, &mut state, 0.3, "Row One —");
    assert!(
        matches!(&actions[..], [UiAction::PlayTrack { video_id, .. }] if video_id == "track_one"),
        "{actions:?}"
    );
    let (_, actions) = click_label_contains(&ctx, &vm, &mut state, 0.4, "Row Two —");
    assert!(
        matches!(&actions[..], [UiAction::PlayTrack { video_id, .. }] if video_id == "track_two"),
        "{actions:?}"
    );
}

#[test]
fn album_artist_names_open_the_artist_page() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Album { id: "MPREb_artists".to_owned() };
    vm.navigate(route.clone());
    vm.set_page(
        route,
        LoadedPage::Album(AlbumPage {
            id: "MPREb_artists".to_owned(),
            title: "Album With Links".to_owned(),
            artists: vec![
                ArtistRef {
                    id: Some("UC_ALBUM_ONE".to_owned()),
                    name: "Album Artist One".to_owned(),
                },
                ArtistRef {
                    id: Some("UC_ALBUM_TWO".to_owned()),
                    name: "Album Artist Two".to_owned(),
                },
                ArtistRef { id: None, name: "Plain Album Artist".to_owned() },
            ],
            year: Some(2026),
            description: None,
            artwork: None,
            track_count: 0,
            duration_secs: 0,
            like: LikeState::Indifferent,
            in_library: false,
            tracks: Vec::new(),
            continuation: None,
            play_count: None,
        }),
    );
    let mut state = PagesState::new();
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.1, "Album Artist One");
    assert_eq!(actions, vec![UiAction::Navigate(Route::Artist { id: "UC_ALBUM_ONE".to_owned() })]);
    let (_, actions) = click_node(&ctx, &vm, &mut state, 0.2, "Album Artist Two");
    assert_eq!(actions, vec![UiAction::Navigate(Route::Artist { id: "UC_ALBUM_TWO".to_owned() })]);
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.3, vec![]);
    assert!(texts.iter().any(|text| text.contains("Plain Album Artist")), "{texts:?}");
}

#[test]
fn queue_recommendations_sit_under_their_own_heading() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Queue;
    vm.navigate(route.clone());
    let current = page_track(
        "current",
        "Current Song",
        vec![ArtistRef { id: None, name: "Current Artist".to_owned() }],
    );
    let next = page_track(
        "next",
        "Queued Song",
        vec![ArtistRef { id: None, name: "Queued Artist".to_owned() }],
    );
    let recommended = page_track(
        "recommended",
        "Recommended Song",
        vec![ArtistRef { id: None, name: "Recommended Artist".to_owned() }],
    );
    vm.set_page(
        route,
        LoadedPage::Queue(QueuePage {
            current: Some(current),
            up_next: vec![QueueEntry { track: next, selected: false, source: None }],
            continuation: None,
            album_versions: Vec::new(),
            own_uploads: Vec::new(),
            episodes: Vec::new(),
            recommendations: vec![recommended],
        }),
    );
    let mut state = PagesState::new();
    let (nodes, _) = frame(&ctx, &vm, &mut state, 0.0, vec![]);
    let names = labels(&nodes);
    assert!(names.contains(&"1 track"), "recommendations were counted as queue tracks: {names:?}");
    assert!(!names.contains(&"2 tracks"), "{names:?}");
    let (_, actions) = click_label_contains(&ctx, &vm, &mut state, 0.1, "Recommended Song —");
    assert!(
        matches!(
            &actions[..],
            [UiAction::PlayTrack { video_id, playlist_id: None, queue_index: Some(1), .. }]
                if video_id == "recommended"
        ),
        "a recommended row is counted on from the queue rows: {actions:?}"
    );
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.2, vec![]);
    assert!(texts.iter().any(|text| text == "Recommended for you"), "no separator: {texts:?}");
    assert!(!texts.iter().any(|text| text == "Recommended"), "row label: {texts:?}");
}

#[test]
fn lower_home_shelves_are_not_built_until_near_the_viewport() {
    SCREEN_HEIGHT.set(700.0);
    let ctx = test_ctx();
    let mut vm = demo_vm();
    load_home(&mut vm);
    if let ContentState::Home(LoadState::Ready(page)) = &mut vm.content {
        page.shelves = (0..12)
            .map(|index| Shelf {
                title: format!("Shelf {index}"),
                subtitle: None,
                items: vec![MediaItem {
                    id: format!("item_{index}"),
                    title: format!("Card {index}"),
                    subtitle: "Artist".to_owned(),
                    kind: ItemKind::Album,
                    artwork: Some(ytm_api::Artwork::generated(index as u64 + 1, 256)),
                    duration_secs: None,
                    video_id: None,
                    browse_id: Some(format!("album_{index}")),
                    playlist_id: None,
                    explicit: false,
                    play_count: None,
                }],
                continuation: None,
            })
            .collect();
        page.continuation = None;
    }
    let mut state = PagesState::new();
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(texts.iter().any(|text| text == "Shelf 0"), "{texts:?}");
    assert!(
        !texts.iter().any(|text| text == "Shelf 11"),
        "lower shelf was built on the first frame: {texts:?}"
    );
    // Once the viewport is tall enough, the lower shelf is laid out.
    SCREEN_HEIGHT.set(4000.0);
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.1, vec![]);
    assert!(texts.iter().any(|text| text == "Shelf 11"), "{texts:?}");
}

#[test]
fn homes_own_cards_arriving_do_not_fade_the_shown_page_in_again() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let mut state = PagesState::new();
    let mut opacity = |vm: &ViewModel, time: f64| {
        let mut seen = 1.0;
        let mut output = ctx.run_ui(screen_input(time, vec![]), |ui| {
            pages::render(ui, vm, &mut state);
            seen = ui.opacity();
        });
        output.textures_delta.clear();
        seen
    };
    let home = block_on(DemoApi::new().home(None, &Cancellation::new())).unwrap();
    vm.set_page(Route::Home, LoadedPage::Home(home));
    assert!(vm.content.is_ready(), "a Home page is shown");
    vm.home.loading = true;
    opacity(&vm, 0.0);
    opacity(&vm, 0.1);
    vm.home.loading = false;
    assert_eq!(opacity(&vm, 0.2), 1.0);
}

#[test]
fn songs_autoplay_added_are_listed_under_the_recommended_heading() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let route = Route::Queue;
    vm.navigate(route.clone());
    let entry = |id: &str, source: Option<&str>| QueueEntry {
        track: page_track(id, id, Vec::new()),
        selected: false,
        source: source.map(str::to_owned),
    };
    let auto = Some(ytm_api::AUTOPLAY_SOURCE);
    vm.set_page(
        route,
        LoadedPage::Queue(QueuePage {
            current: Some(page_track("current", "Current Song", Vec::new())),
            up_next: vec![entry("mine", None), entry("added", auto)],
            continuation: None,
            album_versions: Vec::new(),
            own_uploads: Vec::new(),
            episodes: Vec::new(),
            recommendations: Vec::new(),
        }),
    );
    let mut state = PagesState::new();
    let (_, _, texts) = frame_with_texts(&ctx, &vm, &mut state, 0.0, vec![]);
    assert!(texts.iter().any(|text| text == "Recommended for you"), "no heading: {texts:?}");
    assert!(!texts.iter().any(|text| text == ytm_api::AUTOPLAY_SOURCE), "marker shown: {texts:?}");
    // It is still a queue entry: a click plays that row.
    let (_, actions) = click_label_contains(&ctx, &vm, &mut state, 0.1, "added —");
    assert!(
        matches!(&actions[..], [UiAction::PlayTrack { queue_index: Some(1), .. }]),
        "{actions:?}"
    );
}

#[test]
fn a_hidden_window_comes_back_with_the_same_scroll_and_no_fade() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    let home = block_on(DemoApi::new().home(None, &Cancellation::new())).unwrap();
    vm.set_page(Route::Home, LoadedPage::Home(home));
    let mut state = PagesState::new();
    let run = |state: &mut PagesState, time: f64, events: Vec<Event>| {
        let mut seen = 1.0;
        let mut output = ctx.run_ui(screen_input(time, events), |ui| {
            pages::render(ui, &vm, state);
            seen = ui.opacity();
        });
        output.textures_delta.clear();
        let shapes: Vec<Pos2> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.pos),
                _ => None,
            })
            .collect();
        (seen, shapes)
    };
    run(&mut state, 0.0, vec![]);
    let pointer = Event::PointerMoved(Pos2::new(400.0, 300.0));
    let wheel = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -300.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Modifiers::NONE,
    };
    run(&mut state, 0.1, vec![pointer, wheel]);
    for step in 2..40 {
        run(&mut state, f64::from(step) * 0.1, vec![]);
    }
    let before = run(&mut state, 5.0, vec![]);
    state.release_hidden(&ctx);
    assert_eq!(run(&mut state, 60.0, vec![]), before);
}

#[test]
fn a_stalled_song_says_it_waits_and_can_be_paused() {
    let ctx = test_ctx();
    let mut vm = demo_vm();
    vm.player.state.track_state = ytm_core::VideoState::Buffering;
    vm.player.state.stalled = true;
    let mut bar_state = PlayerBarState::default();
    let (nodes, _) = frame_with_bar(&ctx, &vm, &mut bar_state, 0.0, vec![]);
    assert!(labels(&nodes).iter().any(|label| label.contains("Waiting for the connection")));
    let pause = nodes.iter().find(|node| node.label == "Pause").expect("pause button");
    let pos = pause.rect.center();
    let _ = frame_with_bar(
        &ctx,
        &vm,
        &mut bar_state,
        0.01,
        vec![Event::PointerMoved(pos), click_pos(pos, true)],
    );
    let (_, actions) = frame_with_bar(&ctx, &vm, &mut bar_state, 0.02, vec![click_pos(pos, false)]);
    assert_eq!(actions, vec![UiAction::PlayPause]);
}
