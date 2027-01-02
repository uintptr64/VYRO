//! Offline demo harness for pages/widgets: screenshots, frame-time benchmarks,
//! idle repaint checks and process memory read-back.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use ytm_ui::widgets::paint::{Backdrop, chrome_fill};

use egui::{Color32, CornerRadius, RichText, Sense, Ui, Vec2, WidgetInfo, accesskit::Role, vec2};
use ytm_api::testing::block_on;
use ytm_api::{
    AccountState, AlbumPage, ApiError, Artwork, Cancellation, DemoApi, HomePage, LibraryPage,
    LibrarySection, LikeState, LikeTarget, LyricsLink, MediaItem, MusicApi, SearchFilter,
    Track as ApiTrack,
};
use ytm_core::{
    Album, LikeStatus, PlayerState, Queue, QueueItem, RepeatMode, Track as CoreTrack, VideoState,
    VideoType,
};
use ytm_lyrics::{LyricLine, PlainLyrics, TimedLyrics};

use ytm_ui::pages::home_demo::demo_home;
use ytm_ui::pages::{self, PagesState};
use ytm_ui::route::{ContentState, LoadState, LoadedPage, Route};
use ytm_ui::theme::ThemeTokens;
use ytm_ui::view_model::HomeVm;
use ytm_ui::view_model::{PlayerAvailability, ViewModel};
use ytm_ui::widgets::add_to_playlist::{PlaylistChoice, PlaylistDialogTarget};
use ytm_ui::widgets::bidi::display_text;
use ytm_ui::widgets::controls::{badge, icon_button};
use ytm_ui::widgets::fonts::{ensure_all, ensure_for_texts};
use ytm_ui::widgets::icons::{Icon, paint_icon};
use ytm_ui::widgets::player_bar::{PLAYER_BAR_HEIGHT, PlayerBarState, show_player_bar};
use ytm_ui::widgets::style::{
    accent_text, muted_text, paint_focus_ring, panel_frame, selection_fill, text_color,
};
use ytm_ui::{UiAction, UiEvent};

/// Parsed command-line options for the demo harness.
#[derive(Debug, Clone)]
pub struct DemoConfig {
    /// Named page/state fixture.
    pub page: String,
    /// PNG output path (screenshot mode).
    pub out: Option<PathBuf>,
    /// Window width in pixels.
    pub width: u32,
    /// Window height in pixels.
    pub height: u32,
    /// Continuous frame-time benchmark frame count.
    pub bench: Option<usize>,
    /// Run the 2 s idle repaint check.
    pub idle_check: bool,
    /// Render 8 frames, print stats, release resources into a hidden state,
    /// run blank frames, print stats again and exit.
    pub hidden_check: bool,
    /// Print process memory stats and exit (unless combined with a mode).
    pub stats: bool,
    /// Pixels-per-point scale for crispness screenshots (1.0 default).
    pub scale: f32,
    /// High Contrast tokens.
    pub high_contrast: bool,
    /// Where the pointer rests, for screenshots of hover states.
    pub hover: Option<(f32, f32)>,
}

impl Default for DemoConfig {
    fn default() -> Self {
        Self {
            page: "home".to_owned(),
            out: None,
            width: 1280,
            height: 800,
            bench: None,
            idle_check: false,
            hidden_check: false,
            stats: false,
            scale: 1.0,
            high_contrast: false,
            hover: None,
        }
    }
}

/// Parses CLI flags (`--page`, `--out`, `--size`, `--bench`,
/// `--idle-check`, `--stats`).
pub fn parse_args() -> DemoConfig {
    let mut config = DemoConfig::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--page" => {
                if let Some(value) = args.get(index + 1) {
                    config.page = value.clone();
                    index += 1;
                }
            }
            "--out" => {
                if let Some(value) = args.get(index + 1) {
                    config.out = Some(PathBuf::from(value));
                    index += 1;
                }
            }
            "--size" => {
                if let Some(value) = args.get(index + 1) {
                    if let Some((w, h)) = value.split_once('x')
                        && let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>())
                    {
                        config.width = w;
                        config.height = h;
                    }
                    index += 1;
                }
            }
            "--bench" => {
                if let Some(value) = args.get(index + 1) {
                    if let Ok(frames) = value.parse::<usize>() {
                        config.bench = Some(frames);
                    }
                    index += 1;
                }
            }
            "--idle-check" => config.idle_check = true,
            "--hidden-check" => config.hidden_check = true,
            "--hc" => config.high_contrast = true,
            "--stats" => config.stats = true,
            "--hover" => {
                if let Some((x, y)) = args.get(index + 1).and_then(|value| value.split_once(','))
                    && let (Ok(x), Ok(y)) = (x.parse(), y.parse())
                {
                    config.hover = Some((x, y));
                    index += 1;
                }
            }
            "--scale" => {
                if let Some(value) = args.get(index + 1) {
                    if let Ok(scale) = value.parse::<f32>() {
                        config.scale = scale.clamp(1.0, 3.0);
                    }
                    index += 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    config
}

/// Entry point used by `demo_bin.rs`.
pub fn main() {
    let config = parse_args();
    let width = config.width as f32 * config.scale;
    let height = config.height as f32 * config.scale;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([width, height])
            .with_min_inner_size([640.0, 480.0])
            .with_decorations(false)
            .with_position([0.0, 0.0])
            .with_title("ytm-pages-demo"),
        renderer: eframe::Renderer::Glow,
        persist_window: false,
        ..Default::default()
    };
    let app_config = config.clone();
    let result = eframe::run_native(
        "ytm-pages-demo",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_pixels_per_point(app_config.scale);
            ytm_ui::widgets::fonts::configure_text_options(&cc.egui_ctx);
            Ok(Box::new(DemoApp::new(&cc.egui_ctx, app_config)))
        }),
    );
    if let Err(error) = result {
        eprintln!("ytm-pages-demo: {error}");
        std::process::exit(1);
    }
}

struct CaptureState {
    out: PathBuf,
    frame: u32,
    requested: bool,
    done: Arc<AtomicBool>,
}

struct BenchState {
    target: usize,
    ticks: usize,
    last: Option<Instant>,
    intervals: Vec<f64>,
    builds: Vec<f64>,
}

struct IdleState {
    phase: u8,
    scheduled_at: Instant,
    frames_after: usize,
}

struct HiddenState {
    phase: u8,
}

pub(crate) struct DemoApp {
    api: DemoApi,
    vm: ViewModel,
    pages: PagesState,
    player_bar: PlayerBarState,
    fonts_page: bool,
    config: DemoConfig,
    capture: Option<CaptureState>,
    bench: Option<BenchState>,
    idle: Option<IdleState>,
    hidden: Option<HiddenState>,
    stats_printed: bool,
    backdrop: Backdrop,
    finished: bool,
    now: f64,
    frame: u32,
}

impl DemoApp {
    pub(crate) fn new(ctx: &egui::Context, config: DemoConfig) -> Self {
        let (api, vm, mut pages, mut player_bar, fonts_page) = build_fixture(&config);
        vm.theme.apply_egui(ctx);
        let capture = config.out.as_ref().map(|out| CaptureState {
            out: out.clone(),
            frame: 0,
            requested: false,
            done: Arc::new(AtomicBool::new(false)),
        });
        let bench = config.bench.map(|target| BenchState {
            target,
            ticks: 0,
            last: None,
            intervals: Vec::new(),
            builds: Vec::new(),
        });
        let idle = config.idle_check.then_some(IdleState {
            phase: 0,
            scheduled_at: Instant::now(),
            frames_after: 0,
        });
        let hidden = config.hidden_check.then_some(HiddenState { phase: 0 });
        pages.set_artwork_budget_for_window(config.width, config.height);
        player_bar.images.set_memory_budget_for_window(config.width, config.height);
        // The fonts page must not wait for a title change to load fallbacks.
        if fonts_page {
            ensure_all(ctx, &mut pages.fonts);
        }
        Self {
            api,
            vm,
            pages,
            player_bar,
            fonts_page,
            config,
            capture,
            bench,
            idle,
            hidden,
            stats_printed: false,
            backdrop: Backdrop::default(),
            finished: false,
            now: 0.0,
            frame: 0,
        }
    }

    fn title_bar(&mut self, ui: &mut Ui, tokens: &ThemeTokens, actions: &mut Vec<UiAction>) {
        let surface = tokens.surface.to_color32();
        ui.horizontal_centered(|ui| {
            let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
            ui.painter().circle_filled(logo_rect.center(), 7.5, tokens.accent.to_color32());
            ui.label(RichText::new("Vyro").strong().size(15.0).color(text_color(tokens, surface)));
            ui.add_space(8.0);
            let can_back = self.vm.history.can_back();
            let back = icon_button(ui, tokens, Icon::ChevronLeft, "Back", false, can_back, 30.0);
            if back.clicked() {
                actions.push(UiAction::Back);
            }
            let can_forward = self.vm.history.can_forward();
            let forward =
                icon_button(ui, tokens, Icon::ChevronRight, "Forward", false, can_forward, 30.0);
            if forward.clicked() {
                actions.push(UiAction::Forward);
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(self.vm.route.title()).size(12.5).color(muted_text(tokens, surface)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let _ = icon_button(ui, tokens, Icon::Close, "Close window", false, true, 32.0);
                let _ =
                    icon_button(ui, tokens, Icon::Maximize, "Maximize window", false, true, 32.0);
                let _ =
                    icon_button(ui, tokens, Icon::Minimize, "Minimize window", false, true, 32.0);
                ui.add_space(6.0);
                let account_name = match &self.vm.account {
                    AccountState::SignedIn(profile) => profile.name.as_str(),
                    AccountState::SignedOut => "Signed out",
                    AccountState::Expired => "Session expired",
                };
                ui.label(
                    RichText::new(display_text(account_name).as_ref())
                        .size(12.0)
                        .color(text_color(tokens, surface)),
                );
                let _ = badge(ui, tokens, "DEMO", Some(tokens.accent.to_color32()));
            });
        });
    }

    fn sidebar(&mut self, ui: &mut Ui, tokens: &ThemeTokens, actions: &mut Vec<UiAction>) {
        let surface = tokens.surface.to_color32();
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add_space(4.0);
        ui.label(RichText::new("BROWSE").size(10.0).strong().color(muted_text(tokens, surface)));
        ui.add_space(2.0);
        let route = self.vm.route.clone();
        let browse = [
            (Icon::Home, "Home", Route::Home),
            (
                Icon::Search,
                "Search",
                Route::Search { query: "silver".to_owned(), filter: SearchFilter::All },
            ),
            (Icon::Library, "Library", Route::Library { section: LibrarySection::Songs }),
            (Icon::History, "History", Route::History),
            (Icon::Queue, "Queue", Route::Queue),
        ];
        for (icon, label, target) in browse {
            let active = route_matches(&route, &target);
            if nav_item(ui, tokens, icon, label, active) {
                actions.push(UiAction::Navigate(target));
            }
        }
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);
        ui.label(RichText::new("APP").size(10.0).strong().color(muted_text(tokens, surface)));
        ui.add_space(2.0);
        let mut app_items = vec![(Icon::Settings, "Settings", Route::Settings)];
        if matches!(self.vm.account, AccountState::SignedOut | AccountState::Expired) {
            app_items.push((Icon::Lock, "Sign in", Route::SignIn));
        }
        for (icon, label, target) in app_items {
            if nav_item(ui, tokens, icon, label, route_matches(&route, &target)) {
                actions.push(UiAction::Navigate(target));
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(4.0);
            ui.label(
                RichText::new("No network · generated art")
                    .size(10.5)
                    .color(muted_text(tokens, surface)),
            );
            ui.label(
                RichText::new("Offline DemoApi").size(11.5).color(muted_text(tokens, surface)),
            );
        });
    }

    fn fonts_content(&mut self, ui: &mut Ui, tokens: &ThemeTokens) {
        let samples = [
            ("Japanese", "夜に駆ける — YOASOBI", "さくら · 東京 · カタカナ"),
            ("Korean", "봄날 — 방탄소년단", "서울의 봄 · 음악"),
            ("Chinese", "晴天 — 周杰伦", "夜空中最亮的星"),
            ("Arabic", "مرحبا بالعالم", "موسيقى هادئة"),
            ("Hebrew", "שלום עולם — מוזיקה", "שירים לכולם · הלילה"),
            ("Emoji", "🎵 ✨ 🌙 🎧 ❤️ 🎶", "Playlist 🎸 Concert 🎤"),
            ("Mixed", "Tokyo 東京 · 서울 · القاهرة · 🎶", "Titles keep their full script"),
        ];
        ensure_for_texts(
            ui.ctx(),
            &mut self.pages.fonts,
            samples.iter().flat_map(|(_, headline, subline)| [*headline, *subline]),
        );
        let bg = tokens.background.to_color32();
        egui::ScrollArea::vertical().id_salt("fonts-demo-scroll").auto_shrink([false, false]).show(
            ui,
            |ui| {
                pages::common::page_header(
                    ui,
                    tokens,
                    "Typography",
                    Some("System fallback fonts loaded lazily — no large fonts bundled"),
                );
                ui.add_space(12.0);
                for (label, headline, subline) in samples {
                    panel_frame(tokens, 8).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(label)
                                .size(10.5)
                                .strong()
                                .color(muted_text(tokens, tokens.surface.to_color32())),
                        );
                        ui.label(
                            RichText::new(display_text(headline).as_ref())
                                .size(20.0)
                                .strong()
                                .color(text_color(tokens, tokens.surface.to_color32())),
                        );
                        ui.label(
                            RichText::new(display_text(subline).as_ref())
                                .size(12.5)
                                .color(muted_text(tokens, tokens.surface.to_color32())),
                        );
                    });
                    ui.add_space(6.0);
                }
                let _ = bg;
            },
        );
    }

    fn load_route(&mut self, route: Route) {
        let cancel = Cancellation::new();
        self.vm.navigate(route.clone());
        self.fetch_route_content(route, &cancel);
    }

    fn reload_current(&mut self) {
        let route = self.vm.route.clone();
        let cancel = Cancellation::new();
        self.vm.reload();
        self.fetch_route_content(route, &cancel);
    }

    fn fetch_route_content(&mut self, route: Route, cancel: &Cancellation) {
        match &route {
            Route::Home => match block_on(self.api.home(None, cancel)) {
                Ok(page) => self.vm.set_page(route, LoadedPage::Home(page)),
                Err(error) => self.vm.set_error(route, error),
            },
            Route::Explore => match block_on(self.api.explore(cancel)) {
                Ok(page) => self.vm.set_page(route, LoadedPage::Explore(page)),
                Err(error) => self.vm.set_error(route, error),
            },
            Route::ExploreDetail { browse_id, params, .. } => {
                match block_on(self.api.explore_detail(browse_id, params.as_deref(), cancel)) {
                    Ok(page) => self.vm.set_page(route, LoadedPage::Explore(page)),
                    Err(error) => self.vm.set_error(route, error),
                }
            }
            Route::Search { query, filter } => {
                self.pages.search.input = query.clone();
                self.pages.search.filter = *filter;
                self.pages.search.last_route_query = query.clone();
                self.pages.search.pending = None;
                if !query.trim().is_empty() {
                    match block_on(self.api.search(query, *filter, None, cancel)) {
                        Ok(page) => self.vm.set_page(route, LoadedPage::Search(page)),
                        Err(error) => self.vm.set_error(route, error),
                    }
                }
            }
            Route::Artist { id } => match block_on(self.api.artist(id, cancel)) {
                Ok(page) => self.vm.set_page(route, LoadedPage::Artist(page)),
                Err(error) => self.vm.set_error(route, error),
            },
            Route::Album { id } => match block_on(self.api.album(id, cancel)) {
                Ok(page) => self.vm.set_page(route, LoadedPage::Album(page)),
                Err(error) => self.vm.set_error(route, error),
            },
            Route::Playlist { id } => match block_on(self.api.playlist(id, None, cancel)) {
                Ok(page) => self.vm.set_page(route, LoadedPage::Playlist(page)),
                Err(error) => self.vm.set_error(route, error),
            },
            Route::Library { section } => {
                match block_on(self.api.library(*section, None, cancel)) {
                    Ok(page) => self.vm.set_page(route, LoadedPage::Library(page)),
                    Err(error) => self.vm.set_error(route, error),
                }
            }
            Route::History => match block_on(self.api.history(None, cancel)) {
                Ok(page) => self.vm.set_page(route, LoadedPage::History(page)),
                Err(error) => self.vm.set_error(route, error),
            },
            Route::Queue => match block_on(self.api.queue(None, None, None, cancel)) {
                Ok(page) => self.vm.set_page(route, LoadedPage::Queue(page)),
                Err(error) => self.vm.set_error(route, error),
            },
            Route::Lyrics { video_id } => match block_on(self.api.lyrics_link(video_id, cancel)) {
                Ok(link) => self.vm.set_page(route, LoadedPage::Lyrics(link)),
                Err(error) => self.vm.set_error(route, error),
            },
            Route::Settings | Route::SignIn => {}
        }
    }

    fn apply_actions(&mut self, actions: Vec<UiAction>) -> bool {
        let mut changed = false;
        for action in actions {
            changed |= self.apply_action(action);
        }
        changed
    }

    fn apply_action(&mut self, action: UiAction) -> bool {
        let cancel = Cancellation::new();
        match action {
            UiAction::Navigate(route) => {
                self.load_route(route);
                true
            }
            UiAction::PlayPlaylist { playlist_id } => {
                self.vm.library.playing_id = Some(playlist_id);
                true
            }
            UiAction::LoadSidebarPlaylists => false,
            UiAction::Back => {
                if self.vm.back().is_some() {
                    self.reload_current();
                    true
                } else {
                    false
                }
            }
            UiAction::Forward => {
                if self.vm.forward().is_some() {
                    self.reload_current();
                    true
                } else {
                    false
                }
            }
            UiAction::Refresh => {
                self.reload_current();
                true
            }
            UiAction::PlayPause => {
                let state = &mut self.vm.player.state;
                if state.track_state == VideoState::Playing {
                    state.track_state = VideoState::Paused;
                } else {
                    state.track_state = VideoState::Playing;
                }
                self.vm.player.availability = PlayerAvailability::Running;
                true
            }
            UiAction::Play => {
                let state = &mut self.vm.player.state;
                state.track_state = VideoState::Playing;
                true
            }
            UiAction::Pause => {
                self.vm.player.state.track_state = VideoState::Paused;
                true
            }
            UiAction::SeekTo(seconds) => {
                let state = &mut self.vm.player.state;
                let duration = state
                    .track
                    .as_ref()
                    .map(|track| f64::from(track.duration_seconds))
                    .unwrap_or(0.0);
                state.video_progress = seconds.clamp(0.0, duration.max(seconds.max(0.0)));
                true
            }
            UiAction::SetVolume(volume) => {
                self.vm.player.state.volume = volume.min(100);
                true
            }
            UiAction::SetPlaybackSpeed(speed) => {
                self.vm.player.speed = ytm_core::speed::clamp_playback_speed(speed);
                true
            }
            UiAction::ToggleMute => {
                self.vm.player.state.muted = !self.vm.player.state.muted;
                true
            }
            UiAction::ToggleShuffle => {
                if let Some(queue) = self.vm.player.state.queue.as_mut() {
                    queue.shuffle_enabled = !queue.shuffle_enabled;
                }
                true
            }
            UiAction::CycleRepeatMode => {
                if let Some(queue) = self.vm.player.state.queue.as_mut() {
                    queue.repeat_mode = queue.repeat_mode.cycle();
                }
                true
            }
            UiAction::Next | UiAction::Previous => {
                self.vm.player.state.video_progress = 0.0;
                true
            }
            UiAction::PlayTrack { video_id, playlist_id, queue_index, .. } => {
                let _ = queue_index;
                let found = find_track(&self.vm, &video_id);
                let track = found
                    .map(|track| api_to_core_track(&track))
                    .unwrap_or_else(|| core_track(&video_id, &video_id, "Demo Artist", 180));
                self.vm.player.state.track = Some(track);
                self.vm.player.state.video_progress = 0.0;
                self.vm.player.state.track_state = VideoState::Playing;
                self.vm.player.state.ad_playing = false;
                self.vm.player.state.playlist_id = playlist_id;
                self.vm.player.availability = PlayerAvailability::Running;
                self.player_bar.artwork_override = find_artwork(&self.vm, &video_id);
                true
            }
            UiAction::QueueAdd { video_id } => {
                if let Some(queue) = self.vm.player.state.queue.as_mut() {
                    queue.items.push(QueueItem::new(video_id, "Queued track"));
                }
                true
            }
            UiAction::QueueRemove { index } => {
                if let Some(queue) = self.vm.player.state.queue.as_mut()
                    && index < queue.items.len()
                {
                    queue.items.remove(index);
                }
                true
            }
            UiAction::QueueMove { from_index, to_index } => {
                if let Some(queue) = self.vm.player.state.queue.as_mut()
                    && from_index < queue.items.len()
                    && to_index < queue.items.len()
                {
                    let item = queue.items.remove(from_index);
                    queue.items.insert(to_index, item);
                }
                if let ContentState::Queue(LoadState::Ready(page)) = &mut self.vm.content
                    && from_index < page.up_next.len()
                    && to_index < page.up_next.len()
                {
                    let entry = page.up_next.remove(from_index);
                    page.up_next.insert(to_index, entry);
                }
                true
            }
            UiAction::ClearQueue => {
                if let Some(queue) = self.vm.player.state.queue.as_mut() {
                    let keep = if queue.items.is_empty() {
                        0
                    } else {
                        (queue.selected_item_index + 1).min(queue.items.len())
                    };
                    queue.items.truncate(keep);
                    queue.automix_items.clear();
                }
                if let ContentState::Queue(LoadState::Ready(page)) = &mut self.vm.content {
                    page.up_next.clear();
                    page.continuation = None;
                }
                true
            }
            UiAction::PlayNext { video_id, queue_index } => {
                if let Some(queue) = self.vm.player.state.queue.as_mut() {
                    let at = (queue.selected_item_index + 1).min(queue.items.len());
                    if let Some(index) = queue_index
                        && index < queue.items.len()
                        && queue.items[index].video_id == video_id
                    {
                        let item = queue.items.remove(index);
                        let to = at.min(queue.items.len());
                        queue.items.insert(to, item);
                    } else {
                        queue.items.insert(at, QueueItem::new(video_id, "Queued track"));
                    }
                }
                true
            }
            UiAction::UndoClearQueue
            | UiAction::SetNotInterested { .. }
            | UiAction::UndoNotInterested => true,
            UiAction::HideHomeCard { card, video_id } => {
                let mut cards = (*self.vm.hidden_cards).clone();
                cards.insert(card);
                self.vm.hidden_cards = std::sync::Arc::new(cards);
                if let Some(video_id) = video_id {
                    let mut not_interested = (*self.vm.not_interested).clone();
                    not_interested.insert(video_id);
                    self.vm.not_interested = std::sync::Arc::new(not_interested);
                }
                true
            }
            UiAction::HideHomeShelf { shelf } => {
                let mut shelves = (*self.vm.hidden_shelves).clone();
                shelves.insert(shelf);
                self.vm.hidden_shelves = std::sync::Arc::new(shelves);
                true
            }
            UiAction::SetLike { target, state } => {
                let _ = block_on(self.api.set_like(&target, state, &cancel));
                if let (LikeTarget::Track { video_id }, Some(track)) =
                    (&target, self.vm.player.state.track.as_mut())
                    && track.id == *video_id
                {
                    track.like_status = match state {
                        LikeState::Unknown => LikeStatus::Unknown,
                        LikeState::Liked => LikeStatus::Like,
                        LikeState::Disliked => LikeStatus::Dislike,
                        LikeState::Indifferent => LikeStatus::Indifferent,
                    };
                }
                self.reload_current();
                true
            }
            UiAction::SetLibrary { target, add } => {
                let _ = block_on(self.api.set_library(&target, add, &cancel));
                self.reload_current();
                true
            }
            UiAction::AddToPlaylist { playlist_id, video_id } => {
                let _ = block_on(self.api.add_to_playlist(&playlist_id, &video_id, &cancel));
                self.reload_current();
                true
            }
            UiAction::CreatePlaylist(request) => {
                let _ = block_on(self.api.create_playlist(request, &cancel));
                true
            }
            UiAction::EditPlaylist { playlist_id, edit } => {
                let _ = block_on(self.api.edit_playlist(&playlist_id, edit, &cancel));
                self.reload_current();
                true
            }
            UiAction::DeletePlaylist { playlist_id } => {
                let request = ytm_api::DeletePlaylistRequest::new(
                    playlist_id.clone(),
                    ytm_api::ConfirmDelete::CONFIRM,
                );
                let _ = block_on(self.api.delete_playlist(request, &cancel));
                if matches!(&self.vm.route, Route::Playlist { id } if id == &playlist_id) {
                    self.load_route(Route::Home);
                } else {
                    self.reload_current();
                }
                true
            }
            UiAction::DismissSignInConfirmation => true,
            UiAction::RetryAccountVerification => {
                self.vm.apply_event(UiEvent::AccountStatus {
                    checking: false,
                    unconfirmed: false,
                    context_invalid: false,
                });
                true
            }
            UiAction::OpenSignIn
            | UiAction::SignOut
            | UiAction::OpenSettings
            | UiAction::CloseSettings
            | UiAction::MinimizeWindow
            | UiAction::ToggleMaximizeWindow
            | UiAction::CloseWindow
            | UiAction::LoadMore => false,
            _ => false,
        }
    }

    fn finish_mode_if_done(&mut self, ctx: &egui::Context) -> bool {
        if self.finished {
            return true;
        }
        if let Some(bench) = &mut self.bench
            && bench.ticks > bench.target + 8
        {
            let mut intervals = std::mem::take(&mut bench.intervals);
            intervals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut builds = std::mem::take(&mut bench.builds);
            builds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let pct = |sorted: &[f64], p: f64| -> f64 {
                if sorted.is_empty() {
                    return 0.0;
                }
                let index = ((sorted.len() - 1) as f64 * p).round() as usize;
                sorted[index.min(sorted.len() - 1)]
            };
            println!(
                "bench page={} size={}x{} target={} frames={} builds={} frame_ms p50={:.2} p95={:.2} max={:.2} ui_build_ms p50={:.2} p95={:.2}",
                self.config.page,
                self.config.width,
                self.config.height,
                bench.target,
                intervals.len(),
                builds.len(),
                pct(&intervals, 0.50),
                pct(&intervals, 0.95),
                sorted_max(&intervals),
                pct(&builds, 0.50),
                pct(&builds, 0.95),
            );
            self.bench = None;
            self.finished = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return true;
        }
        if let Some(idle) = &mut self.idle {
            if idle.phase == 0 && self.frame >= 30 {
                idle.phase = 1;
                idle.scheduled_at = Instant::now();
                idle.frames_after = 0;
                ctx.request_repaint_after(Duration::from_secs(2));
            } else if idle.phase == 1 {
                idle.frames_after += 1;
                let elapsed = idle.scheduled_at.elapsed();
                if elapsed >= Duration::from_millis(1900) {
                    let frames_after = idle.frames_after;
                    let playing = self.vm.player.is_playing();
                    let causes: Vec<_> = ctx
                        .repaint_causes()
                        .into_iter()
                        .filter(|cause| !cause.file.ends_with("demo_app.rs"))
                        .collect();
                    println!(
                        "idle_check page={} elapsed_ms={} frames_after_schedule={} playing={} page_causes={:?}",
                        self.config.page,
                        elapsed.as_millis(),
                        frames_after,
                        playing,
                        causes,
                    );
                    self.idle = None;
                    self.finished = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return true;
                }
                ctx.request_repaint_after(Duration::from_secs(2).saturating_sub(elapsed));
            }
        }
        if let Some(hidden) = &mut self.hidden {
            if hidden.phase == 0 && self.frame >= 8 {
                println!("hidden_before {}", process_stats_line(ctx, &self.pages));
                self.pages.release_resources(ctx);
                self.player_bar.release_resources(ctx);
                hidden.phase = 1;
                self.frame = 0;
                ctx.request_repaint();
                return false;
            }
            if hidden.phase == 1 && self.frame >= 2 {
                std::thread::sleep(std::time::Duration::from_millis(1200));
                println!("hidden_after {}", process_stats_line(ctx, &self.pages));
                self.hidden = None;
                self.finished = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return true;
            }
        }
        if let Some(capture) = &mut self.capture {
            if capture.requested && capture.done.load(Ordering::SeqCst) {
                if self.config.stats && !self.stats_printed {
                    println!("{}", process_stats_line(ctx, &self.pages));
                    self.stats_printed = true;
                }
                self.capture = None;
                self.finished = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return true;
            }
            if capture.frame > 300 {
                eprintln!("ytm-pages-demo: screenshot capture timed out");
                self.capture = None;
                self.finished = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return true;
            }
        }
        if self.config.stats
            && self.config.out.is_none()
            && self.config.bench.is_none()
            && !self.config.idle_check
            && !self.config.hidden_check
            && self.frame >= 8
        {
            println!("{}", process_stats_line(ctx, &self.pages));
            self.stats_printed = true;
            self.finished = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return true;
        }
        false
    }

    fn after_draw_modes(&mut self, ctx: &egui::Context, build_ms: f64) {
        self.frame += 1;
        if let Some(bench) = &mut self.bench {
            bench.ticks += 1;
            if bench.ticks > 8 {
                bench.builds.push(build_ms);
            }
            ctx.request_repaint();
        }
        if let Some(hidden) = &self.hidden
            && (hidden.phase == 0 || self.frame < 3)
        {
            ctx.request_repaint();
        }
        if let Some(idle) = &self.idle
            && idle.phase == 0
        {
            ctx.request_repaint();
        }
        if self.config.stats
            && self.config.out.is_none()
            && self.config.bench.is_none()
            && !self.config.idle_check
            && !self.config.hidden_check
            && self.frame <= 8
        {
            ctx.request_repaint();
        }
        if let Some(capture) = &mut self.capture {
            capture.frame += 1;
            if capture.frame == 4 && !capture.requested {
                capture.requested = true;
                let path = capture.out.clone();
                let done = capture.done.clone();
                let ctx_clone = ctx.clone();
                ctx.request_screenshot(move |image| {
                    if let Err(error) = save_png(&path, &image) {
                        eprintln!("ytm-pages-demo: failed to save {}: {error}", path.display());
                    }
                    done.store(true, Ordering::SeqCst);
                    ctx_clone.request_repaint();
                });
            }
            ctx.request_repaint();
        }
    }
}

impl eframe::App for DemoApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.vm.theme.background.to_color32().to_normalized_gamma_f32()
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        if let Some((x, y)) = self.config.hover {
            input.events.push(egui::Event::PointerMoved(egui::pos2(x, y)));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl DemoApp {
    pub(crate) fn draw(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.now = ui.input(|input| input.time);
        if let Some(bench) = &mut self.bench {
            let now = Instant::now();
            if let Some(last) = bench.last
                && bench.ticks > 8
            {
                bench.intervals.push((now - last).as_secs_f64() * 1000.0);
            }
            bench.last = Some(now);
        }
        if self.finish_mode_if_done(&ctx) {
            return;
        }
        let build_start = Instant::now();
        let tokens = self.vm.theme.clone();
        let mut actions = Vec::new();
        let hidden_now = self.hidden.as_ref().is_some_and(|state| state.phase >= 1);
        if hidden_now {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(tokens.background.to_color32()))
                .show(ui, |_ui| {});
            let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
            self.after_draw_modes(&ctx, build_ms);
            return;
        }

        self.backdrop.paint(ui.painter(), ui.max_rect(), &tokens);
        egui::Panel::top("demo-titlebar")
            .exact_size(46.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(chrome_fill(&tokens)).inner_margin(egui::Margin {
                left: 12,
                right: 12,
                top: 4,
                bottom: 4,
            }))
            .show(ui, |ui| self.title_bar(ui, &tokens, &mut actions));

        // Share one artwork store between the page slot and the player bar.
        std::mem::swap(&mut self.player_bar.images, &mut self.pages.images);
        egui::Panel::bottom("demo-player")
            .exact_size(PLAYER_BAR_HEIGHT)
            .resizable(false)
            .frame(
                egui::Frame::new().fill(chrome_fill(&tokens)).inner_margin(egui::Margin::same(0)),
            )
            .show(ui, |ui| {
                let bar_actions =
                    show_player_bar(ui, &self.vm.player, &tokens, &mut self.player_bar);
                actions.extend(bar_actions);
                actions.extend(ytm_ui::widgets::now_card::show_now_card(
                    ui,
                    &self.vm,
                    &tokens,
                    &mut self.player_bar,
                ));
            });
        std::mem::swap(&mut self.player_bar.images, &mut self.pages.images);

        egui::Panel::left("demo-sidebar")
            .exact_size(196.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(chrome_fill(&tokens)).inner_margin(egui::Margin {
                left: 12,
                right: 12,
                top: 8,
                bottom: 8,
            }))
            .show(ui, |ui| self.sidebar(ui, &tokens, &mut actions));

        egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(egui::Margin {
                left: 18,
                right: 18,
                top: 12,
                bottom: 10,
            }))
            .show(ui, |ui| {
                if self.fonts_page {
                    self.fonts_content(ui, &tokens);
                } else {
                    let page_actions = pages::render(ui, &self.vm, &mut self.pages);
                    actions.extend(page_actions);
                }
            });

        let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
        if self.apply_actions(actions) {
            ctx.request_repaint();
        }
        self.after_draw_modes(&ctx, build_ms);
    }
}

fn route_matches(current: &Route, target: &Route) -> bool {
    matches!(
        (current, target),
        (Route::Home, Route::Home)
            | (Route::History, Route::History)
            | (Route::Queue, Route::Queue)
            | (Route::Search { .. }, Route::Search { .. })
            | (Route::Library { .. }, Route::Library { .. })
            | (Route::Settings, Route::Settings)
            | (Route::SignIn, Route::SignIn)
    )
}

fn nav_item(ui: &mut Ui, tokens: &ThemeTokens, icon: Icon, label: &str, active: bool) -> bool {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 34.0), Sense::click());
    let surface = tokens.surface.to_color32();
    let focused = response.has_focus();
    let hovered = response.hovered();
    let pressed = response.is_pointer_button_down_on();
    let fill = if active {
        selection_fill(tokens, surface)
    } else if pressed {
        selection_fill(tokens, tokens.surface_alt.to_color32())
    } else if hovered {
        tokens.surface_alt.to_color32()
    } else {
        Color32::TRANSPARENT
    };
    let painter = ui.painter().clone();
    if fill != Color32::TRANSPARENT {
        painter.rect_filled(rect, CornerRadius::same(8), fill);
    }
    if active {
        let bar =
            egui::Rect::from_min_size(rect.min + vec2(0.0, 7.0), vec2(3.0, rect.height() - 14.0));
        painter.rect_filled(bar, CornerRadius::same(2), tokens.accent.to_color32());
    }
    let bg = if fill == Color32::TRANSPARENT { surface } else { fill };
    let color = if active { accent_text(tokens, bg) } else { text_color(tokens, bg) };
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 18.0, rect.center().y),
        Vec2::splat(18.0),
    );
    paint_icon(&painter, icon_rect, icon, color);
    painter.text(
        egui::pos2(rect.left() + 36.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.5),
        color,
    );
    if focused {
        paint_focus_ring(&painter, rect, tokens);
    }
    response.widget_info(|| WidgetInfo::selected(Role::Button, true, active, label.to_owned()));
    let keyboard = focused
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        });
    response.clicked() || keyboard
}

fn core_track(id: &str, title: &str, author: &str, duration: u32) -> CoreTrack {
    CoreTrack {
        id: id.to_owned(),
        title: title.to_owned(),
        author: author.to_owned(),
        channel_id: "UCdemo_01".to_owned(),
        album: Some(Album { id: "MPREb_demo_01".to_owned(), text: "Midnight Atlas".to_owned() }),
        album_id: Some("MPREb_demo_01".to_owned()),
        like_status: LikeStatus::Indifferent,
        thumbnails: Vec::new(),
        duration_seconds: duration,
        is_live: false,
        video_type: VideoType::MusicAudio,
        metadata_filled: true,
        podcast: None,
    }
}

fn api_to_core_track(track: &ApiTrack) -> CoreTrack {
    let mut core = core_track(
        &track.video_id,
        &track.title,
        &track.artist_names(),
        track.duration_secs.unwrap_or(180),
    );
    core.album = track
        .album
        .as_ref()
        .map(|album| Album { id: album.id.clone().unwrap_or_default(), text: album.title.clone() });
    core.album_id = track.album.as_ref().and_then(|album| album.id.clone());
    core.like_status = match track.like {
        LikeState::Unknown => LikeStatus::Unknown,
        LikeState::Liked => LikeStatus::Like,
        LikeState::Disliked => LikeStatus::Dislike,
        LikeState::Indifferent => LikeStatus::Indifferent,
    };
    core.video_type = if track.is_video { VideoType::MusicVideo } else { VideoType::MusicAudio };
    core
}

fn default_player_state() -> PlayerState {
    let track = core_track("demo_track_02", "Quiet Horizons", "Nova Vale", 200);
    PlayerState {
        track_state: VideoState::Paused,
        video_progress: 84.0,
        volume: 68,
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
        playlist_id: Some("PLdemo_roadtrip".to_owned()),
        ..Default::default()
    }
}

fn playlist_choices(api: &DemoApi) -> Vec<PlaylistChoice> {
    let cancel = Cancellation::new();
    let Ok(page) = block_on(api.library(LibrarySection::Playlists, None, &cancel)) else {
        return Vec::new();
    };
    page.items
        .into_iter()
        .map(|item| PlaylistChoice {
            id: item.playlist_id.clone().unwrap_or(item.id.clone()),
            title: item.title,
            artwork: item.artwork,
            count: None,
        })
        .collect()
}

fn timed_lyrics(video_id: &str) -> ytm_lyrics::Lyrics {
    let lines = vec![
        ("Streetlights hum beneath the rain", 0, 8_000),
        ("Every window holds a quiet name", 8_000, 16_000),
        ("We were walking through the afterglow", 16_000, 24_000),
        ("Counting all the signals we let go", 24_000, 32_000),
        ("Hold the moment, let it settle down", 32_000, 40_000),
        ("We keep the quiet signals on", 40_000, 48_000),
        ("Fading out across the harbour lights", 48_000, 56_000),
        ("Quiet signals through the night", 56_000, 64_000),
    ]
    .into_iter()
    .map(|(text, start_ms, end_ms)| LyricLine { text: text.to_owned(), start_ms, end_ms })
    .collect();
    ytm_lyrics::Lyrics::Timed(TimedLyrics {
        video_id: video_id.to_owned(),
        source: Some("Source: Demo lyrics".to_owned()),
        lines,
    })
}

fn plain_lyrics(video_id: &str) -> ytm_lyrics::Lyrics {
    ytm_lyrics::Lyrics::Plain(PlainLyrics {
        video_id: video_id.to_owned(),
        source: Some("Source: Demo lyrics".to_owned()),
        lines: vec![
            "Streetlights hum beneath the rain".to_owned(),
            "Every window holds a quiet name".to_owned(),
            String::new(),
            "We were walking through the afterglow".to_owned(),
            "Counting all the signals we let go".to_owned(),
            "We keep the quiet signals on".to_owned(),
            "Quiet signals through the night".to_owned(),
        ],
    })
}

fn long_rtl_lyrics(video_id: &str, rtl: bool) -> ytm_lyrics::Lyrics {
    let lines = if rtl {
        vec![
            "نحن نسير تحت المطر ونعد كل الإشارات الهادئة التي تركتها خلفنا في المدينة الطويلة جداً"
                .to_owned(),
            "שלום עולם, זהו שיר ארוך מאוד עם מילים בעברית שמתפרשות על כמה שורות במסך הצר"
                .to_owned(),
            "نور خفيف في نهاية الطريق".to_owned(),
        ]
    } else {
        vec![
            "This is a deliberately very long lyric line that must wrap across several visual lines inside the narrow lyrics column without being clipped or extending past the right edge of the window at any supported size".to_owned(),
            "A short second line".to_owned(),
            "And another long line that keeps going and going to prove that wrapping stays readable while the active line highlight grows to match its actual height and the auto-scroll centers the wrapped block".to_owned(),
        ]
    };
    ytm_lyrics::Lyrics::Timed(TimedLyrics {
        video_id: video_id.to_owned(),
        source: Some("Source: Demo lyrics".to_owned()),
        lines: lines
            .into_iter()
            .enumerate()
            .map(|(index, text)| LyricLine {
                text,
                start_ms: index as u64 * 4000,
                end_ms: (index as u64 + 1) * 4000,
            })
            .collect(),
    })
}

fn build_fixture(config: &DemoConfig) -> (DemoApi, ViewModel, PagesState, PlayerBarState, bool) {
    let page = config.page.as_str();
    let api = match page {
        "signed-out" => DemoApi::signed_out(),
        "session-expired" => DemoApi::session_expired(),
        _ => DemoApi::new(),
    };
    let cancel = Cancellation::new();
    let theme = ThemeTokens::dark();
    let mut vm = ViewModel::new(theme);
    vm.set_high_contrast(config.high_contrast);
    let account = block_on(api.account(&cancel)).unwrap_or(AccountState::SignedOut);
    vm.apply_event(UiEvent::Account(account));
    let mut player_state = default_player_state();
    let mut player_bar = PlayerBarState::default();
    let mut pages_state = PagesState::new();
    pages_state.set_playlist_choices(playlist_choices(&api));
    let mut fonts_page = false;

    vm.apply_event(UiEvent::Home(Box::new(demo_home())));
    match page {
        "home-loading" | "home-empty" | "home-offline" | "home-signed-out" | "home-no-covers" => {
            let route = Route::Home;
            vm.navigate(route.clone());
            match block_on(api.home(None, &cancel)) {
                Ok(home) => vm.set_page(route, LoadedPage::Home(home)),
                Err(error) => vm.set_error(route, error),
            }
            match page {
                "home-loading" => {
                    vm.home = HomeVm { loading: true, ..HomeVm::default() };
                    vm.reload();
                }
                "home-empty" => vm.home = HomeVm::default(),
                "home-offline" => {
                    vm.home = HomeVm::default();
                    vm.reload();
                    vm.set_error(Route::Home, ApiError::Offline);
                }
                "home-signed-out" => {
                    vm.apply_event(UiEvent::Account(AccountState::SignedOut));
                }
                _ => {
                    for cards in [&mut vm.home.quick, &mut vm.home.releases, &mut vm.home.genres] {
                        *cards = cards
                            .iter()
                            .cloned()
                            .map(|mut card| {
                                card.covers.clear();
                                card
                            })
                            .collect();
                    }
                }
            }
        }
        "home" | "player-ad" | "context-menu" | "context-menu-disliked" | "add-to-playlist" => {
            let route = Route::Home;
            vm.navigate(route.clone());
            match block_on(api.home(None, &cancel)) {
                Ok(home) => vm.set_page(route, LoadedPage::Home(home)),
                Err(error) => vm.set_error(route, error),
            }
            if page == "player-ad" {
                player_state.ad_playing = true;
                player_state.track_state = VideoState::Playing;
                player_state.video_progress = 7.0;
            } else if page == "player-stalled" {
                player_state.track_state = VideoState::Playing;
                player_state.video_progress = 12.0;
            } else if page == "context-menu" || page == "context-menu-disliked" {
                let route = Route::Album { id: "MPREb_demo_01".to_owned() };
                vm.navigate(route.clone());
                match block_on(api.album("MPREb_demo_01", &cancel)) {
                    Ok(mut album) => {
                        if page == "context-menu-disliked"
                            && let Some(track) = album.tracks.first_mut()
                        {
                            track.like = LikeState::Disliked;
                        }
                        vm.set_page(route, LoadedPage::Album(album));
                    }
                    Err(error) => vm.set_error(route, error),
                }
                pages_state.force_menu_row = Some(0);
            } else if page == "add-to-playlist" {
                let route = Route::Playlist { id: "PLdemo_roadtrip".to_owned() };
                vm.navigate(route.clone());
                match block_on(api.playlist("PLdemo_roadtrip", None, &cancel)) {
                    Ok(playlist) => vm.set_page(route, LoadedPage::Playlist(playlist)),
                    Err(error) => vm.set_error(route, error),
                }
                pages_state.add_to_playlist.open(PlaylistDialogTarget {
                    video_id: "demo_track_01".to_owned(),
                    title: "Silver Horizons".to_owned(),
                    artist: "Nova Vale".to_owned(),
                });
            }
        }
        "search" => {
            let query = "silver";
            let route = Route::Search { query: query.to_owned(), filter: SearchFilter::All };
            vm.navigate(route.clone());
            pages_state.search.input = query.to_owned();
            pages_state.search.last_route_query = query.to_owned();
            match block_on(api.search(query, SearchFilter::All, None, &cancel)) {
                Ok(page) => vm.set_page(route, LoadedPage::Search(page)),
                Err(error) => vm.set_error(route, error),
            }
        }
        "search-loading" => {
            let query = "silver";
            let route = Route::Search { query: query.to_owned(), filter: SearchFilter::All };
            vm.navigate(route);
            pages_state.search.input = query.to_owned();
            pages_state.search.last_route_query = query.to_owned();
        }
        "search-empty" => {
            let query = "zzzz-no-match";
            let route = Route::Search { query: query.to_owned(), filter: SearchFilter::All };
            vm.navigate(route.clone());
            pages_state.search.input = query.to_owned();
            pages_state.search.last_route_query = query.to_owned();
            match block_on(api.search(query, SearchFilter::All, None, &cancel)) {
                Ok(page) => vm.set_page(route, LoadedPage::Search(page)),
                Err(error) => vm.set_error(route, error),
            }
        }
        "artist" => {
            let route = Route::Artist { id: "UCdemo_01".to_owned() };
            vm.navigate(route.clone());
            match block_on(api.artist("UCdemo_01", &cancel)) {
                Ok(page) => vm.set_page(route, LoadedPage::Artist(page)),
                Err(error) => vm.set_error(route, error),
            }
        }
        "album" => {
            let route = Route::Album { id: "MPREb_demo_01".to_owned() };
            vm.navigate(route.clone());
            match block_on(api.album("MPREb_demo_01", &cancel)) {
                Ok(page) => vm.set_page(route, LoadedPage::Album(page)),
                Err(error) => vm.set_error(route, error),
            }
        }
        "playlist" => {
            let route = Route::Playlist { id: "PLdemo_roadtrip".to_owned() };
            vm.navigate(route.clone());
            match block_on(api.playlist("PLdemo_roadtrip", None, &cancel)) {
                Ok(page) => vm.set_page(route, LoadedPage::Playlist(page)),
                Err(error) => vm.set_error(route, error),
            }
        }
        "recap" => {
            let route = Route::Playlist { id: "PLrecap_jun_aug".to_owned() };
            vm.navigate(route.clone());
            match block_on(api.playlist("PLrecap_jun_aug", None, &cancel)) {
                Ok(page) => vm.set_page(route, LoadedPage::Playlist(page)),
                Err(error) => vm.set_error(route, error),
            }
        }
        "recap-shelf" => {
            let route = Route::Home;
            vm.navigate(route.clone());
            match block_on(api.home(None, &cancel)) {
                Ok(mut home) => {
                    home.shelves.retain(|shelf| shelf.title == "Recaps");
                    vm.home = Default::default();
                    vm.set_page(route, LoadedPage::Home(home));
                }
                Err(error) => vm.set_error(route, error),
            }
        }
        "library" | "library-songs" | "library-albums" | "library-artists"
        | "library-playlists" | "library-uploads" | "library-podcasts" | "empty-library" => {
            let section = match page {
                "library-albums" => LibrarySection::Albums,
                "library-artists" => LibrarySection::Artists,
                "library-playlists" => LibrarySection::Playlists,
                "library-uploads" => LibrarySection::Uploads,
                "library-podcasts" => LibrarySection::Podcasts,
                _ => LibrarySection::Songs,
            };
            let route = Route::Library { section };
            vm.navigate(route.clone());
            if page == "empty-library" {
                vm.set_page(
                    route,
                    LoadedPage::Library(LibraryPage {
                        section,
                        items: Vec::new(),
                        tracks: Vec::new(),
                        continuation: None,
                    }),
                );
            } else {
                match block_on(api.library(section, None, &cancel)) {
                    Ok(page) => vm.set_page(route, LoadedPage::Library(page)),
                    Err(error) => vm.set_error(route, error),
                }
            }
        }
        "history" => {
            let route = Route::History;
            vm.navigate(route.clone());
            match block_on(api.history(None, &cancel)) {
                Ok(page) => vm.set_page(route, LoadedPage::History(page)),
                Err(error) => vm.set_error(route, error),
            }
        }
        "queue" => {
            let route = Route::Queue;
            vm.navigate(route.clone());
            match block_on(api.queue(Some("demo_track_01"), None, None, &cancel)) {
                Ok(page) => vm.set_page(route, LoadedPage::Queue(page)),
                Err(error) => vm.set_error(route, error),
            }
        }
        "lyrics" | "lyrics-plain" | "lyrics-none" | "lyrics-loading" | "lyrics-long"
        | "lyrics-rtl" => {
            let video_id = "demo_track_02";
            let route = Route::Lyrics { video_id: video_id.to_owned() };
            vm.navigate(route.clone());
            player_state.track = Some(core_track(video_id, "Quiet Horizons", "Nova Vale", 200));
            player_state.video_progress = if page == "lyrics" { 42.0 } else { 0.0 };
            player_state.track_state = VideoState::Paused;
            if page == "lyrics" || page == "lyrics-long" || page == "lyrics-rtl" {
                vm.set_page(
                    route,
                    LoadedPage::Lyrics(Some(LyricsLink {
                        video_id: video_id.to_owned(),
                        browse_id: "MPLYt_demo_track_02".to_owned(),
                        title: Some("Lyrics: Quiet Signals".to_owned()),
                    })),
                );
                if page == "lyrics" {
                    pages_state.set_lyrics(video_id, timed_lyrics(video_id));
                } else {
                    pages_state
                        .set_lyrics(video_id, long_rtl_lyrics(video_id, page == "lyrics-rtl"));
                }
            } else if page == "lyrics-plain" {
                vm.set_page(
                    route,
                    LoadedPage::Lyrics(Some(LyricsLink {
                        video_id: video_id.to_owned(),
                        browse_id: "MPLYt_demo_track_02".to_owned(),
                        title: Some("Lyrics: Quiet Signals".to_owned()),
                    })),
                );
                pages_state.set_lyrics(video_id, plain_lyrics(video_id));
            } else if page == "lyrics-none" {
                vm.set_page(route, LoadedPage::Lyrics(None));
            }
        }
        "signed-out" | "session-expired" => {
            let route = Route::Library { section: LibrarySection::Songs };
            vm.navigate(route.clone());
            if block_on(api.library(LibrarySection::Songs, None, &cancel)).is_ok() {
                vm.set_error(route, ApiError::NotSignedIn);
            }
        }
        "account-checking" | "account-unconfirmed" | "account-context-invalid" => {
            let route = Route::Playlist { id: "PLdemo_roadtrip".to_owned() };
            vm.navigate(route.clone());
            match block_on(api.playlist("PLdemo_roadtrip", None, &cancel)) {
                Ok(playlist) => vm.set_page(route, LoadedPage::Playlist(playlist)),
                Err(error) => vm.set_error(route, error),
            }
            vm.apply_event(UiEvent::AccountStatus {
                checking: page == "account-checking",
                unconfirmed: page == "account-unconfirmed",
                context_invalid: page == "account-context-invalid",
            });
        }
        "loading-home" => {
            vm.navigate(Route::Home);
        }
        "loading-album" => {
            vm.navigate(Route::Album { id: "MPREb_demo_01".to_owned() });
        }
        "error" => {
            let route = Route::Home;
            vm.navigate(route.clone());
            vm.set_error(route, ApiError::Offline);
        }
        "empty-home" => {
            let route = Route::Home;
            vm.navigate(route.clone());
            vm.set_page(
                route,
                LoadedPage::Home(HomePage { shelves: Vec::new(), continuation: None }),
            );
        }
        "long-list" => {
            let route = Route::Album { id: "long-album".to_owned() };
            vm.navigate(route.clone());
            let base = block_on(api.album("MPREb_demo_01", &cancel)).expect("demo album");
            let mut tracks = Vec::with_capacity(5000);
            for index in 0..5000usize {
                let mut track = base.tracks[index % base.tracks.len()].clone();
                track.video_id = format!("long_track_{index:05}");
                track.title = format!("Track {:04} — {}", index + 1, base.tracks[index % 4].title);
                track.artwork = Some(Artwork::generated(0x1000 + index as u64, 256));
                track.duration_secs = Some(120 + (index as u32 * 7) % 240);
                tracks.push(track);
            }
            let album = AlbumPage {
                id: "long-album".to_owned(),
                title: "5,000 Track Stress Test".to_owned(),
                artists: base.artists,
                year: Some(2026),
                description: Some("Virtualized long-list fixture: only visible rows are built and only visible art is requested.".to_owned()),
                artwork: base.artwork,
                track_count: 5000,
                duration_secs: 5000 * 180,
                like: LikeState::Indifferent,
                in_library: false,
                tracks,
                continuation: None,
                play_count: None,
            };
            vm.set_page(route, LoadedPage::Album(album));
        }
        "explore" => {
            let page = ytm_api::client::explore_from_json(
                include_str!("../../../ytm-api/tests/fixtures/live/explore.json"),
                "FEmusic_explore",
            )
            .expect("explore fixture");
            let route = Route::Explore;
            vm.navigate(route.clone());
            vm.set_page(route, LoadedPage::Explore(page));
        }
        "explore-new-releases" | "explore-charts" | "explore-moods" | "explore-mood" => {
            let (browse_id, title, fixture, params) = match page {
                "explore-new-releases" => (
                    "FEmusic_new_releases",
                    "New releases",
                    include_str!("../../../ytm-api/tests/fixtures/live/explore_new_releases.json"),
                    None,
                ),
                "explore-charts" => (
                    "FEmusic_charts",
                    "Charts",
                    include_str!("../../../ytm-api/tests/fixtures/live/explore_charts.json"),
                    Some("sgYPRkVtdXNpY19leHBsb3Jl"),
                ),
                "explore-moods" => (
                    "FEmusic_moods_and_genres",
                    "Moods & genres",
                    include_str!("../../../ytm-api/tests/fixtures/live/explore_moods.json"),
                    None,
                ),
                _ => (
                    "FEmusic_moods_and_genres_category",
                    "Chill",
                    include_str!("../../../ytm-api/tests/fixtures/live/explore_moods_chip.json"),
                    Some("ggMPOg1uX1JOQWZFeDByc2Jm"),
                ),
            };
            let page_data = ytm_api::client::explore_from_json(fixture, browse_id)
                .expect("explore detail fixture");
            let route = Route::ExploreDetail {
                browse_id: browse_id.to_owned(),
                params: params.map(str::to_owned),
                title: title.to_owned(),
            };
            vm.navigate(route.clone());
            vm.set_page(route, LoadedPage::Explore(page_data));
        }
        "fonts" => {
            fonts_page = true;
            let route = Route::Home;
            vm.navigate(route.clone());
            match block_on(api.home(None, &cancel)) {
                Ok(home) => vm.set_page(route, LoadedPage::Home(home)),
                Err(error) => vm.set_error(route, error),
            }
            player_state.track = Some(core_track(
                "fonts_demo",
                "夜に駆ける · 봄날 · 晴天 · مرحبا · 🎵",
                "Various Artists · 東京 · 서울",
                214,
            ));
            player_state.track_state = VideoState::Paused;
        }
        _ => {
            let route = Route::Home;
            vm.navigate(route.clone());
            if let Ok(home) = block_on(api.home(None, &cancel)) {
                vm.set_page(route, LoadedPage::Home(home));
            }
        }
    }

    vm.apply_event(UiEvent::PlayerState(Box::new(player_state)));
    vm.player.availability = PlayerAvailability::Running;
    if let Some(track) = &vm.player.state.track {
        player_bar.artwork_override = find_artwork(&vm, &track.id);
        if player_bar.artwork_override.is_none() && (page == "fonts" || page.starts_with("lyrics"))
        {
            player_bar.artwork_override = Some(Artwork::generated(0x5151, 256));
        }
    }
    (api, vm, pages_state, player_bar, fonts_page)
}

fn find_artwork(vm: &ViewModel, video_id: &str) -> Option<Artwork> {
    fn from_items(items: &[MediaItem], video_id: &str) -> Option<Artwork> {
        items
            .iter()
            .find(|item| item.playable_video_id() == Some(video_id) || item.id == video_id)
            .and_then(|item| item.artwork.clone())
    }
    fn from_shelves(shelves: &[ytm_api::Shelf], video_id: &str) -> Option<Artwork> {
        shelves.iter().find_map(|shelf| from_items(&shelf.items, video_id))
    }
    match &vm.content {
        ContentState::Home(LoadState::Ready(home)) => from_shelves(&home.shelves, video_id),
        ContentState::Search { load: LoadState::Ready(page), .. } => {
            from_shelves(&page.shelves, video_id)
        }
        ContentState::Artist { load: LoadState::Ready(artist), .. } => artist
            .top_tracks
            .iter()
            .find(|track| track.video_id == video_id)
            .and_then(|track| track.artwork.clone()),
        ContentState::Album { load: LoadState::Ready(album), .. } => album
            .tracks
            .iter()
            .find(|track| track.video_id == video_id)
            .and_then(|track| track.artwork.clone()),
        ContentState::Playlist { load: LoadState::Ready(playlist), .. } => playlist
            .tracks
            .iter()
            .find(|track| track.video_id == video_id)
            .and_then(|track| track.artwork.clone()),
        ContentState::Library { load: LoadState::Ready(library), .. } => library
            .tracks
            .iter()
            .find(|track| track.video_id == video_id)
            .and_then(|track| track.artwork.clone())
            .or_else(|| from_items(&library.items, video_id)),
        ContentState::History(LoadState::Ready(history)) => history
            .groups
            .iter()
            .flat_map(|group| group.tracks.iter())
            .find(|track| track.video_id == video_id)
            .and_then(|track| track.artwork.clone()),
        ContentState::Queue(LoadState::Ready(queue)) => queue
            .up_next
            .iter()
            .map(|entry| &entry.track)
            .chain(queue.current.iter())
            .find(|track| track.video_id == video_id)
            .and_then(|track| track.artwork.clone()),
        _ => None,
    }
}

fn find_track(vm: &ViewModel, video_id: &str) -> Option<ApiTrack> {
    match &vm.content {
        ContentState::Album { load: ytm_ui::LoadState::Ready(album), .. } => {
            return album.tracks.iter().find(|track| track.video_id == video_id).cloned();
        }
        ContentState::Playlist { load: ytm_ui::LoadState::Ready(playlist), .. } => {
            return playlist.tracks.iter().find(|track| track.video_id == video_id).cloned();
        }
        ContentState::Artist { load: ytm_ui::LoadState::Ready(artist), .. } => {
            return artist.top_tracks.iter().find(|track| track.video_id == video_id).cloned();
        }
        ContentState::Library { load: ytm_ui::LoadState::Ready(library), .. } => {
            return library.tracks.iter().find(|track| track.video_id == video_id).cloned();
        }
        ContentState::History(ytm_ui::LoadState::Ready(history)) => {
            for group in &history.groups {
                if let Some(track) = group.tracks.iter().find(|track| track.video_id == video_id) {
                    return Some(track.clone());
                }
            }
        }
        ContentState::Queue(ytm_ui::LoadState::Ready(queue)) => {
            if let Some(current) = &queue.current
                && current.video_id == video_id
            {
                return Some(current.clone());
            }
            if let Some(entry) = queue.up_next.iter().find(|entry| entry.track.video_id == video_id)
            {
                return Some(entry.track.clone());
            }
        }
        _ => {}
    }
    None
}

fn sorted_max(values: &[f64]) -> f64 {
    values.iter().copied().fold(0.0, f64::max)
}

fn process_stats_line(ctx: &egui::Context, pages: &PagesState) -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    let parse = |text: &str, key: &str| -> Option<u64> {
        text.lines().find_map(|line| {
            let rest = line.strip_prefix(key)?;
            rest.split_whitespace().next()?.parse().ok()
        })
    };
    let rss_kb = parse(&status, "VmRSS:").unwrap_or(0);
    let threads = parse(&status, "Threads:").unwrap_or(0);
    let pss_kb = parse(&rollup, "Pss:").unwrap_or(0);
    let pss_anon_kb = parse(&rollup, "Pss_Anon:").unwrap_or(0);
    let pss_file_kb = parse(&rollup, "Pss_File:").unwrap_or(0);
    let stats = pages.images.stats();
    let fonts_loaded = pages.fonts.loaded_categories().count();
    let (tex_bytes, tex_count) = {
        let manager = ctx.tex_manager();
        let manager = manager.read();
        (
            manager.allocated().map(|(_, meta)| meta.bytes_used()).sum::<usize>(),
            manager.num_allocated(),
        )
    };
    let (font_atlas, font_fill) =
        ctx.fonts(|fonts| (fonts.font_image_resolution(), fonts.font_atlas_fill_ratio()));
    format!(
        "stats pss_kb={pss_kb} pss_anon_kb={pss_anon_kb} pss_file_kb={pss_file_kb} rss_kb={rss_kb} threads={threads} threads_by_name={} fonts_loaded={fonts_loaded} font_atlas={}x{} font_fill={font_fill:.2} tex_bytes={tex_bytes} tex_count={tex_count} images_entries={} images_bytes={} images_pending={} images_budget={}",
        thread_summary(),
        font_atlas[0],
        font_atlas[1],
        stats.entries,
        stats.memory_bytes,
        stats.pending,
        pages.images.memory_budget()
    )
}

fn thread_summary() -> String {
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/task") {
        for entry in entries.flatten() {
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
                *counts.entry(comm.trim().to_owned()).or_insert(0) += 1;
            }
        }
    }
    let mut pairs: Vec<(String, usize)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    pairs.iter().map(|(name, count)| format!("{name}:{count}")).collect::<Vec<_>>().join(",")
}

fn save_png(path: &PathBuf, image: &egui::ColorImage) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let size = image.resolution();
    let mut rgba = Vec::with_capacity(size[0] * size[1] * 4);
    for pixel in image.pixels() {
        rgba.extend_from_slice(&pixel.to_srgba_unmultiplied());
    }
    let buffer = image::RgbaImage::from_raw(size[0] as u32, size[1] as u32, rgba)
        .ok_or_else(|| std::io::Error::other("invalid screenshot dimensions"))?;
    buffer.save_with_format(path, image::ImageFormat::Png).map_err(std::io::Error::other)
}
