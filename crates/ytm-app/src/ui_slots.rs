//! Real pages/player-bar slots and the shared artwork store.
//!
//! The shell keeps its page and player-bar seams; this module supplies the real
//! implementations from `ytm-ui::pages` and `ytm-ui::widgets` and moves one
//! [`ArtworkStore`] between them so pages and the bar share a single texture
//! cache. The store is created only after the first frame (see
//! [`crate::driver::AppDriver::start_artwork`]) and its memory is cleared when
//! the app hides to the tray.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use egui::Ui;
use ytm_ui::images::ArtworkStore;
use ytm_ui::pages::{self, PagesState};
use ytm_ui::shell::{PageSlot, PlayerBarSlot};
use ytm_ui::widgets::player_bar::{PlayerBarState, show_player_bar};
use ytm_ui::{ThemeTokens, UiAction, ViewModel};

/// One artwork store shared by the page slot and the player-bar slot.
#[derive(Clone)]
pub struct SharedArtwork {
    inner: Arc<Mutex<Option<ArtworkStore>>>,
    clears: Arc<AtomicU64>,
}

impl Default for SharedArtwork {
    fn default() -> Self {
        Self { inner: Arc::new(Mutex::new(None)), clears: Arc::new(AtomicU64::new(0)) }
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
        *guard = Some(store);
        true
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

    /// Releases all textures/workers (hidden or minimized).
    pub fn release_resources(&self) {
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
