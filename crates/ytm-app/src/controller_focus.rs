//! The controller's side of the Focus mood: community playlists cached for a day.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use ytm_api::{ApiError, Cancellation, SearchFilter, SearchPage};
use ytm_ui::UiEvent;
use ytm_ui::view_model::{FocusVm, Mood, SidebarState};

use super::{Controller, Inner, block_on};

impl Controller {
    /// How long Focus waits between two of its searches (tests shorten it).
    pub fn set_focus_search_gap(&self, gap: Duration) {
        self.inner.focus_search_gap_ms.store(gap.as_millis() as u64, Ordering::Relaxed);
    }

    /// The current mood.
    pub fn focus_mode(&self) -> Mood {
        self.inner.focus_mode()
    }

    /// The current focus playlists view.
    pub fn focus_view(&self) -> FocusVm {
        self.inner.focus_view()
    }

    /// Loads the focus playlists if Focus is open and the cache is stale.
    pub fn start_focus_if_needed(&self) {
        self.inner.start_focus_if_needed();
    }
}

impl Inner {
    fn focus(&self) -> std::sync::MutexGuard<'_, crate::focus::State> {
        self.focus.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn focus_mode(&self) -> Mood {
        self.focus().mode
    }

    pub(super) fn focus_view(&self) -> FocusVm {
        self.focus().view()
    }

    /// Emits the saved Focus mood and cache to a fresh view model.
    pub(super) fn emit_initial_focus(&self) {
        let (mode, view) = {
            let state = self.focus();
            (state.mode, state.view())
        };
        if mode == Mood::Focus {
            self.channel.push(UiEvent::Mood(mode));
            self.channel.push(UiEvent::Focus(Box::new(view)));
        }
    }

    pub(super) fn start_focus_if_needed(self: &Arc<Self>) {
        if self.focus_mode() == Mood::Focus {
            self.ensure_focus_loaded(false);
        }
    }

    pub(super) fn set_mood(self: &Arc<Self>, mood: Mood) {
        let (changed, view) = {
            let mut state = self.focus();
            let changed = state.mode != mood;
            state.mode = mood;
            if mood == Mood::Chill {
                state.epoch = state.epoch.saturating_add(1);
                if let Some(cancel) = state.cancel.take() {
                    cancel.cancel();
                }
                state.reading = false;
                state.status = if state.groups.is_empty() {
                    SidebarState::Loading
                } else {
                    SidebarState::Ready
                };
            }
            if changed {
                state.save();
            }
            (changed, state.view())
        };
        if !changed {
            return;
        }
        self.emit(UiEvent::Mood(mood));
        if let Some(discover) = self.discover.get() {
            discover.set_focus_mode(mood == Mood::Focus);
        }
        self.emit(UiEvent::Focus(Box::new(view)));
        if mood == Mood::Focus {
            self.ensure_focus_loaded(false);
        }
    }

    pub(super) fn refresh_focus(self: &Arc<Self>) {
        self.ensure_focus_loaded(true);
    }

    fn ensure_focus_loaded(self: &Arc<Self>, force: bool) {
        let now = crate::focus::now_unix();
        let gap = Duration::from_millis(self.focus_search_gap_ms.load(Ordering::Relaxed));
        let (epoch, cancel, view) = {
            let mut state = self.focus();
            if state.reading {
                return;
            }
            if !force && !state.needs_auto_refresh(now) {
                return;
            }
            state.epoch = state.epoch.saturating_add(1);
            state.reading = true;
            if state.groups.is_empty() {
                state.status = SidebarState::Loading;
            }
            let cancel = Cancellation::new();
            state.cancel = Some(cancel.clone());
            (state.epoch, cancel, state.view())
        };
        self.emit(UiEvent::Focus(Box::new(view)));
        let snapshot = self.request_session_snapshot();
        let api = Arc::clone(&self.api);
        let weak = Arc::downgrade(self);
        self.runner.spawn(
            "ytm-focus",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                let current = || {
                    let state = inner.focus();
                    state.epoch == epoch && state.mode == Mood::Focus && !cancel.is_cancelled()
                };
                let mut pages: Vec<(usize, SearchPage)> = Vec::new();
                let mut failure = None;
                for (index, theme) in crate::focus::THEMES.iter().enumerate() {
                    if !current() {
                        failure = Some(ApiError::Cancelled);
                        break;
                    }
                    let result = inner.run_api_with_refresh(snapshot.clone(), false, || {
                        block_on(api.search(
                            theme.query,
                            SearchFilter::CommunityPlaylists,
                            None,
                            &cancel,
                        ))
                    });
                    match result {
                        Ok(page) => pages.push((index, page)),
                        Err(error) => {
                            failure = Some(error);
                            break;
                        }
                    }
                    if index + 1 < crate::focus::THEMES.len() {
                        if !gap.is_zero() {
                            std::thread::sleep(gap);
                        }
                        if !current() {
                            failure = Some(ApiError::Cancelled);
                            break;
                        }
                    }
                }
                inner.finish_focus(epoch, pages, failure);
            }),
        );
    }

    fn finish_focus(
        self: &Arc<Self>,
        epoch: u64,
        pages: Vec<(usize, SearchPage)>,
        failure: Option<ApiError>,
    ) {
        if matches!(failure, Some(ApiError::Cancelled)) {
            let mut state = self.focus();
            if state.epoch == epoch {
                state.reading = false;
                state.cancel = None;
            }
            return;
        }
        let now = crate::focus::now_unix();
        let hidden = self.discover.get().map(|handle| handle.hidden_ids()).unwrap_or_default();
        let requires_sign_in = failure.as_ref().is_some_and(ApiError::requires_sign_in);
        let view = {
            let mut state = self.focus();
            if state.epoch != epoch || state.mode != Mood::Focus {
                return;
            }
            match failure.as_ref() {
                None => {
                    let groups = crate::focus::merge_pages(&pages, &hidden);
                    state.finish_success(groups, now);
                }
                Some(error) => state.finish_error(error, now),
            }
            state.view()
        };
        if requires_sign_in && let Some(error) = failure {
            self.handle_sign_in_error(&error, None);
        }
        self.emit(UiEvent::Focus(Box::new(view)));
    }
}
