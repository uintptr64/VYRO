//! Screenshot harness for every window, section and state (feature `screenshots`).
//!
//! One screen per process; run under Xvfb with `EFRAME_SCREENSHOT_TO=/path.png` and
//! eframe's `__screenshot` feature captures frame 2 and exits.

use std::sync::Arc;

use egui::{Color32, RichText};
use ytm_api::testing::block_on;
use ytm_api::{Cancellation, DemoApi, MusicApi, PageToken};
use ytm_api::{LibrarySection, LyricsLink, SearchFilter};
use ytm_core::{Album, PlayerState, Queue, QueueItem, RepeatMode, Track, VideoState};
use ytm_ui::LoadedPage;
use ytm_ui::UiAction;
use ytm_ui::images::{
    ArtworkFetcher, ArtworkStore, DecodeLimits, ImageError, decode_artwork, target_pixels,
};
use ytm_ui::input::UiEvent;
use ytm_ui::pages::{self, PagesState};
use ytm_ui::route::Route;
use ytm_ui::shell::Shell;
use ytm_ui::shell::{PageSlot, PlayerBarSlot};
use ytm_ui::theme::ThemeTokens;
use ytm_ui::view_model::ViewModel;
use ytm_ui::view_model::{
    FocusGroupVm, FocusVm, Mood, PlayerAvailability, SidebarPlaylist, SidebarState, WindowState,
};
use ytm_ui::view_model::{StartupStep, StartupStepState, StartupVm};
use ytm_ui::view_model::{Toast, ToastKind};
use ytm_ui::widgets::add_to_playlist::{PlaylistChoice, PlaylistDialogTarget};
use ytm_ui::widgets::player_bar::{PlayerBarState, show_player_bar};
use ytm_ui::windows::*;

const MINIPLAYER_FIXTURE_ART: &str = "https://i.ytimg.com/vi/shotart/hqdefault.jpg";

fn dialog_screen<R>(
    ui: &mut egui::Ui,
    tokens: &ThemeTokens,
    id: &str,
    width: f32,
    content: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let background = tokens.background.to_color32();
    ui.painter().rect_filled(ui.max_rect(), 0.0, background);
    egui::Modal::new(egui::Id::unique(id))
        .show(ui.ctx(), |ui| {
            ui.set_width(width);
            content(ui)
        })
        .inner
}

fn fixture_thumbnail_image() -> egui::ColorImage {
    let size = 160usize;
    let mut pixels = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 / (size - 1) as f32;
            let fy = y as f32 / (size - 1) as f32;
            let r = (40.0 + 190.0 * fx) as u8;
            let g = (60.0 + 120.0 * (1.0 - fy)) as u8;
            let b = (120.0 + 110.0 * (1.0 - fx * 0.5)) as u8;
            let stripe = if ((x / 20) + (y / 20)) % 2 == 0 { 20 } else { 0 };
            pixels.push(Color32::from_rgb(r.saturating_add(stripe), g, b));
        }
    }
    egui::ColorImage::new([size, size], pixels)
}

struct ShotApp {
    screen: String,
    tokens: ThemeTokens,
    shell: Option<Shell>,
    settings_view: Option<SettingsView>,
    settings_state: SettingsState,
    authorize: Option<AuthorizeRequestView>,
    miniplayer: Option<MiniplayerView>,
    artwork: ArtworkStore,
    artwork_ready: bool,
    avatar_ready: bool,
    changelog: ChangelogView,
    updater: Option<UpdateWindowView>,
    import: ImportDialogView,
    crash: Option<CrashView>,
    offline: OfflineView,
    integration_error: IntegrationErrorView,
    hover: Option<egui::Pos2>,
    strip: Option<Strip>,
}

/// `--motion page|hover|song --strip out.png --crop x,y,w,h`: the same part of
/// the window at a few moments of one motion, side by side.
struct Strip {
    motion: String,
    out: String,
    /// In points.
    crop: egui::Rect,
    frame: u32,
    shots: Vec<image::RgbaImage>,
    inbox: Inbox,
}

/// Screenshots on their way back.
type Inbox = std::sync::Arc<std::sync::Mutex<Vec<std::sync::Arc<egui::ColorImage>>>>;

/// The frame the motion starts on, after the window has settled.
const STRIP_START: u32 = 90;
/// Frames after the start that are kept, at sixty a second.
const STRIP_AT: [u32; 6] = [0, 2, 4, 6, 9, 30];

impl Strip {
    fn step(&mut self, ui: &egui::Ui, shell: Option<&mut Shell>) {
        let ctx = ui.ctx();
        let ppp = ctx.pixels_per_point();
        let arrived = std::mem::take(&mut *self.inbox.lock().expect("inbox"));
        for image in arrived {
            // The window may come out smaller than asked for: slide the crop
            // back inside the picture, so the player bar stays in it.
            let [iw, ih] = image.resolution().map(|side| side as f32 / ppp);
            let over = self.crop.max - egui::pos2(iw, ih);
            let inside = self.crop.translate(-over.max(egui::Vec2::ZERO));
            let crop = image.region(&inside, Some(ppp));
            let bytes = crop.pixels().iter().flat_map(|c| c.to_array()).collect();
            let [w, h] = crop.resolution().map(|side| side as u32);
            self.shots.extend(image::RgbaImage::from_raw(w, h, bytes));
        }
        if self.frame == STRIP_START
            && let Some(shell) = shell
        {
            match self.motion.as_str() {
                // Another page that is already in memory.
                "page" => {
                    let other = app_screen("album");
                    shell.vm.route = other.vm.route;
                    shell.vm.content = other.vm.content;
                }
                "song" => {
                    if let Some(track) = shell.vm.player.state.track.as_mut() {
                        track.title = "Paper Satellites".into();
                        track.author = "The Quiet North".into();
                        track.thumbnails.clear();
                    }
                }
                _ => {}
            }
        }
        if STRIP_AT.iter().any(|at| STRIP_START + at == self.frame) {
            let inbox = self.inbox.clone();
            let callback = egui::ScreenshotCallback::new(move |image| {
                inbox.lock().expect("inbox").push(image);
            });
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(callback));
        }
        if self.shots.len() == STRIP_AT.len() {
            let (w, h) = self.shots[0].dimensions();
            let gap = 6;
            let mut sheet = image::RgbaImage::from_pixel(
                (w + gap) * STRIP_AT.len() as u32 - gap,
                h,
                image::Rgba([90, 90, 90, 255]),
            );
            for (index, shot) in self.shots.iter().enumerate() {
                image::imageops::replace(&mut sheet, shot, i64::from((w + gap) * index as u32), 0);
            }
            if let Err(error) = sheet.save(&self.out) {
                eprintln!("strip: {error}");
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.frame += 1;
        ctx.request_repaint();
    }
}

fn parse_arg(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

/// The real page renderer and player bar, so shell screenshots match the app.
struct RealPages(PagesState);

impl PageSlot for RealPages {
    fn show(&mut self, ui: &mut egui::Ui, vm: &ViewModel, _tokens: &ThemeTokens) -> Vec<UiAction> {
        pages::render(ui, vm, &mut self.0)
    }
}

#[derive(Default)]
struct RealPlayerBar(PlayerBarState);

impl PlayerBarSlot for RealPlayerBar {
    fn show(&mut self, ui: &mut egui::Ui, vm: &ViewModel, tokens: &ThemeTokens) -> Vec<UiAction> {
        show_player_bar(ui, &vm.player, tokens, &mut self.0)
    }
}

/// A queue of synthetic tracks with `playing_state`'s track first.
fn app_player_state() -> PlayerState {
    let mut state = playing_state();
    if let Some(queue) = state.queue.as_mut() {
        for (id, title, duration) in
            [("q2", "Quiet Horizons", 200), ("q3", "Silver Lines", 187), ("q4", "Night Ferry", 251)]
        {
            let mut item = QueueItem::new(id, title);
            item.author = "Nova Vale".into();
            item.duration = duration;
            queue.items.push(item);
        }
    }
    state.playlist_id = Some("PLdemo_roadtrip".into());
    state
}

/// One page or state of the app, inside the real chrome.
fn app_screen(name: &str) -> Shell {
    let mut shell = demo_shell();
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut pages_state = PagesState::new();
    let vm = &mut shell.vm;
    vm.apply_event(UiEvent::PlayerState(Box::new(app_player_state())));
    vm.apply_event(UiEvent::PlayerAvailability(PlayerAvailability::Running));
    vm.apply_event(UiEvent::Home(Box::new(ytm_ui::pages::home_demo::demo_home())));
    vm.player.stream_detail = Some("Opus · 141 kbps · 48 kHz".to_owned());
    let mut open = |route: Route, page: Option<LoadedPage>| {
        vm.navigate(route.clone());
        if let Some(page) = page {
            vm.set_page(route, page);
        }
    };
    let mut override_player: Option<PlayerState> = None;
    let library = |section: LibrarySection| {
        let page = block_on(api.library(section, None, &cancel)).expect("demo library");
        (Route::Library { section }, Some(LoadedPage::Library(page)))
    };
    let playlist = || {
        let page = block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).expect("playlist");
        (Route::Playlist { id: "PLdemo_roadtrip".into() }, Some(LoadedPage::Playlist(page)))
    };
    let album = || {
        let page = block_on(api.album("MPREb_demo_01", &cancel)).expect("album");
        (Route::Album { id: "MPREb_demo_01".into() }, Some(LoadedPage::Album(page)))
    };
    match name {
        "home" => {
            let page = block_on(api.home(None, &cancel)).expect("home");
            open(Route::Home, Some(LoadedPage::Home(page)));
        }
        "focus" | "focus-collapsed" => {
            let page = block_on(api.home(None, &cancel)).expect("home");
            open(Route::Home, Some(LoadedPage::Home(page)));
            let themes = [
                ("Deep focus", "deep focus music"),
                ("Work", "focus work music"),
                ("Study beats", "study beats"),
                ("Ambient", "ambient focus music"),
                ("Instrumental", "instrumental focus music"),
                ("Coding", "coding music"),
            ];
            let mut groups = Vec::new();
            for (heading, query) in themes {
                let page =
                    block_on(api.search(query, SearchFilter::CommunityPlaylists, None, &cancel))
                        .expect("focus search");
                let playlists: Vec<SidebarPlaylist> = page
                    .shelves
                    .iter()
                    .flat_map(|shelf| shelf.items.iter())
                    .map(|item| {
                        let id = item
                            .playlist_id
                            .clone()
                            .unwrap_or_else(|| item.id.trim_start_matches("VL").to_owned());
                        let count = item
                            .subtitle
                            .split(" • ")
                            .nth(1)
                            .and_then(|part| part.strip_suffix(" songs"))
                            .and_then(|count| count.parse().ok());
                        SidebarPlaylist {
                            id,
                            title: item.title.clone(),
                            count,
                            artwork: item.artwork.clone(),
                        }
                    })
                    .collect();
                groups
                    .push(FocusGroupVm { title: heading.to_owned(), playlists: playlists.into() });
            }
            vm.apply_event(UiEvent::Focus(Box::new(FocusVm {
                status: SidebarState::Ready,
                groups: groups.into(),
            })));
            vm.apply_event(UiEvent::Mood(Mood::Focus));
        }
        // Home with its first quick pick playing, and the big card too.
        "home-playing" => {
            let mut page = block_on(api.home(None, &cancel)).expect("home");
            // The same songs again as a shelf, to show them as cards.
            if let Some(mut shelf) = page
                .shelves
                .iter()
                .find(|shelf| shelf.title.eq_ignore_ascii_case("Quick picks"))
                .cloned()
            {
                shelf.title = "Listen again".to_owned();
                page.shelves.insert(1, shelf);
            }
            let playing = page
                .shelves
                .iter()
                .find(|shelf| shelf.title.eq_ignore_ascii_case("Quick picks"))
                .and_then(|shelf| shelf.items.iter().find_map(|item| item.playable_video_id()))
                .expect("a quick pick")
                .to_owned();
            open(Route::Home, Some(LoadedPage::Home(page)));
            let mut state = app_player_state();
            if let Some(track) = state.track.as_mut() {
                track.id = playing;
            }
            vm.apply_event(UiEvent::PlayerState(Box::new(state)));
        }
        "explore" => {
            let page = block_on(api.explore(&cancel)).expect("demo explore");
            open(Route::Explore, Some(LoadedPage::Explore(page)));
        }
        "search" | "search-empty" => {
            let query = if name == "search" { "silver" } else { "zzzz-no-match" };
            let filter = SearchFilter::All;
            let page = block_on(api.search(query, filter, None, &cancel)).expect("search");
            pages_state.search.input = query.into();
            pages_state.search.last_route_query = query.into();
            open(Route::Search { query: query.into(), filter }, Some(LoadedPage::Search(page)));
        }
        "library" => {
            let (route, page) = library(LibrarySection::Songs);
            open(route, page);
        }
        "library-albums" => {
            let (route, page) = library(LibrarySection::Albums);
            open(route, page);
        }
        "podcast" => {
            let mut page =
                block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).expect("playlist");
            page.id = "MPSPPLdemo_show".into();
            page.title = "The Long Way Round".into();
            page.author = Some("Invented Studio".into());
            page.description = Some(
                "An invented weekly talk about roads, radio and the people who keep both \
                 running. Long conversations, no hurry, and a new episode every Thursday \
                 with a guest who has somewhere to be."
                    .into(),
            );
            let dates = ["Mar 5, 2024", "Feb 27, 2024", "Feb 20, 2024"];
            let lengths = ["3 hr 12 min", "1 hr 48 min", "54 min"];
            let episodes = page
                .tracks
                .iter()
                .enumerate()
                .map(|(i, track)| ytm_api::EpisodeInfo {
                    video_id: track.video_id.clone(),
                    date: Some(dates[i % 3].into()),
                    length: Some(lengths[i % 3].into()),
                    description: Some(
                        "We talk about night drives, lost signals and what the first \
                         broadcast sounded like."
                            .into(),
                    ),
                    progress_percent: (i == 1).then_some(40),
                })
                .collect();
            page.podcast = Some(
                ytm_api::PodcastDetails { playlist_id: "PLdemo_show".into(), episodes, skipped: 0 }
                    .into(),
            );
            open(Route::Playlist { id: page.id.clone() }, Some(LoadedPage::Playlist(page)));
        }
        // A playlist from the sidebar, open: its row has the red mark.
        "selected" => {
            let mut page =
                block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).expect("playlist");
            page.id = "PLdemo_side_3".into();
            open(Route::Playlist { id: page.id.clone() }, Some(LoadedPage::Playlist(page)));
        }
        "recap" => {
            let id = "PLrecap_2026";
            let page = block_on(api.playlist(id, None, &cancel)).expect("recap");
            open(Route::Playlist { id: id.into() }, Some(LoadedPage::Playlist(page)));
        }
        "playlist" | "add-to-playlist" => {
            if name == "add-to-playlist" {
                let page = block_on(api.library(LibrarySection::Playlists, None, &cancel))
                    .expect("playlists");
                pages_state.set_playlist_choices(
                    page.items
                        .iter()
                        .map(|item| PlaylistChoice {
                            id: item.id.clone(),
                            title: item.title.clone(),
                            artwork: item.artwork.clone(),
                            count: Some(12 + item.title.len() as u32),
                        })
                        .collect(),
                );
                pages_state.add_to_playlist.open(PlaylistDialogTarget {
                    video_id: "demo_track_01".into(),
                    title: "Silver Horizons".into(),
                    artist: "Nova Vale".into(),
                });
            }
            let (route, page) = playlist();
            open(route, page);
        }
        "playlist-menu" | "playlist-menu-playing" => {
            if name == "playlist-menu" {
                pages_state.force_menu_row = Some(1);
            } else {
                let mut state = app_player_state();
                let mut track = Track::placeholder("demo_track_01");
                track.title = "Silver Horizons".into();
                track.author = "Nova Vale".into();
                state.track = Some(track);
                state.track_state = VideoState::Playing;
                override_player = Some(state);
                pages_state.force_menu_row = Some(0);
            }
            let (route, page) = playlist();
            open(route, page);
        }
        "playing-menu" | "paused-menu" => {
            let mut state = app_player_state();
            let mut track = Track::placeholder("demo_track_01");
            track.title = "Silver Horizons".into();
            track.author = "Nova Vale".into();
            state.track = Some(track);
            state.track_state =
                if name == "paused-menu" { VideoState::Paused } else { VideoState::Playing };
            override_player = Some(state);
            pages_state.force_menu_row = Some(0);
            let (route, page) = album();
            open(route, page);
        }
        "album" | "context-menu" => {
            if name == "context-menu" {
                pages_state.force_menu_row = Some(1);
            }
            let (route, page) = album();
            open(route, page);
        }
        "artist" => {
            let page = block_on(api.artist("UCdemo_01", &cancel)).expect("artist");
            open(Route::Artist { id: "UCdemo_01".into() }, Some(LoadedPage::Artist(page)));
        }
        "history" => {
            let page = block_on(api.history(None, &cancel)).expect("history");
            open(Route::History, Some(LoadedPage::History(page)));
        }
        "queue-drag" | "queue-dropped" => {
            let mut page =
                block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).expect("queue");
            if name == "queue-drag" {
                pages_state.set_queue_drag_fixture(&page.up_next[0].track.video_id, 0);
            } else {
                // Row 0 dropped between rows 3 and 4.
                let entry = page.up_next.remove(0);
                page.up_next.insert(3, entry);
            }
            open(Route::Queue, Some(LoadedPage::Queue(page)));
        }
        "queue" => {
            let page =
                block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).expect("queue");
            open(Route::Queue, Some(LoadedPage::Queue(page)));
        }
        "queue-long" => {
            let mut page =
                block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).expect("queue");
            let artists = vec![
                ytm_api::ArtistRef { id: None, name: "Lucas & Steve".into() },
                ytm_api::ArtistRef { id: None, name: "LAWRENT".into() },
                ytm_api::ArtistRef { id: None, name: "Izzy Bizu".into() },
                ytm_api::ArtistRef { id: None, name: "Another Very Long Artist Name".into() },
            ];
            let title = "Oh My Love (Extended Club Mix With A Very Long Title)";
            if let Some(current) = page.current.as_mut() {
                current.title = title.into();
                current.artists = artists.clone();
            }
            let all = page.up_next.clone();
            page.up_next = (0..8)
                .map(|index| {
                    let mut entry = all[index % all.len()].clone();
                    entry.track.video_id = format!("long_{index}");
                    entry.track.title = title.into();
                    entry.track.artists = artists.clone();
                    entry
                })
                .collect();
            let mut state = app_player_state();
            if let Some(track) = state.track.as_mut() {
                track.title = "Oh My Love".into();
                track.author = "Lucas & Steve, LAWRENT & Izzy Bizu".into();
            }
            if let Some(item) = state.queue.as_mut().and_then(|queue| queue.items.first_mut()) {
                item.title = "Oh My Love".into();
                item.author = "Lucas & Steve, LAWRENT & Izzy Bizu".into();
            }
            override_player = Some(state);
            open(Route::Queue, Some(LoadedPage::Queue(page)));
        }
        "queue-end" | "queue-loading" | "queue-loaded" | "queue-menu" => {
            let mut page =
                block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).expect("queue");
            let all = page.up_next.clone();
            let count = if name == "queue-loaded" { 6 } else { 3 };
            page.up_next = (0..count)
                .map(|index| {
                    let mut entry = all[index % all.len()].clone();
                    if index >= all.len() {
                        entry.track.video_id = format!("extra_{index}");
                        entry.track.title = format!("Extra song {index}");
                    }
                    entry
                })
                .collect();
            page.continuation =
                if name == "queue-loaded" { None } else { Some(PageToken::new("queue-more")) };
            match name {
                "queue-loading" => {
                    pages_state.set_queue_more_fixture(true, true, page.up_next.len());
                }
                "queue-loaded" => {
                    pages_state.set_queue_more_fixture(false, false, page.up_next.len());
                }
                "queue-menu" => pages_state.force_menu_row = Some(0),
                _ => {}
            }
            open(Route::Queue, Some(LoadedPage::Queue(page)));
        }
        "lyrics" => {
            let video_id = "dQw4w9WgXcQ";
            let lines = [
                "Streetlights hum beneath the rain",
                "Every window holds a quiet name",
                "We were walking through the afterglow",
                "Counting all the signals we let go",
                "Hold the moment, let it settle down",
                "We keep the quiet signals on",
                "Fading out across the harbour lights",
            ];
            let lines = lines
                .iter()
                .enumerate()
                .map(|(index, text)| ytm_lyrics::LyricLine {
                    text: (*text).into(),
                    start_ms: index as u64 * 30_000,
                    end_ms: (index as u64 + 1) * 30_000,
                })
                .collect();
            pages_state.set_lyrics(
                video_id,
                ytm_lyrics::Lyrics::Timed(ytm_lyrics::TimedLyrics {
                    video_id: video_id.into(),
                    source: Some("Source: Demo lyrics".into()),
                    lines,
                }),
            );
            open(
                Route::Lyrics { video_id: video_id.into() },
                Some(LoadedPage::Lyrics(Some(LyricsLink {
                    video_id: video_id.into(),
                    browse_id: "MPLYt_demo".into(),
                    title: None,
                }))),
            );
        }
        "loading" => open(Route::Album { id: "MPREb_demo_01".into() }, None),
        "error" => {
            open(Route::History, None);
            vm.set_error(Route::History, ytm_api::ApiError::Offline);
        }
        "signed-out" => {
            vm.apply_event(UiEvent::Account(ytm_api::AccountState::SignedOut));
            vm.apply_event(UiEvent::PlayerState(Box::default()));
            let route = Route::Library { section: LibrarySection::Songs };
            vm.navigate(route.clone());
            vm.set_error(route, ytm_api::ApiError::NotSignedIn);
        }
        // The sidebar's own states, over Home.
        name if name.starts_with("sidebar-") || name.starts_with("topbar-") => {
            let (route, page) = match name {
                "topbar-explore" => (
                    Route::Explore,
                    LoadedPage::Explore(block_on(api.explore(&cancel)).expect("demo explore")),
                ),
                "topbar-library" => (
                    Route::Library { section: LibrarySection::Songs },
                    LoadedPage::Library(
                        block_on(api.library(LibrarySection::Songs, None, &cancel))
                            .expect("library"),
                    ),
                ),
                "topbar-history" => (
                    Route::History,
                    LoadedPage::History(block_on(api.history(None, &cancel)).expect("history")),
                ),
                "topbar-queue" => (
                    Route::Queue,
                    LoadedPage::Queue(
                        block_on(api.queue(Some("demo_track_01"), None, None, &cancel))
                            .expect("queue"),
                    ),
                ),
                _ => (
                    Route::Home,
                    LoadedPage::Home(block_on(api.home(None, &cancel)).expect("home")),
                ),
            };
            open(route, Some(page));
            if name == "sidebar-signed-out" {
                vm.apply_event(UiEvent::Account(ytm_api::AccountState::SignedOut));
            }
            if name == "sidebar-empty" {
                let empty = ytm_ui::LibrarySidebarVm {
                    state: ytm_ui::SidebarState::Ready,
                    ..Default::default()
                };
                vm.apply_event(UiEvent::LibrarySidebar(Box::new(empty)));
            }
        }
        _ => {}
    }
    // Pages and lists still loading, and the screen before that.
    if let Some(what) = name.strip_prefix("load-") {
        vm.library.state = SidebarState::Loading;
        vm.library.playlists = Vec::new().into();
        vm.library.liked = None;
        match what {
            "home" => {
                vm.home = Default::default();
                vm.home.loading = true;
                vm.navigate(Route::History);
                vm.navigate(Route::Home);
            }
            "library" => {
                vm.navigate(Route::Library { section: LibrarySection::Playlists });
            }
            "history" => {
                vm.navigate(Route::History);
            }
            "playlist" => {
                vm.navigate(Route::Playlist { id: "PLdemo_roadtrip".into() });
            }
            "explore" => {
                vm.navigate(Route::Explore);
            }
            "album" => {
                vm.navigate(Route::Album { id: "MPREb_demo_01".into() });
            }
            _ => {}
        }
    }
    if let Some(what) = name.strip_prefix("startup") {
        let failed = what == "-failed";
        let step = |label, state| StartupStep { label, state };
        let library = if failed { StartupStepState::Failed } else { StartupStepState::Running };
        let home = if failed { StartupStepState::Running } else { StartupStepState::Pending };
        let steps = vec![
            step("Opening your settings", StartupStepState::Done),
            step("Checking your account", StartupStepState::Done),
            step("Loading your library", library),
            step("Loading Home", home),
        ];
        vm.startup =
            Some(StartupVm { steps, fraction: if failed { 0.75 } else { 0.5 }, ready: false });
    }
    if let Some(state) = override_player {
        shell.vm.apply_event(UiEvent::PlayerState(Box::new(state)));
    }
    match name {
        "sidebar-list" => shell.sidebar_view = ytm_ui::SidebarView::List,
        "sidebar-collapsed" | "focus-collapsed" => shell.sidebar_collapsed = true,
        "sidebar-hover" => shell.set_sidebar_preview("", Some("PLdemo_side_2")),
        "sidebar-filter" => shell.set_sidebar_preview("ru", None),
        "topbar-hover" => shell.set_topbar_preview(Some("Explore"), "", false),
        "topbar-focus" => shell.set_topbar_preview(None, "", true),
        "topbar-text" => shell.set_topbar_preview(None, "night drive", false),
        _ => {}
    }
    shell.set_page_slot(Box::new(RealPages(pages_state)));
    shell.set_player_bar_slot(Box::<RealPlayerBar>::default());
    shell
}

/// The account picture: a stand-in photo that goes through the real decoder.
const AVATAR_URL: &str = "https://yt3.ggpht.com/shot-avatar=s256";

/// A square "photo" that fills its corners, so a picture that is not cut round
/// shows at once.
fn avatar_png() -> Vec<u8> {
    let image = image::RgbaImage::from_fn(256, 256, |x, y| {
        let (dx, dy) = (x as i32 - 128, y as i32 - 104);
        let head = dx * dx + dy * dy < 52 * 52;
        let shoulders = dx * dx / 2 + (y as i32 - 262).pow(2) < 90 * 90;
        if head || shoulders {
            image::Rgba([236, 196, 160, 255])
        } else {
            image::Rgba([40 + (x / 2) as u8, 150, 230 - (y / 2) as u8, 255])
        }
    });
    let mut bytes = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .expect("avatar png");
    bytes
}

struct AvatarFetcher;

impl ArtworkFetcher for AvatarFetcher {
    fn fetch(&self, _url: &str, _max_bytes: usize) -> Result<Vec<u8>, ImageError> {
        Ok(avatar_png())
    }
}

/// Decodes the avatar at both sizes it is drawn at (bar and menu), so the
/// first captured frame already has it.
fn preload_avatar(shell: &mut Shell, ctx: &egui::Context) {
    for side in [32.0, 44.0] {
        let target = target_pixels([side, side], ctx.pixels_per_point());
        let image = decode_artwork(&avatar_png(), target, &DecodeLimits::default())
            .expect("avatar decodes");
        shell.preload_artwork(ctx, AVATAR_URL, image);
    }
}

fn demo_shell() -> Shell {
    let tokens = ThemeTokens::dark();
    let mut shell = Shell::new(tokens);
    shell.set_player_bar_slot(Box::<RealPlayerBar>::default());
    shell.set_page_slot(Box::new(RealPages(PagesState::new())));
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let home = block_on(api.home(None, &cancel)).expect("demo home");
    let mut account = block_on(api.account(&cancel)).expect("demo account");
    if let ytm_api::AccountState::SignedIn(profile) = &mut account {
        profile.avatar = Some(ytm_api::Artwork::url(AVATAR_URL, 256, 256));
    }
    shell.set_artwork_store(ArtworkStore::with_fetcher(Arc::new(AvatarFetcher), None));
    shell.vm.apply_event(UiEvent::Account(account));
    shell.vm.apply_event(UiEvent::LibrarySidebar(Box::new(ytm_ui::demo_library(40))));
    shell.vm.apply_event(UiEvent::PlayerState(Box::default()));
    shell.vm.apply_event(UiEvent::Home(Box::new(ytm_ui::pages::home_demo::demo_home())));
    shell.vm.apply_event(UiEvent::PageLoaded { route: Route::Home, page: LoadedPage::Home(home) });
    shell
}

#[allow(clippy::needless_update)]
fn playing_state() -> PlayerState {
    let mut track = Track::placeholder("dQw4w9WgXcQ");
    track.title = "Quiet Signals".into();
    track.author = "Nova Vale".into();
    track.album = Some(Album { id: "MPREb_1".into(), text: "Glass Harbour".into() });
    track.album_id = Some("MPREb_1".into());
    track.duration_seconds = 243;
    track.metadata_filled = true;
    let mut item = QueueItem::new("dQw4w9WgXcQ", "Quiet Signals");
    item.author = "Nova Vale".into();
    item.duration = 243;
    item.selected = true;
    let queue = Queue {
        items: vec![item],
        automix_items: Vec::new(),
        selected_item_index: 0,
        autoplay: true,
        is_generating: false,
        is_infinite: false,
        shuffle_enabled: false,
        repeat_mode: RepeatMode::All,
    };
    PlayerState {
        track_state: VideoState::Playing,
        video_progress: 92.0,
        volume: 72,
        muted: false,
        ad_playing: false,
        queue: Some(queue),
        track: Some(track),
        playlist_id: Some("PL123".into()),
        ..Default::default()
    }
}

fn settings_view(platform: UiPlatform) -> SettingsView {
    SettingsView {
        platform,
        about: AboutInfo {
            version: "2.1.0".into(),
            branch: Some("rust-rewrite".into()),
            commit: Some("f978d5f".into()),
            platform: std::env::consts::OS.into(),
            renderer: "Native".into(),
            variant: "Standard build".into(),
        },
        ..Default::default()
    }
}

fn build_long_title_shell(shell: &mut Shell) {
    let mut state = playing_state();
    let title = "夜明けのすべて — A Very Long Song Title That Keeps Going (Extended Mix) 🎧";
    let author = "أحمد بن علي • 田中太郎 • Super Long Artist Collective";
    if let Some(track) = state.track.as_mut() {
        track.title = title.into();
        track.author = author.into();
    }
    if let Some(item) = state.queue.as_mut().and_then(|q| q.items.first_mut()) {
        item.title = title.into();
        item.author = author.into();
    }
    shell.vm.apply_event(UiEvent::PlayerState(Box::new(state)));
    shell.vm.apply_event(UiEvent::PlayerAvailability(PlayerAvailability::Running));
    shell.vm.apply_event(UiEvent::WindowState(WindowState {
        maximized: false,
        focused: true,
        fullscreen: false,
        always_on_top: false,
    }));
}

impl ShotApp {
    fn new(screen: String) -> Self {
        let tokens = ThemeTokens::dark();
        let mut app = ShotApp {
            screen: screen.clone(),
            tokens,
            shell: None,
            settings_view: None,
            settings_state: SettingsState::default(),
            authorize: None,
            miniplayer: None,
            artwork: ArtworkStore::default(),
            artwork_ready: false,
            avatar_ready: false,
            changelog: ChangelogView::default(),
            updater: None,
            import: ImportDialogView::default(),
            crash: None,
            offline: OfflineView::default(),
            hover: None,
            strip: None,
            integration_error: IntegrationErrorView::default(),
        };
        if let Some(name) = screen.strip_prefix("app-") {
            app.shell = Some(app_screen(name));
            return app;
        }
        match screen.as_str() {
            "settings-modal-toasts" => {
                let mut shell = demo_shell();
                for _ in 0..2 {
                    shell.vm.push_toast(Toast {
                        kind: ToastKind::Error,
                        message: "Couldn't reach YouTube.".into(),
                        ..Toast::default()
                    });
                }
                app.shell = Some(shell);
                app.settings_view = Some(settings_view(UiPlatform::Windows));
                app.settings_state.active_tab = SettingsTab::Playback;
            }
            "shell-launch" | "shell-restored" => {
                let mut shell = demo_shell();
                // What the player bar gets at launch, before the host runs.
                let state = if screen == "shell-restored" {
                    PlayerState { track_state: VideoState::Paused, volume: 62, ..playing_state() }
                } else {
                    PlayerState::default()
                };
                shell.vm.apply_event(UiEvent::PlayerState(Box::new(state)));
                shell.vm.apply_event(UiEvent::PlayerAvailability(PlayerAvailability::Idle));
                app.shell = Some(shell);
            }
            "settings-modal" => {
                app.shell = Some(demo_shell());
                app.settings_view = Some(settings_view(UiPlatform::Windows));
                app.settings_state.active_tab = SettingsTab::General;
            }
            "shell-home"
            | "shell-playing"
            | "shell-collapsed"
            | "shell-offline"
            | "shell-toasts"
            | "shell-unresponsive"
            | "shell-native"
            | "shell-expired"
            | "shell-fullscreen"
            | "shell-account-menu"
            | "shell-sign-out-confirm"
            | "shell-account-checking"
            | "shell-account-unconfirmed"
            | "shell-account-context-invalid" => {
                let mut shell = demo_shell();
                match screen.as_str() {
                    "shell-playing" => {
                        shell.vm.apply_event(UiEvent::PlayerState(Box::new(playing_state())));
                        shell
                            .vm
                            .apply_event(UiEvent::PlayerAvailability(PlayerAvailability::Running));
                        shell.vm.apply_event(UiEvent::WindowState(WindowState {
                            maximized: false,
                            focused: true,
                            fullscreen: false,
                            always_on_top: false,
                        }));
                    }
                    "shell-collapsed" => shell.sidebar_collapsed = true,
                    "shell-offline" => {
                        shell.vm.apply_event(UiEvent::PlayerAvailability(
                            PlayerAvailability::Unavailable {
                                reason: "Playback stopped unexpectedly".into(),
                            },
                        ));
                        shell.offline = Some(OfflineView::default());
                    }
                    "shell-toasts" => {
                        shell.vm.push_toast(Toast {
                            kind: ToastKind::Success,
                            message: "Settings saved".into(),
                            ..Toast::default()
                        });
                        shell.vm.push_toast(Toast {
                            kind: ToastKind::Info,
                            message: "Playback is starting…".into(),
                            ..Toast::default()
                        });
                        shell.vm.push_toast(Toast {
                            kind: ToastKind::Warning,
                            message: "Companion server started on the local network".into(),
                            ..Toast::default()
                        });
                        shell.vm.push_toast(Toast {
                            kind: ToastKind::Error,
                            message: "Could not add the track to the playlist".into(),
                            ..Toast::default()
                        });
                        shell.update_ready = true;
                        shell.vm.apply_event(UiEvent::WindowState(WindowState {
                            maximized: true,
                            focused: true,
                            fullscreen: false,
                            always_on_top: false,
                        }));
                    }
                    "shell-unresponsive" => {
                        shell.unresponsive = true;
                        shell.update_ready = true;
                    }
                    "shell-native" => {
                        shell.native_decorations = true;
                    }
                    "shell-expired" => {
                        shell.vm.apply_event(UiEvent::Account(ytm_api::AccountState::Expired));
                    }
                    "shell-fullscreen" => {
                        shell.vm.apply_event(UiEvent::WindowState(WindowState {
                            maximized: false,
                            focused: true,
                            fullscreen: true,
                            always_on_top: false,
                        }));
                    }
                    "shell-account-menu" => shell.set_account_menu_open(true),
                    "shell-sign-out-confirm" => shell.set_sign_out_confirmation(true),
                    "shell-account-checking" => {
                        shell.vm.apply_event(UiEvent::AccountStatus {
                            checking: true,
                            unconfirmed: false,
                            context_invalid: false,
                        });
                    }
                    "shell-account-unconfirmed" => {
                        shell.vm.apply_event(UiEvent::AccountStatus {
                            checking: false,
                            unconfirmed: true,
                            context_invalid: false,
                        });
                    }
                    "shell-account-context-invalid" => {
                        shell.vm.apply_event(UiEvent::AccountStatus {
                            checking: false,
                            unconfirmed: false,
                            context_invalid: true,
                        });
                    }
                    _ => {}
                }
                app.shell = Some(shell);
            }
            "settings-general" | "settings-restart-banner" => {
                app.settings_view = Some(settings_view(UiPlatform::Linux));
                app.settings_state.active_tab = SettingsTab::General;
                if screen == "settings-restart-banner" {
                    app.settings_state.restart_banner = true;
                }
            }
            // The Graphics row exists only on Windows.
            "settings-general-windows" => {
                app.settings_view = Some(settings_view(UiPlatform::Windows));
                app.settings_state.active_tab = SettingsTab::General;
            }
            "settings-general-mac" => {
                let view = settings_view(UiPlatform::MacOs);
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::General;
            }
            "stress-settings-audio" | "stress-settings-audio-fallback" => {
                let mut view = settings_view(UiPlatform::Windows);
                view.audio.now_playing = Some("Opus · 141 kbps · 48 kHz".into());
                if app.screen == "stress-settings-audio-fallback" {
                    view.audio.level = "data-saver".into();
                    view.audio.format = "aac".into();
                    view.audio.premium_streams_available = true;
                    view.audio.premium = true;
                    view.audio.can_apply_now = true;
                    view.audio.note =
                        Some("AAC isn't offered for this song, so it plays in Opus.".into());
                }
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Playback;
            }
            name if name.starts_with("premium-") => {
                let mut view = settings_view(UiPlatform::Windows);
                view.audio.premium_streams_available = true;
                view.audio.premium_signed_in = true;
                view.audio.premium = !matches!(name, "premium-off" | "premium-warning");
                let status = match name {
                    "premium-preparing" => {
                        "Preparing, about 15 seconds once per YouTube player update."
                    }
                    "premium-not-offered" => "YouTube offers no higher quality for this song.",
                    "premium-active" => "Active.",
                    "premium-turned-off" => {
                        "Turned off until you restart: the media server refused the Premium address."
                    }
                    _ => "Off.",
                };
                view.audio.premium_status = status.into();
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Playback;
            }
            "settings-playback" => {
                app.settings_view = Some(settings_view(UiPlatform::Linux));
                app.settings_state.active_tab = SettingsTab::Playback;
            }
            "settings-integrations" => {
                app.settings_view = Some(settings_view(UiPlatform::Linux));
                app.settings_state.active_tab = SettingsTab::Integrations;
            }
            "settings-integrations-running" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.companion_server_enabled = true;
                view.companion_status = CompanionUiStatus::Running {
                    http_addr: "0.0.0.0:9863".into(),
                    mdns: MdnsUiStatus::Running,
                };
                view.companion_auth_window_enabled = true;
                view.companion_tokens = vec![
                    CompanionTokenView {
                        app_id: "phone-remote-linux".into(),
                        app_name: "Phone Remote".into(),
                        app_version: "1.4.2".into(),
                    },
                    CompanionTokenView {
                        app_id: "living-room-tablet".into(),
                        app_name: "Living Room Tablet".into(),
                        app_version: "0.9.0".into(),
                    },
                    CompanionTokenView {
                        app_id: "untrusted".into(),
                        app_name: "\u{202E}evil\u{0007} app".into(),
                        app_version: "6.6.6".into(),
                    },
                ];
                view.discord_presence_enabled = true;
                view.discord_connection_failed = true;
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Integrations;
            }
            "settings-integrations-mdns-failed" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.companion_server_enabled = true;
                view.companion_status = CompanionUiStatus::Running {
                    http_addr: "0.0.0.0:9863".into(),
                    mdns: MdnsUiStatus::Failed {
                        error: "cannot bind multicast socket 224.0.0.251:5353 (Permission denied)"
                            .into(),
                    },
                };
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Integrations;
            }
            "settings-integrations-failed" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.companion_server_enabled = true;
                view.companion_status = CompanionUiStatus::Failed {
                    error: "Address already in use (os error 98)".into(),
                };
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Integrations;
            }
            "settings-integrations-starting" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.companion_server_enabled = true;
                view.companion_status = CompanionUiStatus::Starting;
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Integrations;
            }
            "settings-integrations-lower" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.companion_server_enabled = true;
                view.companion_status = CompanionUiStatus::Running {
                    http_addr: "0.0.0.0:9863".into(),
                    mdns: MdnsUiStatus::Running,
                };
                view.companion_tokens = vec![CompanionTokenView {
                    app_id: "phone-remote-linux".into(),
                    app_name: "Phone Remote".into(),
                    app_version: "1.4.2".into(),
                }];
                view.discord_presence_enabled = true;
                view.discord_connection_failed = true;
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Integrations;
                app.settings_state.scroll_override = Some(100.0);
            }
            "settings-integrations-nosafe" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.safe_storage_available = false;
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Integrations;
            }
            "settings-integrations-mac" => {
                app.settings_view = Some(settings_view(UiPlatform::MacOs));
                app.settings_state.active_tab = SettingsTab::Integrations;
            }
            "settings-shortcuts" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.shortcuts[ShortcutSlot::PlayPause.index()] = "CmdOrCtrl+Alt+Space".into();
                view.shortcuts[ShortcutSlot::Next.index()] = "CmdOrCtrl+Right".into();
                view.shortcuts[ShortcutSlot::Previous.index()] = "CmdOrCtrl+Left".into();
                view.shortcuts[ShortcutSlot::ThumbsUp.index()] = "CmdOrCtrl+L".into();
                view.shortcuts[ShortcutSlot::VolumeUp.index()] = "CmdOrCtrl+Up".into();
                view.shortcuts[ShortcutSlot::ToggleRepeat.index()] = "CmdOrCtrl+R".into();
                view.shortcut_failures[ShortcutSlot::Next.index()] = Some(ShortcutFailureView {
                    kind: ShortcutFailureKind::Taken,
                    message: "'CmdOrCtrl+Right' is already taken by another application".into(),
                });
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Shortcuts;
            }
            "settings-shortcuts-wayland" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.shortcuts[ShortcutSlot::PlayPause.index()] = "CmdOrCtrl+Alt+Space".into();
                view.shortcut_backend_note = Some(
                    "Global shortcuts aren't available in this desktop session (Wayland). Use the app's own controls or sign in to an X11 session."
                        .into(),
                );
                view.shortcut_failures[ShortcutSlot::PlayPause.index()] =
                    Some(ShortcutFailureView {
                        kind: ShortcutFailureKind::Unsupported,
                        message: "Global shortcuts aren't available in this desktop session."
                            .into(),
                    });
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Shortcuts;
            }
            "settings-shortcuts-conflict" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.shortcuts[ShortcutSlot::PlayPause.index()] = "CmdOrCtrl+Space".into();
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Shortcuts;
                app.settings_state.editing_shortcut = Some(ShortcutSlot::Next);
                app.settings_state.recorder_message = Some(ShortcutRecorderMessage {
                    kind: ShortcutRecorderMessageKind::Conflict,
                    text: "This shortcut is already assigned to Play/Pause.".into(),
                });
            }
            "settings-shortcuts-unsupported" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.shortcuts[ShortcutSlot::PlayPause.index()] = "CmdOrCtrl+Alt+Space".into();
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Shortcuts;
                app.settings_state.editing_shortcut = Some(ShortcutSlot::VolumeUp);
                app.settings_state.recorder_message = Some(ShortcutRecorderMessage {
                    kind: ShortcutRecorderMessageKind::Unsupported,
                    text:
                        "That key can't be used: Tab. Modifier-only keys, Tab and media keys can't be bound."
                            .into(),
                });
            }
            "settings-about-disabled" => {
                app.settings_view = Some(settings_view(UiPlatform::Linux));
                app.settings_state.active_tab = SettingsTab::About;
            }
            "settings-about-checking"
            | "settings-about-available"
            | "settings-about-notavailable"
            | "settings-about-downloaded"
            | "settings-about-error"
            | "settings-about-platform" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.update_disabled_reason = match screen.as_str() {
                    "settings-about-platform" => Some("unsupported platform: linux".into()),
                    _ => None,
                };
                view.update_state = match screen.as_str() {
                    "settings-about-checking" => UpdateViewState::Checking,
                    "settings-about-available" => UpdateViewState::Available,
                    "settings-about-notavailable" => UpdateViewState::NotAvailable,
                    "settings-about-downloaded" => UpdateViewState::Downloaded,
                    "settings-about-error" => UpdateViewState::Error,
                    _ => UpdateViewState::Idle,
                };
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::About;
            }
            "authorize" => {
                app.authorize = Some(AuthorizeRequestView {
                    request_id: "req-1".into(),
                    app_name: "Living Room Remote".into(),
                    code: "0427".into(),
                    seconds_remaining: Some(30),
                });
            }
            "authorize-timeout" => {
                app.authorize = Some(AuthorizeRequestView {
                    request_id: "req-2".into(),
                    app_name: "\u{202E}Evil\u{0007} Remote Controller Application With A Long Name"
                        .into(),
                    code: "9863".into(),
                    seconds_remaining: Some(9),
                });
            }
            "miniplayer" => {
                app.miniplayer = Some(MiniplayerView {
                    thumbnail_url: Some(MINIPLAYER_FIXTURE_ART.to_owned()),
                    ..MiniplayerView::default()
                });
            }
            "miniplayer-empty" => {
                app.miniplayer = Some(MiniplayerView {
                    title: None,
                    author: None,
                    thumbnail_url: None,
                    track_state: PlaybackStateView::Unknown,
                    ..Default::default()
                });
            }
            "miniplayer-wayland" => {
                app.miniplayer = Some(MiniplayerView {
                    thumbnail_url: Some(MINIPLAYER_FIXTURE_ART.to_owned()),
                    wayland: true,
                    pinned: false,
                    track_state: PlaybackStateView::Buffering,
                    volume: 35,
                    repeat_mode: RepeatModeView::One,
                    ..Default::default()
                });
            }
            "changelog" => {
                app.changelog = ChangelogView {
                    version: "v2.1.0".into(),
                    notes: "# What's new\n\nThis release moves the app to a native egui shell with a **separate player host** process.\n\n- Faster launch: the window maps before the network is touched\n- Settings window rewritten with [documentation](https://example.com/)\n\n## Fixes\n\n- Volume steps clamp at 0 and 100\n- Companion server reports mDNS failures\n\n```\nconfig.json keeps your settings\n```\n\nSee https://example.com/changes for the full changelog.\n".into(),
                };
            }
            "updater-checking" => app.updater = Some(UpdateWindowView::Checking),
            "updater-noupdates" => app.updater = Some(UpdateWindowView::NoUpdates),
            "updater-downloading" => app.updater = Some(UpdateWindowView::Downloading),
            "updater-restarting" => app.updater = Some(UpdateWindowView::Restarting),
            "updater-error" => app.updater = Some(UpdateWindowView::Error),
            "updater-notconfigured" => {
                app.updater = Some(UpdateWindowView::NotConfigured(
                    "This build was made without an update server, so it can't check for updates."
                        .into(),
                ));
            }
            "crash" => app.crash = Some(CrashView::default()),
            "crash-dev" => {
                app.crash = Some(CrashView { dev_build: true, ..Default::default() });
            }
            "offline" => {}
            "import-ask" => {
                app.import = ImportDialogView {
                    kind: ImportDialogKind::Ask,
                    preview_keys: vec![
                        "settings-companion-server".into(),
                        "settings-continue-where-left-of".into(),
                        "settings-page-zoom".into(),
                        "settings-accelerators.media-play-pause".into(),
                    ],
                };
            }
            "import-success" => {
                app.import =
                    ImportDialogView { kind: ImportDialogKind::Success, preview_keys: Vec::new() };
            }
            "import-failed" => {
                app.import = ImportDialogView {
                    kind: ImportDialogKind::Failed {
                        detail: "settings-page-zoom: should be a whole number from 30 to 300"
                            .into(),
                    },
                    preview_keys: Vec::new(),
                };
            }
            "integration-error" => {}
            "stress-shell-long" => {
                let mut shell = demo_shell();
                let mut state = playing_state();
                let title = "夜明けのすべて — A Very Long Song Title That Keeps Going And Going (Extended Mix) 🎧";
                let author = "أحمد بن علي • 田中太郎 • Super Long Artist Collective";
                if let Some(track) = state.track.as_mut() {
                    track.title = title.into();
                    track.author = author.into();
                }
                if let Some(item) = state.queue.as_mut().and_then(|q| q.items.first_mut()) {
                    item.title = title.into();
                    item.author = author.into();
                }
                shell.vm.apply_event(UiEvent::PlayerState(Box::new(state)));
                shell.vm.apply_event(UiEvent::PlayerAvailability(PlayerAvailability::Running));
                shell.vm.apply_event(UiEvent::WindowState(WindowState {
                    maximized: false,
                    focused: true,
                    fullscreen: false,
                    always_on_top: false,
                }));
                shell.vm.apply_event(UiEvent::Account(ytm_api::AccountState::SignedIn(
                    ytm_api::AccountProfile {
                        name: "أحمد بن علي • 田中太郎 • 🎧 Very Long Listener Name".into(),
                        handle: None,
                        channel_id: None,
                        datasync_id: None,
                        avatar: None,
                        is_premium: true,
                        membership_unknown: false,
                    },
                )));
                app.shell = Some(shell);
            }
            "stress-toasts" => {
                let mut shell = demo_shell();
                for (kind, message) in [
                    (ToastKind::Success, "Settings saved".to_string()),
                    (ToastKind::Info, "Playback is starting…".to_string()),
                    (
                        ToastKind::Warning,
                        "Companion server is reachable from other devices on your local network."
                            .to_string(),
                    ),
                    (
                        ToastKind::Error,
                        "Couldn't add the track to the playlist. Try again.".to_string(),
                    ),
                    (
                        ToastKind::Info,
                        "夜明けのすべて — 再生を開始しました • تم تحديث قائمة الانتظار 🎧"
                            .to_string(),
                    ),
                ] {
                    shell.vm.push_toast(Toast { kind, message, ..Toast::default() });
                }
                build_long_title_shell(&mut shell);
                app.shell = Some(shell);
            }
            "stress-settings-many-apps" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.companion_server_enabled = true;
                view.companion_status = CompanionUiStatus::Running {
                    http_addr: "0.0.0.0:9863".into(),
                    mdns: MdnsUiStatus::Running,
                };
                view.companion_auth_window_enabled = true;
                view.companion_tokens = vec![
                    CompanionTokenView {
                        app_id: "remote-app-iphone-with-a-very-long-identifier-0001".into(),
                        app_name: "أحمد بن علي • تطبيق التحكم في الغرفة".into(),
                        app_version: "2026.12.1-beta+arm64".into(),
                    },
                    CompanionTokenView {
                        app_id: "remote-app-tablet-0002".into(),
                        app_name: "リビングのタブレット".into(),
                        app_version: "1.4.2".into(),
                    },
                    CompanionTokenView {
                        app_id: "party-remote-0003".into(),
                        app_name: "🎵 Party Remote 🎉".into(),
                        app_version: "0.9.0".into(),
                    },
                    CompanionTokenView {
                        app_id: "untrusted".into(),
                        app_name: "\u{202E}evil\u{0007} app".into(),
                        app_version: "6.6.6".into(),
                    },
                ];
                for index in 0..6 {
                    view.companion_tokens.push(CompanionTokenView {
                        app_id: format!("extra-device-{index:04}"),
                        app_name: format!("Extra Device {index} With A Longer Friendly Name"),
                        app_version: format!("2.{index}.0"),
                    });
                }
                view.discord_presence_enabled = true;
                view.discord_connection_failed = true;
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Integrations;
                app.settings_state.scroll_override = Some(130.0);
            }
            "stress-authorize" => {
                app.authorize = Some(AuthorizeRequestView {
                    request_id: "stress".into(),
                    app_name: "أحمد بن علي • 田中太郎 • 🎧 Very Long Remote Controller App Name That Keeps Going".into(),
                    code: "0427".into(),
                    seconds_remaining: Some(30),
                });
            }
            "stress-settings-reasons-general" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.hide_to_tray_on_close_disabled_reason =
                    Some("Not available in this version: closing the window always quits.".into());
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::General;
            }
            "stress-settings-reasons-playback" => {
                let mut view = settings_view(UiPlatform::Linux);
                view.continue_where_left_off_paused_disabled_reason = Some(
                    "Not available in this version; YouTube Music decides whether playback starts paused."
                        .into(),
                );
                app.settings_view = Some(view);
                app.settings_state.active_tab = SettingsTab::Playback;
            }
            "stress-miniplayer-long" => {
                app.miniplayer = Some(MiniplayerView {
                    title: Some("夜明けのすべて — A Very Long Song Title That Keeps Going (Extended Mix) 🎧".into()),
                    author: Some("أحمد بن علي • 田中太郎 • Super Long Artist Collective".into()),
                    thumbnail_url: Some(MINIPLAYER_FIXTURE_ART.to_owned()),
                    art_seed: 0x5eed_1234,
                    track_state: PlaybackStateView::Playing,
                    duration_secs: 243.0,
                    progress_secs: 92.0,
                    volume: 70,
                    muted: false,
                    repeat_mode: RepeatModeView::None,
                    pinned: true,
                    wayland: false,
                });
            }
            other => panic!("unknown screen {other}"),
        }
        app
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        if !self.avatar_ready
            && let Some(shell) = &mut self.shell
        {
            preload_avatar(shell, ui.ctx());
            self.avatar_ready = true;
        }
        self.tokens.apply_egui(ui.ctx());
        let screen = self.screen.clone();
        match screen.as_str() {
            "settings-modal" | "settings-modal-toasts" => {
                if let Some(shell) = self.shell.as_mut() {
                    let _ = shell.show(ui);
                }
                if let Some(view) = self.settings_view.clone() {
                    let full = ui.ctx().viewport_rect();
                    let player_h = ytm_ui::widgets::player_bar::PLAYER_BAR_HEIGHT;
                    let dim = egui::Rect::from_min_max(
                        full.min,
                        egui::pos2(full.right(), (full.bottom() - player_h).max(full.top())),
                    );
                    let _ = show_settings_modal(
                        ui.ctx(),
                        &self.tokens,
                        &mut self.settings_state,
                        &view,
                        dim,
                    );
                }
            }
            s if s.starts_with("shell-")
                || s.starts_with("app-")
                || s == "stress-shell-long"
                || s == "stress-toasts" =>
            {
                if let Some(shell) = self.shell.as_mut() {
                    let _ = shell.show(ui);
                    let _ = UiAction::Refresh;
                }
            }
            s if s.starts_with("settings-") => {
                if let Some(view) = self.settings_view.clone() {
                    let _ = show_settings(ui, &self.tokens, &mut self.settings_state, &view);
                }
            }
            "authorize" | "authorize-timeout" | "stress-authorize" => {
                if let Some(view) = &self.authorize {
                    let _ = dialog_screen(ui, &self.tokens, "shot-authorize", 640.0, |ui| {
                        show_authorize(ui, &self.tokens, view)
                    });
                }
            }
            "miniplayer" | "miniplayer-empty" | "miniplayer-wayland" | "stress-miniplayer-long" => {
                if !self.artwork_ready {
                    self.artwork.preload(
                        ui.ctx(),
                        MINIPLAYER_FIXTURE_ART,
                        fixture_thumbnail_image(),
                    );
                    self.artwork_ready = true;
                }
                if let Some(view) = &self.miniplayer {
                    let _ = show_miniplayer_with_artwork(ui, &self.tokens, view, &mut self.artwork);
                }
            }
            "changelog" => {
                let _ = show_changelog(ui, &self.tokens, &self.changelog);
            }
            "updater-checking"
            | "updater-noupdates"
            | "updater-downloading"
            | "updater-restarting"
            | "updater-error"
            | "updater-notconfigured" => {
                if let Some(view) = &self.updater {
                    show_updater(ui, &self.tokens, view);
                }
            }
            "stress-settings-many-apps"
            | "stress-settings-reasons-general"
            | "stress-settings-reasons-playback"
            | "stress-settings-audio"
            | "stress-settings-audio-fallback"
            | "premium-off"
            | "premium-warning"
            | "premium-preparing"
            | "premium-not-offered"
            | "premium-active"
            | "premium-turned-off" => {
                if self.screen == "premium-warning" {
                    ask_premium_warning(ui.ctx());
                }
                if let Some(view) = self.settings_view.clone() {
                    let _ = show_settings(ui, &self.tokens, &mut self.settings_state, &view);
                }
            }
            "import-ask" | "import-success" | "import-failed" => {
                let _ = dialog_screen(ui, &self.tokens, "shot-import", 560.0, |ui| {
                    show_import_dialog(ui, &self.tokens, &self.import)
                });
            }
            "crash" | "crash-dev" => {
                if let Some(view) = &self.crash {
                    let _ = show_crash(ui, &self.tokens, view);
                }
            }
            "offline" => {
                let _ = show_offline(ui, &self.tokens, &self.offline);
            }
            "integration-error" => {
                let _ = dialog_screen(ui, &self.tokens, "shot-integration-error", 520.0, |ui| {
                    show_integration_error(ui, &self.tokens, &self.integration_error)
                });
            }
            _ => {
                ui.label(RichText::new("unknown screen").color(Color32::RED));
            }
        }
    }
}

impl eframe::App for ShotApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.tokens.background.to_color32().to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.hover.is_some() && self.strip.is_none() {
            // The picture is taken at once: hover states must not be mid-fade.
            ui.ctx().all_styles_mut(|style| style.animation_time = 0.0);
            ui.style_mut().animation_time = 0.0;
            ui.ctx().all_styles_mut(|style| {
                style.interaction.tooltip_delay = 0.0;
                style.interaction.show_tooltips_only_when_still = false;
            });
        }
        // A picture is taken at once; a window left open behaves as the app.
        if (self.screen.starts_with("app-load-") || self.screen.starts_with("app-startup"))
            && std::env::var_os("EFRAME_SCREENSHOT_TO").is_some()
        {
            ytm_ui::widgets::skeleton::set_immediate(ui.ctx());
        }
        self.draw(ui);
        if let Some(strip) = &mut self.strip {
            strip.step(ui, self.shell.as_mut());
        }
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        // A strip runs on its own clock, so its frames are even.
        if let Some(strip) = &self.strip {
            input.time = Some(f64::from(strip.frame) / 60.0);
        }
        let waiting = self.strip.as_ref().is_some_and(|strip| strip.frame < STRIP_START);
        if let Some(at) = self.hover.filter(|_| !waiting) {
            input.events.push(egui::Event::PointerMoved(at));
        }
    }
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let screen = parse_arg(&args, "--screen").unwrap_or_else(|| "shell-home".to_string());
    let width: f32 = parse_arg(&args, "--width").and_then(|v| v.parse().ok()).unwrap_or(1280.0);
    let height: f32 = parse_arg(&args, "--height").and_then(|v| v.parse().ok()).unwrap_or(800.0);
    let scale: f32 = parse_arg(&args, "--scale")
        .and_then(|v| v.parse().ok())
        .filter(|s: &f32| *s > 0.0)
        .unwrap_or(1.0);
    // `--hover x,y`: where the pointer rests, in points.
    let hover = parse_arg(&args, "--hover").and_then(|v| {
        let (x, y) = v.split_once(',')?;
        Some(egui::pos2(x.parse().ok()?, y.parse().ok()?))
    });
    let strip =
        parse_arg(&args, "--motion").zip(parse_arg(&args, "--strip")).map(|(motion, out)| {
            let parts: Vec<f32> = parse_arg(&args, "--crop")
                .map(|v| v.split(',').filter_map(|n| n.parse().ok()).collect())
                .unwrap_or_default();
            let crop = match parts[..] {
                [x, y, w, h] => egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h)),
                _ => egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height)),
            };
            Strip { motion, out, crop, frame: 0, shots: Vec::new(), inbox: Inbox::default() }
        });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([width, height])
            .with_min_inner_size([width.min(320.0), height.min(240.0)])
            .with_title(format!("ytm-ui-shots {screen}"))
            .with_decorations(false)
            .with_resizable(false),
        renderer: eframe::Renderer::Glow,
        persist_window: false,
        ..Default::default()
    };
    let screen_clone = screen.clone();
    eframe::run_native(
        "ytm-ui-shots",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_zoom_factor(scale);
            let mut app = ShotApp::new(screen_clone);
            app.hover = hover;
            app.strip = strip;
            // Same switch the app reads: YTM_UI_HIGH_CONTRAST=1.
            if ytm_os::prefers_high_contrast() {
                app.tokens = app.tokens.with_high_contrast(true);
                if let Some(shell) = &mut app.shell {
                    shell.vm.set_high_contrast(true);
                }
            }
            Ok(Box::new(app))
        }),
    )
}
