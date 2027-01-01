//! Real pages/player-bar slots and the shared artwork store.
//!
//! The shell keeps its page and player-bar seams; this module supplies the real
//! implementations from `ytm-ui::pages` and `ytm-ui::widgets` and moves one
//! [`ArtworkStore`] between them so pages and the bar share a single texture
//! cache. The store is created only after the first frame (see
//! [`crate::driver::AppDriver::start_artwork`]) and its memory is cleared when
//! the app hides to the tray.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use egui::{Context, Ui};
use ytm_ui::artwork_prefetch;
use ytm_ui::images::{ArtworkRequest, ArtworkStore};
use ytm_ui::pages::{self, PagesState};
use ytm_ui::shell::{PageSlot, PlayerBarSlot};
use ytm_ui::widgets::player_bar::{PlayerBarState, show_player_bar};
use ytm_ui::{ThemeTokens, UiAction, ViewModel};

/// Most background page-prefetch artwork requests kept waiting for the UI
/// thread; older ones are dropped when a burst overflows this bound.
const MAX_QUEUED_PREFETCH: usize = 64;
/// Artwork requests extracted from one background-prefetched page.
const PREFETCH_PAGE_LIMIT: usize = 16;

/// One artwork store shared by the page slot and the player-bar slot.
#[derive(Clone)]
pub struct SharedArtwork {
    inner: Arc<Mutex<Option<ArtworkStore>>>,
    clears: Arc<AtomicU64>,
    /// Requests queued from background page prefetch, drained on the UI thread
    /// at the start of the next frame.
    pending: Arc<Mutex<Vec<ArtworkRequest>>>,
    offline: Arc<AtomicBool>,
    context: Arc<Mutex<Option<Context>>>,
}

impl Default for SharedArtwork {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            clears: Arc::new(AtomicU64::new(0)),
            pending: Arc::new(Mutex::new(Vec::new())),
            offline: Arc::new(AtomicBool::new(false)),
            context: Arc::new(Mutex::new(None)),
        }
    }
}

impl std::fmt::Debug for SharedArtwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedArtwork")
            .field("started", &self.is_started())
            .field("clears", &self.clear_count())
            .finish()
    }
}

impl SharedArtwork {
    /// An unstarted handle; no store or worker threads exist yet.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Option<ArtworkStore>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Creates the store (after the first frame). Returns `false` if it already exists.
    pub fn start(&self) -> bool {
        self.start_for_window(None)
    }

    /// Creates the store and ties its decoded-texture budget to the window size.
    pub fn start_for_window(&self, window: Option<(u32, u32)>) -> bool {
        let mut guard = self.lock();
        if guard.is_some() {
            return false;
        }
        let mut store = ArtworkStore::new();
        if let Some((width, height)) = window {
            store.set_memory_budget_for_window(width, height);
        }
        if self.offline.load(Ordering::SeqCst) {
            store.set_offline(true);
        }
        *guard = Some(store);
        true
    }

    /// Remembers the UI context for background prefetch wake-ups.
    pub fn set_context(&self, ctx: &Context) {
        if let Ok(mut guard) = self.context.lock()
            && guard.is_none()
        {
            *guard = Some(ctx.clone());
        }
    }

    /// Marks the app offline/online for artwork prefetch (cancelling queued
    /// prefetch when going offline).
    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::SeqCst);
        if offline && let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
        if let Some(store) = self.lock().as_mut() {
            store.set_offline(offline);
        }
    }

    /// Whether prefetch is currently suppressed because the app is offline.
    pub fn is_offline(&self) -> bool {
        self.offline.load(Ordering::SeqCst)
    }

    /// Queues artwork requests found by a background page prefetch. This is
    /// cheap and safe to call from a worker thread; the UI thread turns them
    /// into jobs before the next render.
    pub fn queue_prefetch(&self, requests: impl IntoIterator<Item = ArtworkRequest>) {
        if self.offline.load(Ordering::SeqCst) {
            return;
        }
        let mut added = false;
        if let Ok(mut pending) = self.pending.lock() {
            for request in requests {
                pending.push(request);
                added = true;
            }
            if pending.len() > MAX_QUEUED_PREFETCH {
                let overflow = pending.len() - MAX_QUEUED_PREFETCH;
                pending.drain(..overflow);
            }
        }
        if added
            && let Ok(context) = self.context.lock()
            && let Some(ctx) = context.as_ref()
        {
            ctx.request_repaint();
        }
    }

    /// Extracts and queues the artwork of a page that finished in the
    /// background (a hover/visible prefetch or warm-up tab), bounded per page.
    pub fn prefetch_loaded_page(&self, page: &ytm_ui::LoadedPage) {
        if self.offline.load(Ordering::SeqCst) {
            return;
        }
        let requests = artwork_prefetch::page_requests(page, PREFETCH_PAGE_LIMIT);
        self.queue_prefetch(requests);
    }

    /// Takes up to `max` background-prefetch requests waiting for the UI
    /// thread, leaving any rest queued for the next frame.
    pub fn take_pending_limit(&self, max: usize) -> Vec<ArtworkRequest> {
        let Ok(mut pending) = self.pending.lock() else {
            return Vec::new();
        };
        let take = pending.len().min(max);
        pending.drain(..take).collect()
    }

    /// Whether more background-prefetch requests are still queued.
    pub fn has_pending(&self) -> bool {
        self.pending.lock().map(|pending| !pending.is_empty()).unwrap_or(false)
    }

    /// Sets the store budget to `bytes`.
    pub fn set_budget(&self, bytes: usize) {
        if let Some(store) = self.lock().as_mut() {
            store.set_memory_budget(bytes);
        }
    }

    /// Updates the store budget when the window size changes.
    pub fn set_budget_for_window(&self, width: u32, height: u32) {
        self.set_budget_for_window_state(width, height, false);
    }

    /// Updates the store budget from window size and hidden/minimized state.
    pub fn set_budget_for_window_state(&self, width: u32, height: u32, hidden_or_minimized: bool) {
        let mut guard = self.lock();
        if let Some(store) = guard.as_mut() {
            store.set_memory_budget_for_window_state(width, height, hidden_or_minimized);
        }
    }

    /// Releases workers and the textures off screen (hidden or minimized).
    pub fn release_hidden(&self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
        if let Some(store) = self.lock().as_mut() {
            store.release_hidden();
            self.clears.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Releases all textures/workers (the graphics device was lost).
    pub fn release_resources(&self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
        let mut guard = self.lock();
        if let Some(store) = guard.as_mut() {
            store.release_resources();
            self.clears.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Current store budget, or `None` when not started yet.
    pub fn memory_budget(&self) -> Option<usize> {
        self.lock().as_ref().map(ArtworkStore::memory_budget)
    }

    /// Whether the store has been created.
    pub fn is_started(&self) -> bool {
        self.lock().is_some()
    }

    /// Drops every uploaded texture from memory (tray hide), keeping the disk cache.
    pub fn clear_memory(&self) {
        let mut guard = self.lock();
        if let Some(store) = guard.as_mut() {
            store.clear_memory();
            self.clears.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// How many times [`SharedArtwork::clear_memory`] cleared a live store.
    pub fn clear_count(&self) -> u64 {
        self.clears.load(Ordering::SeqCst)
    }

    /// Runs `f` against the live artwork store, if the app has started it.
    pub fn with_store<R>(&self, f: impl FnOnce(&mut ArtworkStore) -> R) -> Option<R> {
        let mut guard = self.lock();
        guard.as_mut().map(f)
    }
}

/// Page slot backed by `ytm_ui::pages::render`.
pub struct PagesSlot {
    pages: Arc<Mutex<Option<PagesState>>>,
    artwork: SharedArtwork,
}

impl PagesSlot {
    /// Creates a slot that stays empty until `PagesState` is installed after the first frame.
    pub fn new(pages: Arc<Mutex<Option<PagesState>>>, artwork: SharedArtwork) -> Self {
        Self { pages, artwork }
    }
}

impl PageSlot for PagesSlot {
    fn show(&mut self, ui: &mut Ui, vm: &ViewModel, _tokens: &ThemeTokens) -> Vec<UiAction> {
        let mut artwork = self.artwork.lock();
        let Some(store) = artwork.as_mut() else {
            return Vec::new();
        };
        let mut guard = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = guard.as_mut() else {
            return Vec::new();
        };
        std::mem::swap(&mut state.images, &mut *store);
        let actions = pages::render(ui, vm, state);
        std::mem::swap(&mut state.images, &mut *store);
        actions
    }
}

/// Player-bar slot backed by `ytm_ui::widgets::player_bar::show_player_bar`.
pub struct PlayerBarSlotImpl {
    player_bar: Arc<Mutex<Option<PlayerBarState>>>,
    artwork: SharedArtwork,
}

impl PlayerBarSlotImpl {
    /// Creates a slot that stays empty until its state is installed after the first frame.
    pub fn new(player_bar: Arc<Mutex<Option<PlayerBarState>>>, artwork: SharedArtwork) -> Self {
        Self { player_bar, artwork }
    }
}

impl PlayerBarSlot for PlayerBarSlotImpl {
    fn show(&mut self, ui: &mut Ui, vm: &ViewModel, tokens: &ThemeTokens) -> Vec<UiAction> {
        let mut artwork = self.artwork.lock();
        let Some(store) = artwork.as_mut() else {
            return Vec::new();
        };
        let mut guard = self.player_bar.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = guard.as_mut() else {
            return Vec::new();
        };
        std::mem::swap(&mut state.images, &mut *store);
        let mut actions = show_player_bar(ui, &vm.player, tokens, state);
        actions.extend(ytm_ui::widgets::now_card::show_now_card(ui, vm, tokens, state));
        std::mem::swap(&mut state.images, &mut *store);
        drop(guard);
        drop(artwork);
        actions.into_iter().map(|action| map_player_bar_action(action, &vm.player.state)).collect()
    }
}

/// Clamps seeks to what is buffered.
pub fn map_player_bar_action(action: UiAction, state: &ytm_core::PlayerState) -> UiAction {
    match action {
        // The renderer has no buffered-range track yet; clamp seeks here so a click
        // past the buffered end cannot jump into an unbuffered gap.
        UiAction::SeekTo(seconds) => UiAction::SeekTo(state.clamp_seek(seconds)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::{BufferedRange, PlayerState};

    #[test]
    fn player_bar_seeks_are_clamped_to_the_buffered_range() {
        let state = PlayerState {
            buffered_range: Some(BufferedRange::new(0.0, 45.0)),
            ..PlayerState::default()
        };
        assert_eq!(map_player_bar_action(UiAction::Play, &state), UiAction::Play);
        assert_eq!(map_player_bar_action(UiAction::SeekTo(120.0), &state), UiAction::SeekTo(45.0));
        assert_eq!(map_player_bar_action(UiAction::SeekTo(12.0), &state), UiAction::SeekTo(12.0));
    }

    #[test]
    fn shared_artwork_starts_once_and_clears_memory() {
        let artwork = SharedArtwork::new();
        assert!(!artwork.is_started());
        assert!(artwork.start());
        assert!(artwork.is_started());
        assert!(!artwork.start());
        artwork.clear_memory();
        assert_eq!(artwork.clear_count(), 1);
    }

    #[test]
    fn shared_artwork_queues_page_artwork_and_drops_it_offline() {
        use ytm_api::{Artwork, PageToken, PlaylistPage, Track};
        let playlist = ytm_ui::LoadedPage::Playlist(PlaylistPage {
            id: "PL1".into(),
            title: "Mix".into(),
            description: None,
            author: None,
            artwork: Some(Artwork::url("https://i.ytimg.com/vi/cover/hqdefault.jpg", 544, 544)),
            track_count: 1,
            duration_secs: 0,
            like: ytm_api::LikeState::Unknown,
            in_library: false,
            editable: false,
            tracks: vec![Track {
                video_id: "t1".into(),
                title: "Song".into(),
                artists: Vec::new(),
                album: None,
                duration_secs: None,
                artwork: Some(Artwork::url("https://i.ytimg.com/vi/track/hqdefault.jpg", 544, 544)),
                explicit: false,
                is_video: false,
                like: ytm_api::LikeState::Unknown,
                in_library: false,
                set_video_id: None,
                play_count: None,
            }],
            continuation: None::<PageToken>,
            podcast: None,
            play_count: None,
            recommendations: Vec::new(),
        });
        let artwork = SharedArtwork::new();
        artwork.prefetch_loaded_page(&playlist);
        let pending = artwork.take_pending_limit(8);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].size, ytm_ui::artwork_prefetch::SIZE_CARD);
        assert_eq!(pending[1].size, ytm_ui::artwork_prefetch::SIZE_ROW);
        assert!(!artwork.has_pending());

        artwork.set_offline(true);
        artwork.prefetch_loaded_page(&playlist);
        assert!(!artwork.has_pending(), "offline queues no artwork prefetch");
        artwork.set_offline(false);
        artwork.prefetch_loaded_page(&playlist);
        assert!(artwork.has_pending());

        // Bounded queue: a burst keeps at most the newest requests.
        for _ in 0..40 {
            artwork.prefetch_loaded_page(&playlist);
        }
        assert!(artwork.take_pending_limit(1000).len() <= 64);
    }

    #[test]
    fn shared_artwork_budget_has_4k_ceiling_and_shrinks_when_hidden() {
        use ytm_ui::images::{
            HIDDEN_MEMORY_BUDGET_BYTES, MAX_MEMORY_BUDGET_BYTES, memory_budget_for_window,
        };
        let artwork = SharedArtwork::new();
        assert!(artwork.start_for_window(Some((3840, 2160))));
        assert_eq!(artwork.memory_budget(), Some(MAX_MEMORY_BUDGET_BYTES));
        artwork.set_budget_for_window_state(3840, 2160, true);
        assert_eq!(artwork.memory_budget(), Some(HIDDEN_MEMORY_BUDGET_BYTES));
        artwork.set_budget_for_window_state(1280, 800, false);
        assert_eq!(artwork.memory_budget(), Some(memory_budget_for_window(1280, 800)));
        artwork.release_resources();
        assert_eq!(artwork.memory_budget(), Some(HIDDEN_MEMORY_BUDGET_BYTES));
        assert_eq!(artwork.clear_count(), 1);
    }
}
