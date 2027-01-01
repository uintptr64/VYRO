//! Headless application driver: translates real shell/window actions into store,
//! service, controller and lifecycle calls. Kept independent of egui so every action
//! can be tested without a window.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ytm_api::ApiError;
use ytm_core::{PlayerState, VideoState, VideoType};
use ytm_os::SessionKind;
use ytm_ui::SidebarView;
use ytm_ui::images::ArtworkRequest;
use ytm_ui::pages::PagesState;
use ytm_ui::shell::{Shell, ShellAction};
use ytm_ui::widgets::player_bar::PlayerBarState;
use ytm_ui::windows::dialogs::{AuthorizeAction, ImportAction, IntegrationErrorAction};
use ytm_ui::windows::miniplayer::MiniplayerAction;
use ytm_ui::windows::model::{
    ALL_SHORTCUT_SLOTS, AboutInfo, AuthorizeRequestView, ChangelogView, CompanionTokenView,
    CompanionUiStatus, CrashView, ImportDialogKind, ImportDialogView, MdnsUiStatus as UiMdnsStatus,
    MiniplayerView, PlaybackStateView, RepeatModeView, SettingsView, ShortcutFailureKind,
    ShortcutFailureView, UiPlatform, UpdateViewState, UpdateWindowView,
};
use ytm_ui::windows::screens::{CrashAction, OfflineAction, SplashAction};
use ytm_ui::windows::settings::{SettingsAction, SettingsState, SettingsTab};
use ytm_ui::windows::{AudioQualityView, ChangelogAction, IntegrationErrorView, OfflineView};
use ytm_ui::{NavigationKind, Toast, ToastKind, UiAction, UiEvent, ViewModel};

use crate::runtime::Runtime;
use crate::ui_slots::{PagesSlot, PlayerBarSlotImpl, SharedArtwork};

/// Reason text for the offline overlay.
/// Buffering longer than this is said to be Premium being prepared.
const PREPARING_AFTER: Duration = Duration::from_millis(700);

const OFFLINE_TITLE: &str = "You're offline";
const OFFLINE_MESSAGE: &str =
    "Check your internet connection. Cached content stays available while you reconnect.";

/// Room for the miniplayer's covers: the playing one and the next.
pub const MINIPLAYER_ARTWORK_BUDGET: usize = 4 * 1024 * 1024;

/// Action handler plus view state for the real native shell.
pub struct AppDriver {
    /// Shared runtime.
    pub runtime: Arc<Runtime>,
    /// Windows package shell composition root.
    pub shell: Shell,
    /// Ephemeral state of the settings window.
    pub settings_state: SettingsState,
    /// Whether the settings window is open.
    pub settings_open: bool,
    /// Whether the miniplayer window is open.
    pub miniplayer_open: bool,
    /// Whether the miniplayer is pinned above other windows.
    pub miniplayer_pinned: bool,
    /// Pending authorization request ids whose windows are open.
    pub authorize_open: HashSet<String>,
    /// Stage of the one-time old-app import dialog.
    pub import_dialog: Option<ImportDialogView>,
    /// Song and play state the settings view was last invalidated for.
    settings_player: Option<(Option<String>, ytm_core::VideoState)>,
    /// Since when a signed-in Premium song has been buffering.
    buffering_since: Option<Instant>,
    pages: Arc<Mutex<Option<PagesState>>>,
    player_bar: Arc<Mutex<Option<PlayerBarState>>>,
    artwork: SharedArtwork,
    /// Since when nothing of the main window is to be seen.
    hidden_since: Option<Instant>,
    /// Whether this spell of being hidden has released the UI's memory.
    offloaded: bool,
    playlist_refresh_requested: bool,
    /// Revision of the playlist choices the pages hold.
    playlist_revision: Option<u64>,
    settings_cache: Mutex<Option<(Instant, u64, SettingsView)>>,
    /// Current page/sidebar/player artwork should be prefetched on the next
    /// frame.
    artwork_prefetch_dirty: bool,
    /// Cached view-model artwork requests, rebuilt only when the view changes.
    prefetch_requests: Vec<ArtworkRequest>,
    /// Times the view-model artwork request list was rebuilt (tests/diagnostics).
    prefetch_builds: u64,
    /// Track id and thumbnail last prefetched, so position updates do not
    /// re-trigger artwork prefetch every frame.
    last_prefetch_track: Option<(String, Option<String>)>,
}

/// Puts the saved sidebar width, view and collapsed state back; anything
/// missing or out of range leaves the default.
fn restore_sidebar(shell: &mut Shell, store: &ytm_store::SettingsStore) {
    let (min, max) = ytm_store::schema::SIDEBAR_WIDTH_RANGE;
    if let Some(width) = store.get("appearance.sidebarWidth").and_then(|v| v.as_i64()) {
        shell.sidebar_width = width.clamp(min, max) as f32;
    }
    // The list became the default: people who had the old one are moved once.
    if store.get_bool("appearance.sidebarListDefault") != Some(true) {
        let moved = store
            .set("appearance.sidebarView", "list".into())
            .and_then(|()| store.set("appearance.sidebarListDefault", true.into()));
        if let Err(error) = moved {
            ytm_log::warn!("could not save the sidebar layout: {error}");
        }
    }
    shell.sidebar_view = match store.get_string("appearance.sidebarView").as_deref() {
        Some("tiles") => SidebarView::Tiles,
        _ => SidebarView::List,
    };
    if let Some(collapsed) = store.get_bool("appearance.sidebarCollapsed") {
        shell.sidebar_collapsed = collapsed;
    }
}

impl AppDriver {
    /// Builds a driver around the runtime and initial view model.
    pub fn new(runtime: Arc<Runtime>, vm: ViewModel) -> Self {
        let theme = vm.theme.clone();
        let artwork = SharedArtwork::new();
        let hook_artwork = artwork.clone();
        runtime.controller().set_artwork_prefetch(Arc::new(move |page| {
            hook_artwork.prefetch_loaded_page(page);
        }));
        let pages = Arc::new(Mutex::new(None));
        let player_bar = Arc::new(Mutex::new(None));
        let mut shell = Shell::new(theme.clone());
        shell.set_page_slot(Box::new(PagesSlot::new(Arc::clone(&pages), artwork.clone())));
        shell.set_player_bar_slot(Box::new(PlayerBarSlotImpl::new(
            Arc::clone(&player_bar),
            artwork.clone(),
        )));
        shell.vm = vm;
        restore_sidebar(&mut shell, runtime.store());
        Self {
            runtime,
            shell,
            settings_state: SettingsState::default(),
            settings_open: false,
            miniplayer_open: false,
            miniplayer_pinned: true,
            authorize_open: HashSet::new(),
            import_dialog: None,
            settings_player: None,
            buffering_since: None,
            pages,
            player_bar,
            artwork,
            hidden_since: None,
            offloaded: false,
            playlist_refresh_requested: false,
            playlist_revision: None,
            settings_cache: Mutex::new(None),
            artwork_prefetch_dirty: true,
            prefetch_requests: Vec::new(),
            prefetch_builds: 0,
            last_prefetch_track: None,
        }
    }

    /// Whether the main window is covered by the settings/changelog modal (F396).
    pub fn main_window_modal(&self) -> bool {
        self.settings_open || self.runtime.lifecycle().changelog_visible()
    }

    /// Creates the shared artwork store and the page/player-bar state. Called once
    /// after the first frame so startup never pays for TLS setup or artwork workers.
    pub fn start_artwork(&mut self) {
        self.start_artwork_for_window(None);
    }

    /// Creates the shared artwork store with the decoded-texture budget tied to
    /// the window size, and installs the pages/player-bar state.
    pub fn start_artwork_for_window(&mut self, window: Option<(u32, u32)>) {
        if !self.artwork.start_for_window(window) {
            return;
        }
        let pages = PagesState::new();
        let player_bar = PlayerBarState::default();
        *self.pages.lock().unwrap_or_else(PoisonError::into_inner) = Some(pages);
        *self.player_bar.lock().unwrap_or_else(PoisonError::into_inner) = Some(player_bar);
        self.artwork_prefetch_dirty = true;
        self.sync_pages_lyrics();
        self.sync_playlist_choices();
    }

    /// Remembers the UI context and queues artwork for the visible page,
    /// sidebar, Home cards and playing track after the frame is drawn.
    ///
    /// Only cheap queueing happens here (never texture draining/uploading); the
    /// request list is cached and rebuilt only when the view model changes.
    pub fn prefetch_artwork(&mut self, ctx: &egui::Context) {
        self.artwork.set_context(ctx);
        if !self.artwork.is_started() {
            return;
        }
        let online = self.shell.offline.is_none() && !self.artwork.is_offline();
        if !online {
            return;
        }
        let mut queued = false;
        if self.artwork_prefetch_dirty {
            self.artwork_prefetch_dirty = false;
            self.prefetch_requests = ytm_ui::artwork_prefetch::view_model_requests(
                &self.shell.vm,
                self.shell.sidebar_view,
                32,
            );
            self.prefetch_builds = self.prefetch_builds.saturating_add(1);
            if !self.prefetch_requests.is_empty() {
                let _ =
                    self.artwork.with_store(|store| store.prefetch(ctx, &self.prefetch_requests));
                queued = true;
            }
        }
        let pending = self.artwork.take_pending_limit(16);
        if !pending.is_empty() {
            let _ = self.artwork.with_store(|store| store.prefetch(ctx, &pending));
            queued = true;
        }
        if queued && self.artwork.has_pending() {
            ctx.request_repaint();
        }
    }

    /// Times the view-model artwork request list was rebuilt, for tests.
    pub fn artwork_prefetch_builds(&self) -> u64 {
        self.prefetch_builds
    }

    /// Keeps the artwork texture budget tied to the current window size.
    pub fn set_artwork_budget_for_window(&self, width: u32, height: u32) {
        self.artwork.set_budget_for_window(width, height);
    }

    /// Ties the budget to window size and hidden/minimized state (0 when hidden).
    pub fn set_artwork_budget_for_window_state(
        &mut self,
        width: u32,
        height: u32,
        hidden_or_minimized: bool,
    ) {
        self.artwork.set_budget_for_window_state(width, height, hidden_or_minimized);
        if !hidden_or_minimized {
            self.artwork_prefetch_dirty = true;
        }
        // The miniplayer draws its cover from the shared store while the main
        // window is away.
        if hidden_or_minimized && self.miniplayer_open {
            self.artwork.set_budget(MINIPLAYER_ARTWORK_BUDGET);
        }
        // The pages and the player bar keep their own stores, and releasing
        // them for a hidden window left their budget at nothing.
        if let Some(pages) = self.pages.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            pages.set_artwork_budget_for_window_state(width, height, hidden_or_minimized);
        }
        if let Some(player_bar) =
            self.player_bar.lock().unwrap_or_else(PoisonError::into_inner).as_mut()
        {
            player_bar.images.set_memory_budget_for_window_state(
                width,
                height,
                hidden_or_minimized,
            );
        }
    }

    /// Current artwork budget, for tests/diagnostics.
    pub fn artwork_memory_budget(&self) -> Option<usize> {
        self.artwork.memory_budget()
    }

    /// Budgets of the shared, pages and player bar stores, for tests.
    pub fn artwork_store_budgets(&self) -> [Option<usize>; 3] {
        let pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
        let player_bar = self.player_bar.lock().unwrap_or_else(PoisonError::into_inner);
        [
            self.artwork.memory_budget(),
            pages.as_ref().map(|pages| pages.images.memory_budget()),
            player_bar.as_ref().map(|bar| bar.images.memory_budget()),
        ]
    }

    /// Whether the shared artwork store has been started.
    pub fn artwork_started(&self) -> bool {
        self.artwork.is_started()
    }

    /// How many times hidden-to-tray cleared the artwork store's memory.
    pub fn artwork_clear_count(&self) -> u64 {
        self.artwork.clear_count()
    }

    /// Whether the pages/player-bar state has been installed.
    pub fn pages_ready(&self) -> bool {
        self.pages.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }

    /// The video id of the lyrics document currently fed to the pages layer.
    pub fn pages_lyrics_video_id(&self) -> Option<String> {
        self.pages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|pages| pages.lyrics.as_ref().map(|doc| doc.video_id.clone()))
    }

    /// The playlist titles currently fed to the add-to-playlist dialog.
    pub fn pages_playlist_titles(&self) -> Vec<String> {
        self.pages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|pages| pages.playlist_choices.iter().map(|choice| choice.title.clone()).collect())
            .unwrap_or_default()
    }

    /// Releases textures, font data/atlas, cached layouts and worker threads,
    /// after a lost graphics device. Resources rebuild lazily.
    pub fn release_ui_resources(&mut self, ctx: &egui::Context) {
        self.artwork.release_resources();
        self.artwork_prefetch_dirty = true;
        if let Some(pages) = self.pages.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            pages.release_resources(ctx);
        }
        if let Some(player_bar) =
            self.player_bar.lock().unwrap_or_else(PoisonError::into_inner).as_mut()
        {
            player_bar.release_resources(ctx);
        }
        ctx.request_repaint();
    }

    /// Hidden or minimised: drops what is off screen, keeping the fonts and
    /// the visible covers so that the window comes back as it left.
    pub fn hide_ui_resources(&mut self, ctx: &egui::Context) {
        self.artwork.release_hidden();
        self.artwork_prefetch_dirty = true;
        if let Some(pages) = self.pages.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            pages.release_hidden(ctx);
        }
        if let Some(player_bar) =
            self.player_bar.lock().unwrap_or_else(PoisonError::into_inner).as_mut()
        {
            player_bar.release_hidden();
        }
        ctx.request_repaint();
    }

    /// Releases what can be rebuilt from the disk cache once the window has been
    /// hidden or minimised for `after`. Call each frame; returns how long until
    /// there is something to do.
    pub fn offload_tick(
        &mut self,
        ctx: &egui::Context,
        hidden: bool,
        now: Instant,
        after: Duration,
    ) -> Option<Duration> {
        if !hidden {
            self.hidden_since = None;
            self.offloaded = false;
            return None;
        }
        let since = *self.hidden_since.get_or_insert(now);
        if self.offloaded {
            return None;
        }
        let left = after.saturating_sub(now.saturating_duration_since(since));
        if !left.is_zero() {
            return Some(left);
        }
        self.offloaded = true;
        self.hide_ui_resources(ctx);
        ytm_log::info!("hidden: released artwork off screen");
        None
    }

    /// Whether the UI's memory is currently released.
    pub fn offloaded(&self) -> bool {
        self.offloaded
    }

    /// Runs `f` with the shared artwork store (for the miniplayer backdrop).
    pub fn with_artwork<R>(
        &self,
        f: impl FnOnce(&mut ytm_ui::images::ArtworkStore) -> R,
    ) -> Option<R> {
        self.artwork.with_store(f)
    }

    fn sync_pages_lyrics(&mut self) {
        let snapshot = self.runtime.services().lyrics().snapshot();
        let mut guard = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pages) = guard.as_mut() else {
            return;
        };
        match (snapshot.video_id, snapshot.lyrics) {
            (Some(video_id), Some(lyrics)) => pages.set_lyrics(video_id, lyrics),
            _ => pages.clear_lyrics(),
        }
    }

    fn sync_playlist_choices(&mut self) {
        // Up to a thousand entries: copied only when they changed.
        let controller = self.runtime.controller();
        let revision = controller.playlist_choices_revision();
        let (dialog_open, choices_empty) = {
            let mut guard = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(pages) = guard.as_mut() else {
                return;
            };
            if self.playlist_revision != Some(revision) {
                self.playlist_revision = Some(revision);
                pages.set_playlist_choices(controller.playlist_choices());
            }
            (pages.add_to_playlist.is_open(), pages.playlist_choices.is_empty())
        };
        if dialog_open && choices_empty && !self.playlist_refresh_requested {
            self.playlist_refresh_requested = true;
            self.runtime.controller().refresh_playlist_choices();
        } else if !dialog_open {
            self.playlist_refresh_requested = false;
        }
    }

    /// How long until "Preparing Premium..." is due, for one timed repaint.
    pub fn preparing_due(&self) -> Option<Duration> {
        if self.shell.vm.player.preparing {
            return None;
        }
        let since = self.buffering_since?;
        Some(PREPARING_AFTER.saturating_sub(since.elapsed()))
    }

    fn update_preparing(&mut self, now: Instant) {
        // Also while the account is still being checked: the song waits for it.
        let premium = self.shell.vm.player.state.track_state == VideoState::Buffering
            && (self.shell.vm.account.is_signed_in() || self.shell.vm.account_checking)
            && self.runtime.store().get_bool("playback.premiumQuality").unwrap_or(true);
        self.buffering_since = premium.then(|| self.buffering_since.unwrap_or(now));
        self.shell.vm.player.preparing =
            self.buffering_since.is_some_and(|since| now.duration_since(since) >= PREPARING_AFTER);
    }

    /// Drains and applies controller/service events, including app-only overlays.
    pub fn apply_events(&mut self) {
        let _watch = crate::watchdog::ui("apply events");
        let events = self.runtime.drain_events();
        // A position report must not rebuild the settings view: only another
        // song or play state can change what it shows.
        let mut invalidate = false;
        for event in &events {
            match event {
                UiEvent::PlayerState(state) => {
                    let id = state.track.as_ref().map(|track| track.id.as_str());
                    let seen = self.settings_player.as_ref();
                    if seen
                        .is_none_or(|(old, was)| old.as_deref() != id || *was != state.track_state)
                    {
                        self.settings_player = Some((id.map(str::to_owned), state.track_state));
                        invalidate = true;
                    }
                }
                _ => invalidate = true,
            }
        }
        if invalidate {
            self.invalidate_settings_view();
        }
        let secret_version = self.settings_version();
        let secret_cache_stale = {
            let guard = self.settings_cache.lock().unwrap_or_else(PoisonError::into_inner);
            guard.as_ref().is_some_and(|(_, version, _)| *version != secret_version)
        };
        if secret_cache_stale {
            self.invalidate_settings_view();
        }
        let mut lyrics_dirty = false;
        for event in events {
            match &event {
                UiEvent::PageLoaded { .. } => {
                    self.artwork.set_offline(false);
                    self.artwork_prefetch_dirty = true;
                }
                UiEvent::PageFailed { error: ApiError::Offline, .. } => {
                    self.artwork.set_offline(true);
                }
                UiEvent::Home(_) | UiEvent::LibrarySidebar(_) | UiEvent::Focus(_) => {
                    self.artwork_prefetch_dirty = true;
                }
                UiEvent::PlayerState(state) => {
                    let key = state
                        .track
                        .as_ref()
                        .map(|track| (track.id.clone(), track.best_thumbnail().map(str::to_owned)));
                    if self.last_prefetch_track != key {
                        self.last_prefetch_track = key;
                        self.artwork_prefetch_dirty = true;
                    }
                }
                _ => {}
            }
            match &event {
                UiEvent::LegacyImportAvailable { keys } => {
                    if self.import_dialog.is_none() {
                        self.import_dialog = Some(ImportDialogView {
                            kind: ImportDialogKind::Ask,
                            preview_keys: keys.clone(),
                        });
                    }
                }
                UiEvent::PageFailed { error: ApiError::Offline, .. } => {
                    self.shell.offline = Some(OfflineView {
                        title: OFFLINE_TITLE.into(),
                        message: OFFLINE_MESSAGE.into(),
                        cached_content_available: true,
                    });
                }
                // The stop notice and its Reset are on Settings > Playback.
                UiEvent::PageFailed { error, .. } if error.is_stopped() => {
                    self.shell.offline = None;
                    self.settings_state.active_tab = SettingsTab::Playback;
                    self.open_settings();
                }
                UiEvent::PageLoaded { .. } => {
                    self.shell.offline = None;
                }
                UiEvent::AuthorizationRequest(request) => {
                    self.authorize_open.insert(request.request_id.clone());
                    self.runtime.lifecycle().request_attention();
                }
                UiEvent::AuthorizationResolved { request_id, .. } => {
                    self.authorize_open.remove(request_id);
                }
                // The updater never opens a window or popup: progress and results are
                // shown only in Settings > About, and background checks stay silent.
                UiEvent::UpdaterState(_) => {}
                UiEvent::LyricsLoading { .. }
                | UiEvent::LyricsLoaded { .. }
                | UiEvent::LyricsFailed { .. } => lyrics_dirty = true,
                _ => {}
            }
            // For main.log: a shown page must not blank without a reason.
            if self.shell.vm.content.is_ready() {
                match &event {
                    UiEvent::PageLoading { route } if *route == self.shell.vm.route => {
                        ytm_log::info!("shown page replaced by loading: account or session change");
                    }
                    UiEvent::Navigated { kind: NavigationKind::Reload, .. } => {
                        ytm_log::info!("shown page replaced by loading: refresh");
                    }
                    _ => {}
                }
            }
            self.shell.vm.apply_event(event);
        }
        self.shell.vm.player.stream_detail =
            self.runtime.now_playing_audio().map(|playing| playing.summary);
        self.shell.vm.player.speed =
            crate::engine::AudioSettings::from_store(self.runtime.store()).speed;
        self.update_preparing(Instant::now());
        // The title-bar restart button follows only the published updater state, so a
        // background check's transient states never toggle it (no layout shift).
        self.shell.update_ready =
            self.shell.vm.updater.state == ytm_update::UpdateState::Downloaded.as_str();
        // Authorization windows whose request timed out are closed (and already denied
        // by the broker).
        if !self.authorize_open.is_empty() {
            let pending: HashSet<String> = self
                .runtime
                .services()
                .authorizer()
                .pending()
                .into_iter()
                .map(|request| request.request_id)
                .collect();
            self.authorize_open.retain(|id| pending.contains(id));
        }
        self.miniplayer_open = self.runtime.is_miniplayer_open();
        self.shell.unresponsive = self.runtime.view_unresponsive();
        let pages_ready = self.pages.lock().unwrap_or_else(PoisonError::into_inner).is_some();
        if pages_ready {
            if lyrics_dirty {
                self.sync_pages_lyrics();
            }
            self.sync_playlist_choices();
        }
    }

    /// The settings window view model built from the real store and services.
    ///
    /// The view is cached briefly so painting the settings window does not read the
    /// keyring, secret store and OS shortcut state on every frame; actions and
    /// service events invalidate it immediately.
    pub fn settings_view(&self) -> SettingsView {
        const TTL: Duration = Duration::from_millis(500);
        let secret_version = self.settings_version();
        {
            let guard = self.settings_cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((built_at, cached_version, view)) = guard.as_ref()
                && *cached_version == secret_version
                && built_at.elapsed() < TTL
            {
                return view.clone();
            }
        }
        let view = settings_view(&self.runtime);
        *self.settings_cache.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((Instant::now(), secret_version, view.clone()));
        view
    }

    /// Changes when something outside the store changes what Settings shows.
    fn settings_version(&self) -> u64 {
        self.runtime
            .services()
            .secret_status_version()
            .wrapping_add(self.runtime.premium_revision())
    }

    fn invalidate_settings_view(&self) {
        *self.settings_cache.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The miniplayer view model from the real player state.
    pub fn miniplayer_view(&self) -> MiniplayerView {
        miniplayer_view(&self.runtime, self.miniplayer_pinned)
    }

    /// The changelog view model from the cached updater feed (fetched off the UI
    /// thread once when the window opens).
    pub fn changelog_view(&self) -> ChangelogView {
        let previous = self.runtime.store().get_string("metadata.appVersion").unwrap_or_default();
        if let Some(changelog) = self.runtime.services().cached_changelog(&previous) {
            ChangelogView { version: changelog.name, notes: changelog.notes }
        } else {
            self.runtime.services().request_changelog(&previous);
            ChangelogView { version: previous, notes: String::new() }
        }
    }

    /// The crash screen view model.
    pub fn crash_view(&self) -> CrashView {
        let redactor = ytm_log::Redactor::new();
        let message = redactor.apply(
            &self
                .runtime
                .lifecycle()
                .crash_message()
                .unwrap_or_else(|| "An unexpected error occurred.".to_string()),
        );
        let stack = self
            .runtime
            .lifecycle()
            .crash_stack()
            .map(|stack| redactor.apply(&stack))
            .unwrap_or_default();
        CrashView {
            environment: vec![
                format!("version {}", ytm_store::DEFAULT_APP_VERSION),
                std::env::consts::OS.to_string(),
                "Native".into(),
            ],
            message,
            stack,
            dev_build: cfg!(debug_assertions),
        }
    }

    /// The pending authorization request views, in broker order.
    pub fn authorization_views(&self) -> Vec<AuthorizeRequestView> {
        self.runtime
            .services()
            .authorizer()
            .pending()
            .into_iter()
            .map(|request| AuthorizeRequestView {
                request_id: request.request_id,
                app_name: request.app_name,
                code: request.code,
                seconds_remaining: None,
            })
            .collect()
    }

    /// The updater splash view.
    pub fn updater_view(&self) -> UpdateWindowView {
        let view = self.runtime.services().updater_view();
        if view.disabled {
            return UpdateWindowView::NotConfigured(
                view.disabled_reason.clone().unwrap_or_else(|| "updates not configured".into()),
            );
        }
        match view.state.as_str() {
            "checking" | "idle" => UpdateWindowView::Checking,
            "available" => UpdateWindowView::Downloading,
            "not-available" | "not_available" => UpdateWindowView::NoUpdates,
            "downloaded" => UpdateWindowView::Restarting,
            "error" => UpdateWindowView::Error,
            _ => UpdateWindowView::Checking,
        }
    }

    fn notify(&self, kind: ToastKind, message: impl Into<String>) {
        self.runtime.channel().push(UiEvent::Toast(Toast {
            kind,
            message: message.into(),
            ..Toast::default()
        }));
    }

    fn set_store_value(&mut self, key: &str, value: serde_json::Value) {
        self.invalidate_settings_view();
        match self.runtime.store().set(key, value) {
            Ok(()) => {
                self.runtime.follow_setting(key);
                if key == "playback.speed" {
                    self.shell.vm.player.speed =
                        crate::engine::AudioSettings::from_store(self.runtime.store()).speed;
                }
                if ytm_store::schema::spec(key).is_some_and(|spec| spec.restart_required) {
                    self.settings_state.restart_banner = true;
                }
                match key {
                    "general.disableHardwareAcceleration" => {
                        ytm_log::info!(
                            "general.disableHardwareAcceleration stored; applies to the player host on next start (Windows passes WebView2 --disable-gpu; Linux uses WebKitGTK software env; restart-required policy)"
                        );
                    }
                    "playback.enableSpeakerFill" => {
                        ytm_log::info!(
                            "playback.enableSpeakerFill stored; Windows passes the Chromium test flag --try-supported-channel-layouts to WebView2 on next start (restart-required); WebKitGTK/macOS do not support it"
                        );
                    }
                    _ => {}
                }
            }
            Err(error) => {
                ytm_log::warn!("could not save setting {key}: {error}");
                self.notify(ToastKind::Error, "Couldn't save that setting. Try again.".to_string())
            }
        }
    }

    /// The reset shows only once the stop marker is deleted.
    fn reset_engine_stop(&mut self) {
        let channel = self.runtime.channel().clone();
        let controller = self.runtime.controller().clone();
        let unconfirmed = self.shell.vm.account_unconfirmed;
        self.runtime.reset_native_stop_then(move |result| {
            let (kind, message) = match result {
                Ok(()) => {
                    // Load again what the stop held back.
                    if unconfirmed {
                        controller.dispatch(UiAction::RetryAccountVerification);
                    }
                    controller.dispatch(UiAction::Refresh);
                    (ToastKind::Success, "Reset. You can try playing again.")
                }
                Err(error) => {
                    ytm_log::warn!("could not reset the playback stop: {error}");
                    (ToastKind::Error, "Couldn't reset it. Try again.")
                }
            };
            channel.push(UiEvent::Toast(Toast {
                kind,
                message: message.into(),
                ..Toast::default()
            }));
        });
    }

    /// The shell can take seconds: the result arrives as a toast.
    fn change_start_menu_shortcut(&self, install: bool) {
        let channel = self.runtime.channel().clone();
        self.runtime.services().after_settings(move || {
            let (kind, message) = if install {
                match ytm_os::install_start_menu_shortcut() {
                    Ok(path) => (
                        ToastKind::Success,
                        format!("Start menu shortcut created: {}", path.display()),
                    ),
                    Err(error) => {
                        ytm_log::warn!("Start menu shortcut failed: {error}");
                        (ToastKind::Error, format!("Could not create Start menu shortcut: {error}"))
                    }
                }
            } else {
                match ytm_os::remove_start_menu_shortcut() {
                    Ok(true) => (ToastKind::Info, "Start menu shortcut removed".to_owned()),
                    Ok(false) => (ToastKind::Info, "No Start menu shortcut to remove".to_owned()),
                    Err(error) => {
                        (ToastKind::Error, format!("Could not remove Start menu shortcut: {error}"))
                    }
                }
            };
            channel.push(UiEvent::Toast(Toast { kind, message, ..Toast::default() }));
        });
    }

    /// The shell can take seconds (a browser starting, a shell extension), so
    /// it is asked off the window thread; a failure arrives as a toast.
    fn open_external(&self, url: &str, policy: ytm_os::ExternalLinkPolicy) {
        let channel = self.runtime.channel().clone();
        let url = url.to_owned();
        let spawned = std::thread::Builder::new().name("ytm-open-link".into()).spawn(move || {
            if let Err(error) = ytm_os::external::open_external(&url, policy) {
                ytm_log::warn!("could not open external link: {error}");
                let message = "That link can't be opened here.".to_string();
                channel.push(UiEvent::Toast(Toast {
                    kind: ToastKind::Error,
                    message,
                    ..Toast::default()
                }));
            }
        });
        if let Err(error) = spawned {
            ytm_log::warn!("could not open external link: {error}");
        }
    }

    /// Opens a web link from the sign-in screen in the default browser.
    pub fn open_sign_in_link(&self, url: &str) {
        self.open_external(url, ytm_os::ExternalLinkPolicy::SignIn);
    }

    /// Handles one action from the shell chrome.
    pub fn handle_shell_action(&mut self, action: ShellAction) {
        let _watch = crate::watchdog::ui("window action");
        match action {
            ShellAction::Ui(UiAction::OpenSettings) => self.open_settings(),
            ShellAction::Ui(UiAction::CloseSettings) => self.settings_open = false,
            ShellAction::OpenMiniplayer => {
                self.settings_open = false;
                self.runtime.open_miniplayer();
                self.miniplayer_open = true;
            }
            ShellAction::RestartToUpdate => self.runtime.restart_to_update(),
            ShellAction::DismissToast(index) => self.shell.vm.dismiss_toast(index),
            ShellAction::SetSidebarCollapsed(value) => {
                self.shell.sidebar_collapsed = value;
                self.save_sidebar("appearance.sidebarCollapsed", value.into());
            }
            ShellAction::SetSidebarWidth(width) => {
                let (min, max) = ytm_store::schema::SIDEBAR_WIDTH_RANGE;
                let width = i64::from(width).clamp(min, max);
                self.shell.sidebar_width = width as f32;
                self.save_sidebar("appearance.sidebarWidth", width.into());
            }
            ShellAction::SetSidebarView(view) => {
                self.shell.sidebar_view = view;
                let name = match view {
                    SidebarView::Tiles => "tiles",
                    SidebarView::List => "list",
                };
                self.save_sidebar("appearance.sidebarView", name.into());
            }
            ShellAction::Offline(OfflineAction::Retry) => {
                self.shell.offline = None;
                self.runtime.controller().dispatch(UiAction::Refresh);
            }
            ShellAction::Offline(OfflineAction::OpenSettings) => self.open_settings(),
            ShellAction::Ui(action) => self.runtime.perform(&mut self.shell.vm, action),
        }
    }

    /// Saves one sidebar preference, without a toast or a rewrite when unchanged.
    fn save_sidebar(&mut self, key: &str, value: serde_json::Value) {
        if self.runtime.store().get(key).as_ref() == Some(&value) {
            return;
        }
        if let Err(error) = self.runtime.store().set(key, value) {
            ytm_log::warn!("could not save setting {key}: {error}");
        }
    }

    fn open_settings(&mut self) {
        if !self.settings_open {
            self.settings_open = true;
            self.invalidate_settings_view();
            self.runtime.services().refresh_secret_status();
        }
    }

    /// The memory/renderer attribution line for the log and "Copy build info".
    pub fn diagnostics_line(&self, ctx: &egui::Context) -> String {
        let (used, budget) = self
            .artwork
            .with_store(|store| (store.stats().memory_bytes, store.memory_budget()))
            .unwrap_or((0, 0));
        crate::diag::line(ctx, used, budget)
    }

    /// Build identity plus the attribution line, ready for the clipboard.
    pub fn build_info_text(&self, ctx: &egui::Context) -> String {
        let build = crate::build_info::current();
        format!(
            "VYRO {} ({}) commit={} build=\"{}\"\n{}",
            build.version,
            build.platform,
            build.commit.as_deref().unwrap_or("unknown"),
            option_env!("YTMD_BUILD_VARIANT").unwrap_or("Standard build"),
            self.diagnostics_line(ctx)
        )
    }

    /// Handles one settings-window action.
    pub fn handle_settings_action(&mut self, action: SettingsAction) {
        let _watch = crate::watchdog::ui(settings_action_name(&action));
        self.invalidate_settings_view();
        match action {
            SettingsAction::Close => self.settings_open = false,
            // Needs the egui context for the clipboard; the shell handles it.
            SettingsAction::CopyBuildInfo => {}
            SettingsAction::RestartApp => self.runtime.request_restart(),
            SettingsAction::SetBool { key, value } => {
                self.set_store_value(key, serde_json::Value::Bool(value));
            }
            SettingsAction::SetInteger { key, value } => {
                self.set_store_value(key, serde_json::json!(value));
            }
            SettingsAction::SetString { key, value } => {
                self.set_store_value(key, serde_json::Value::String(value));
            }
            SettingsAction::SetNumber { key, value } => {
                self.set_store_value(key, serde_json::json!(value));
            }
            SettingsAction::SetNullableString { key, value } => {
                self.set_store_value(
                    key,
                    value.map(serde_json::Value::String).unwrap_or(serde_json::Value::Null),
                );
            }
            SettingsAction::SetCompanionAuthWindowEnabled(enabled) => {
                self.runtime.services().set_companion_auth_window(enabled);
            }
            SettingsAction::RevokeCompanion { app_id } => {
                self.runtime.services().revoke_companion(&app_id);
            }
            SettingsAction::ApplyAudioQualityNow => self.runtime.apply_audio_quality_now(),
            SettingsAction::ResetRecommendations => {
                self.runtime.controller().reset_recommendations();
            }
            SettingsAction::RetryCompanionServer => self.runtime.services().retry_companion(),
            SettingsAction::RetryDiscord => self.runtime.services().retry_discord(),
            SettingsAction::InstallStartMenuShortcut => self.change_start_menu_shortcut(true),
            SettingsAction::RemoveStartMenuShortcut => self.change_start_menu_shortcut(false),
            SettingsAction::CheckForUpdates => {
                let _ = self.runtime.services().check_updates_manually();
            }
            SettingsAction::RestartToUpdate => self.runtime.restart_to_update(),
            SettingsAction::OpenUrl(url) => {
                self.open_external(&url, ytm_os::ExternalLinkPolicy::Settings);
            }
            SettingsAction::ResetNativeEngineStop => self.reset_engine_stop(),
        }
        self.invalidate_settings_view();
    }

    /// Handles an authorization window decision.
    pub fn handle_authorize_action(&mut self, request_id: &str, action: AuthorizeAction) {
        let allow = matches!(action, AuthorizeAction::Allow);
        self.runtime.perform(
            &mut self.shell.vm,
            UiAction::RespondAuthorization { request_id: request_id.to_string(), allow },
        );
        self.authorize_open.remove(request_id);
    }

    /// Handles an old-app import dialog action.
    pub fn handle_import_action(&mut self, action: ImportAction) {
        match action {
            ImportAction::Migrate => match self.runtime.resolve_legacy_import_choice(true) {
                Some(Ok(_)) => {
                    if let Some(dialog) = self.import_dialog.as_mut() {
                        dialog.kind = ImportDialogKind::Success;
                    }
                }
                Some(Err(detail)) => {
                    if let Some(dialog) = self.import_dialog.as_mut() {
                        dialog.kind = ImportDialogKind::Failed { detail };
                    }
                }
                None => self.import_dialog = None,
            },
            ImportAction::Skip => {
                let _ = self.runtime.resolve_legacy_import_choice(false);
                self.import_dialog = None;
            }
            ImportAction::Acknowledge => self.import_dialog = None,
        }
    }

    /// Handles an integration error dialog action.
    pub fn handle_integration_error_action(&mut self, name: &str, action: IntegrationErrorAction) {
        match action {
            IntegrationErrorAction::Acknowledge => {
                self.runtime.perform(
                    &mut self.shell.vm,
                    UiAction::DismissIntegrationError { name: name.to_string() },
                );
            }
        }
    }

    /// Handles a miniplayer action.
    pub fn handle_miniplayer_action(&mut self, action: MiniplayerAction) {
        match action {
            MiniplayerAction::Close => {
                self.runtime.close_miniplayer();
                if !self.runtime.lifecycle().is_visible() {
                    let _ = self.runtime.lifecycle().show_window();
                }
                self.miniplayer_open = false;
            }
            MiniplayerAction::SetPinned(pinned) => self.miniplayer_pinned = pinned,
            MiniplayerAction::SeekTo(seconds) => {
                self.runtime.perform(&mut self.shell.vm, UiAction::SeekTo(seconds))
            }
            MiniplayerAction::SetVolume(volume) => {
                self.runtime.perform(&mut self.shell.vm, UiAction::SetVolume(volume))
            }
            MiniplayerAction::ToggleMute => {
                self.runtime.perform(&mut self.shell.vm, UiAction::ToggleMute)
            }
            MiniplayerAction::Previous => {
                self.runtime.perform(&mut self.shell.vm, UiAction::Previous)
            }
            MiniplayerAction::PlayPause => {
                self.runtime.perform(&mut self.shell.vm, UiAction::PlayPause)
            }
            MiniplayerAction::Next => self.runtime.perform(&mut self.shell.vm, UiAction::Next),
            MiniplayerAction::CycleRepeat => {
                self.runtime.perform(&mut self.shell.vm, UiAction::CycleRepeatMode)
            }
        }
    }

    /// Handles a changelog window action.
    pub fn handle_changelog_action(&mut self, action: ChangelogAction) {
        match action {
            ChangelogAction::Close => self.runtime.lifecycle().close_changelog(),
            ChangelogAction::OpenUrl(url) => {
                self.open_external(&url, ytm_os::ExternalLinkPolicy::Changelog);
            }
        }
    }

    /// Handles a crash screen action.
    pub fn handle_crash_action(&mut self, action: CrashAction) {
        match action {
            CrashAction::CopyAndExit | CrashAction::Exit => {
                self.runtime.lifecycle().request_quit();
            }
            CrashAction::CopyAndContinue | CrashAction::Continue => {
                self.runtime.lifecycle().clear_crash_screen();
                self.runtime.state().clear_blocked();
            }
        }
    }

    /// Handles a splash action (the load-error Refresh button, F353).
    pub fn handle_splash_action(&mut self, action: SplashAction) {
        match action {
            SplashAction::Refresh => self.runtime.refresh_view(),
        }
    }

    /// Handles an offline overlay action (also reachable via [`ShellAction::Offline`]).
    pub fn handle_offline_action(&mut self, action: OfflineAction) {
        match action {
            OfflineAction::Retry => {
                self.shell.offline = None;
                self.runtime.controller().dispatch(UiAction::Refresh);
            }
            OfflineAction::OpenSettings => self.open_settings(),
        }
    }

    /// Current UI integration error to show in the modal dialog.
    pub fn integration_error(&self) -> Option<(String, IntegrationErrorView)> {
        let error = self.shell.vm.integration_errors.first()?;
        Some((
            error.name.clone(),
            IntegrationErrorView {
                integration: error.display_name.clone(),
                detail: error.detail.clone(),
            },
        ))
    }
}

/// A fixed name for the watchdog log; never includes values.
fn settings_action_name(action: &SettingsAction) -> &'static str {
    match action {
        SettingsAction::SetBool { key, .. }
        | SettingsAction::SetInteger { key, .. }
        | SettingsAction::SetString { key, .. }
        | SettingsAction::SetNumber { key, .. }
        | SettingsAction::SetNullableString { key, .. } => key,
        SettingsAction::CheckForUpdates | SettingsAction::RestartToUpdate => "update",
        SettingsAction::RestartApp => "restart",
        _ => "settings action",
    }
}

/// Builds the settings view model from the real store and services.
#[allow(clippy::field_reassign_with_default)]
pub fn settings_view(runtime: &Runtime) -> SettingsView {
    let store = runtime.store();
    let services = runtime.services();
    let secret_status = services.secret_status();
    let mut view = SettingsView::default();
    view.platform = UiPlatform::current();
    view.safe_storage_available = secret_status.safe_storage_available;
    view.hide_to_tray_on_close = store.get_bool("general.hideToTrayOnClose").unwrap_or(false);
    view.start_on_boot = store.get_bool("general.startOnBoot").unwrap_or(false);
    if let Some(graphics) = store.get_string(crate::graphics::SETTING) {
        view.graphics = graphics;
    }
    view.tray_icon_style = store.get_number("appearance.trayIconStyle").unwrap_or(0);
    view.continue_where_left_off =
        store.get_bool("playback.continueWhereYouLeftOff").unwrap_or(true);
    view.continue_where_left_off_paused =
        store.get_bool("playback.continueWhereYouLeftOffPaused").unwrap_or(true);
    view.progress_in_taskbar = store.get_bool("playback.progressInTaskbar").unwrap_or(false);
    view.low_power_animation = store.get_bool("playback.lowPowerAnimation").unwrap_or(true);
    view.report_history = store.get_bool("playback.reportHistory").unwrap_or(true);
    view.audio = audio_quality_view(runtime);
    view.autoplay_recommendations =
        store.get_bool("playback.autoplayRecommendations").unwrap_or(true);
    view.recommendations_enabled = store.get_bool("recommendations.enabled").unwrap_or(true);
    view.signed_in = runtime.controller().current_session().is_some();
    view.native_stop_reason = runtime.engine_stop_reason();
    view.native_stop_active = view.native_stop_reason.is_some();
    view.companion_server_enabled =
        store.get_bool("integrations.companionServerEnabled").unwrap_or(false);
    view.companion_server_cors_wildcard_enabled =
        store.get_bool("integrations.companionServerCORSWildcardEnabled").unwrap_or(true);
    view.discord_presence_enabled =
        store.get_bool("integrations.discordPresenceEnabled").unwrap_or(false);
    view.enhanced_media_service_enabled =
        store.get_bool("integrations.enhancedMediaServiceEnabled").unwrap_or(true);
    view.shortcuts = std::array::from_fn(|index| {
        store.get_string(ALL_SHORTCUT_SLOTS[index].store_key()).unwrap_or_default()
    });
    view.shortcut_failures = std::array::from_fn(|_| None);
    for failure in services.os().shortcut_failures() {
        let index = match failure.action() {
            ytm_os::ShortcutAction::PlayPause => 0,
            ytm_os::ShortcutAction::Next => 1,
            ytm_os::ShortcutAction::Previous => 2,
            ytm_os::ShortcutAction::ThumbsUp => 3,
            ytm_os::ShortcutAction::ThumbsDown => 4,
            ytm_os::ShortcutAction::VolumeUp => 5,
            ytm_os::ShortcutAction::VolumeDown => 6,
            ytm_os::ShortcutAction::VolumeMute => 7,
            ytm_os::ShortcutAction::ToggleShuffle => 8,
            ytm_os::ShortcutAction::ToggleRepeat => 9,
        };
        let kind = match &failure {
            ytm_os::ShortcutFailure::Invalid { .. } => ShortcutFailureKind::Invalid,
            ytm_os::ShortcutFailure::Unmappable { .. } => ShortcutFailureKind::Unmappable,
            ytm_os::ShortcutFailure::Taken { .. } => ShortcutFailureKind::Taken,
            ytm_os::ShortcutFailure::Unsupported { .. } => ShortcutFailureKind::Unsupported,
        };
        view.shortcut_failures[index] =
            Some(ShortcutFailureView { kind, message: failure.to_string() });
    }
    let backend = services.os().shortcut_backend();
    view.shortcut_backend_note = if backend.available { None } else { Some(backend.note) };
    view.companion_status = match services.companion().status() {
        ytm_companion::CompanionStatus::Disabled => CompanionUiStatus::Disabled,
        ytm_companion::CompanionStatus::Starting => CompanionUiStatus::Starting,
        ytm_companion::CompanionStatus::Running { http_addr, mdns } => CompanionUiStatus::Running {
            http_addr: http_addr.to_string(),
            mdns: match mdns {
                ytm_companion::MdnsStatus::Disabled => UiMdnsStatus::Disabled,
                ytm_companion::MdnsStatus::Running => UiMdnsStatus::Running,
                ytm_companion::MdnsStatus::Failed { error } => UiMdnsStatus::Failed { error },
            },
        },
        ytm_companion::CompanionStatus::Failed { error } => CompanionUiStatus::Failed { error },
    };
    view.companion_auth_window_enabled = services.companion().is_auth_window_enabled();
    view.companion_tokens = secret_status
        .companion_tokens
        .into_iter()
        .map(|token| CompanionTokenView {
            app_id: token.app_id,
            app_name: token.app_name,
            app_version: token.app_version,
        })
        .collect();
    view.discord_connection_failed = services.discord().connection_failed();
    let updater = services.updater_view();
    view.update_disabled_reason = updater.disabled_reason.clone();
    view.update_state = match updater.state.as_str() {
        "checking" => UpdateViewState::Checking,
        "available" => UpdateViewState::Available,
        "not-available" | "not_available" => UpdateViewState::NotAvailable,
        "downloaded" => UpdateViewState::Downloaded,
        "error" => UpdateViewState::Error,
        _ => UpdateViewState::Idle,
    };
    view.update_source_github = updater.github;
    view.update_error = updater.error;
    view.update_available_version = updater.version;
    view.update_release_notes = updater.notes;
    let build = crate::build_info::current();
    view.about = AboutInfo {
        version: build.version,
        branch: build.branch,
        commit: build.commit,
        platform: build.platform,
        renderer: build.renderer,
        variant: option_env!("YTMD_BUILD_VARIANT")
            .unwrap_or("Standard build (web player only)")
            .to_string(),
    };
    view
}

/// Settings > Playback > Audio quality: what is stored and what really plays.
fn audio_quality_view(runtime: &Runtime) -> AudioQualityView {
    let stored = crate::engine::AudioSettings::from_store(runtime.store());
    let playing = runtime.now_playing_audio();
    let loudness = runtime.loudness_status();
    let premium = runtime.premium_view();
    let (mut premium_status, signed_in) = premium.unwrap_or_default();
    if stored.premium && stored.level != "best" {
        premium_status = "On, but only used with quality set to Best available.".to_owned();
    }
    AudioQualityView {
        premium_status,
        premium_signed_in: signed_in,
        premium_warning_accepted: runtime
            .store()
            .get_bool("playback.premiumWarningAccepted")
            .unwrap_or(false),
        level: stored.level,
        format: stored.format,
        premium: stored.premium,
        premium_streams_available: crate::engine::premium_streams_available(),
        prefer_album_versions: stored.prefer_album_versions,
        transition: stored.transition,
        crossfade_seconds: stored.crossfade_seconds,
        speed: stored.speed,
        loudness_normalization: stored.loudness_normalization,
        loudness_target_lufs: stored.loudness_target_lufs,
        loudness_measured_lufs: loudness.and_then(|status| status.measured_lufs),
        loudness_gain_db: loudness.map(|status| status.gain_db),
        loudness_live: loudness.is_some_and(|status| status.live),
        now_playing: playing.as_ref().map(|playing| playing.summary.clone()),
        note: playing.as_ref().and_then(|playing| playing.note.clone()),
        can_apply_now: playing.is_some_and(|playing| playing.outdated),
    }
}

/// Builds the miniplayer view model from the real player state.
pub fn miniplayer_view(runtime: &Runtime, pinned: bool) -> MiniplayerView {
    miniplayer_view_of(&runtime.player_state(), pinned)
}

/// [`miniplayer_view`] of a state already at hand, for the frame path.
pub fn miniplayer_view_of(state: &PlayerState, pinned: bool) -> MiniplayerView {
    let track = state.track.as_ref();
    let seed = track.map(|track| {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in track.id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    });
    MiniplayerView {
        title: track.map(|track| track.title.clone()),
        author: track.map(|track| track.author.clone()),
        thumbnail_url: track.and_then(|track| track.best_thumbnail().map(str::to_owned)),
        art_seed: seed.unwrap_or(0x5eed_1234),
        track_state: match state.track_state {
            VideoState::Playing => PlaybackStateView::Playing,
            VideoState::Buffering => PlaybackStateView::Buffering,
            VideoState::Paused => PlaybackStateView::Paused,
            VideoState::Unknown => PlaybackStateView::Unknown,
        },
        duration_secs: track.map(|track| f64::from(track.duration_seconds)).unwrap_or(0.0),
        progress_secs: state.video_progress,
        volume: state.volume,
        muted: state.muted,
        repeat_mode: match state.queue.as_ref().map(|queue| queue.repeat_mode) {
            Some(ytm_core::RepeatMode::All) => RepeatModeView::All,
            Some(ytm_core::RepeatMode::One) => RepeatModeView::One,
            _ => RepeatModeView::None,
        },
        pinned,
        wayland: matches!(SessionKind::detect(), SessionKind::Wayland),
    }
}

/// Dynamic window title (F414): `"<title> - <author> | VYRO"` (plus
/// `" - Miniplayer"` for the miniplayer window) only when full metadata exists.
pub fn window_title(state: &PlayerState, miniplayer: bool) -> String {
    let suffix = if miniplayer { "VYRO - Miniplayer" } else { "VYRO" };
    match state.track.as_ref().filter(|track| {
        track.metadata_filled && !track.title.trim().is_empty() && !track.author.trim().is_empty()
    }) {
        Some(track) => format!("{} - {} | {suffix}", track.title, track.author),
        None => suffix.to_string(),
    }
}

/// Miniplayer aspect-ratio lock (F049): MusicVideo 16:9, MusicAudio 1:1.
pub fn miniplayer_aspect_ratio(video_type: VideoType) -> Option<f32> {
    match video_type {
        VideoType::MusicVideo => Some(16.0 / 9.0),
        VideoType::MusicAudio => Some(1.0),
        _ => None,
    }
}

/// Minimum miniplayer width/height from the window spec.
pub const MINI_MIN: f32 = 240.0;

/// Adjusts a resized miniplayer size to its aspect ratio, never below 240 px.
pub fn lock_miniplayer_aspect(width: f32, _height: f32, ratio: f32) -> (f32, f32) {
    let width = width.max(MINI_MIN);
    let height = (width / ratio).max(MINI_MIN);
    (width, height)
}

/// Where the miniplayer should open: saved bounds (clamped to 240×240) or centred
/// on the main window when there is no saved position.
pub fn miniplayer_initial_bounds(runtime: &Runtime) -> ytm_core::Rect {
    let state = runtime.state();
    if state.read().miniplayer_window_bounds.is_some() {
        return state.miniplayer_bounds(&[]);
    }
    let main = state.main_window_bounds(&[]);
    let width = 600u32;
    let height = 400u32;
    let x = main.x + (main.width.saturating_sub(width) / 2) as i32;
    let y = main.y + (main.height.saturating_sub(height) / 2) as i32;
    ytm_core::Rect { x, y, width, height }
}

/// Formats seconds as `m:ss` / `h:mm:ss` (for tests and snapshots).
pub fn format_clock(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::Track;

    #[test]
    fn dynamic_titles_follow_full_metadata() {
        let mut state = PlayerState::default();
        assert_eq!(window_title(&state, false), "VYRO");
        assert_eq!(window_title(&state, true), "VYRO - Miniplayer");
        let mut track = Track::placeholder("v1");
        track.title = "Song".into();
        track.author = "Artist".into();
        track.metadata_filled = false;
        state.track_state = VideoState::Playing;
        state.track = Some(track.clone());
        assert_eq!(window_title(&state, false), "VYRO");
        track.metadata_filled = true;
        state.track = Some(track);
        assert_eq!(window_title(&state, false), "Song - Artist | VYRO");
        assert_eq!(window_title(&state, true), "Song - Artist | VYRO - Miniplayer");
    }

    #[test]
    fn miniplayer_aspect_lock_matches_video_and_audio() {
        assert_eq!(miniplayer_aspect_ratio(VideoType::MusicVideo), Some(16.0 / 9.0));
        assert_eq!(miniplayer_aspect_ratio(VideoType::MusicAudio), Some(1.0));
        assert_eq!(miniplayer_aspect_ratio(VideoType::MusicUploaded), None);
        let (w, h) = lock_miniplayer_aspect(640.0, 400.0, 16.0 / 9.0);
        assert!((w / h - 16.0 / 9.0).abs() < 0.01);
        let (w, h) = lock_miniplayer_aspect(100.0, 100.0, 1.0);
        assert_eq!((w, h), (240.0, 240.0));
    }
}
