//! The controller's side of the sidebar playlist list.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use super::warm;
use ytm_api::{ApiError, Cancellation, LibrarySection};
use ytm_core::command::NavigateTarget;
use ytm_core::{Command, PlayerState};
use ytm_ui::pages::PlaylistChoice;
use ytm_ui::view_model::StartupStepState;
use ytm_ui::{Route, SidebarState, Toast, UiEvent};

use super::{Controller, Inner, block_on};
use crate::sidebar::{self, LIKED_ID, State};

impl Controller {
    /// Changes whenever [`Controller::playlist_choices`] would answer otherwise.
    pub fn playlist_choices_revision(&self) -> u64 {
        self.inner.sidebar().revision
    }

    /// Keeps the playlist list of each account in `dir`.
    pub fn attach_sidebar_cache(&self, dir: PathBuf) {
        let _ = self.inner.sidebar_dir.set(dir);
    }
}

impl Inner {
    fn sidebar(&self) -> std::sync::MutexGuard<'_, State> {
        self.sidebar.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn show_sidebar(&self) {
        let view = self.sidebar().view();
        self.emit(UiEvent::LibrarySidebar(Box::new(view)));
    }

    /// The account changed or signed out: nothing of the old list stays.
    pub(super) fn forget_sidebar(self: &Arc<Self>) {
        self.sidebar().clear();
        self.show_sidebar();
        if let Some(dir) = self.sidebar_dir.get().cloned() {
            let weak = Arc::downgrade(self);
            self.runner.spawn(
                "ytm-sidebar-purge",
                Box::new(move || {
                    let account = weak.upgrade().and_then(|inner| inner.discover_account());
                    // Not yet confirmed: whose list it is cannot be told.
                    if account.as_deref() != Some("unconfirmed") {
                        sidebar::purge(&dir, account.filter(|key| key != "signed-out").as_deref());
                    }
                }),
            );
        }
    }

    /// The key of a confirmed account; lists are kept for no other.
    fn sidebar_account(&self) -> Option<String> {
        self.discover_account().filter(|key| key != "signed-out" && key != "unconfirmed")
    }

    /// A page is up: read the list if it was never read or is old.
    pub(super) fn sidebar_page_shown(self: &Arc<Self>) {
        let stale = {
            let state = self.sidebar();
            !state.reading
                && state.failed.is_none()
                && state.read_at.is_none_or(|at| at.elapsed() >= sidebar::STALE_AFTER)
        };
        if stale {
            self.refresh_sidebar();
        }
    }

    /// Shows the account's saved list, off the calling thread.
    pub(super) fn show_cached_sidebar(self: &Arc<Self>) {
        if self.sidebar_dir.get().is_none() {
            return;
        }
        let epoch = self.sidebar().epoch;
        let weak = Arc::downgrade(self);
        self.runner.spawn(
            "ytm-sidebar-cache",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                let account = inner.sidebar_account();
                inner.take_cached_sidebar(epoch, account.as_deref());
            }),
        );
    }

    fn take_cached_sidebar(&self, epoch: u64, account: Option<&str>) {
        let cached = self
            .sidebar_dir
            .get()
            .zip(account)
            .and_then(|(dir, account)| sidebar::load(dir, account));
        let Some(cached) = cached else { return };
        let shown = {
            let mut state = self.sidebar();
            state.epoch == epoch && state.shared.is_empty() && state.take(&cached, false)
        };
        if shown {
            self.show_sidebar();
            self.startup_step(warm::Step::Library, StartupStepState::Done);
        }
    }

    /// Reads the library's playlists again. One read runs at a time.
    pub(super) fn refresh_sidebar(self: &Arc<Self>) {
        if !self.has_live_account() {
            return;
        }
        let epoch = {
            let mut state = self.sidebar();
            if state.reading {
                state.again = true;
                return;
            }
            state.reading = true;
            state.failed = None;
            state.epoch
        };
        let snapshot = self.request_session_snapshot();
        let weak = Arc::downgrade(self);
        self.runner.spawn(
            "ytm-sidebar",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                let account = inner.sidebar_account();
                inner.take_cached_sidebar(epoch, account.as_deref());
                let api = Arc::clone(&inner.api);
                let current = || {
                    inner.sidebar().epoch == epoch && inner.session_is_current(snapshot.generation)
                };
                let result = sidebar::read_all(
                    |page| {
                        let cancel = Cancellation::new();
                        inner.run_api_with_refresh(snapshot.clone(), false, || {
                            block_on(api.library(LibrarySection::Playlists, page.clone(), &cancel))
                        })
                    },
                    || {
                        std::thread::sleep(sidebar::PAGE_PAUSE);
                        current()
                    },
                    |library, more| {
                        if !current() {
                            return false;
                        }
                        let changed = inner.sidebar().take(library, more);
                        if changed {
                            inner.show_sidebar();
                        }
                        true
                    },
                );
                inner.finish_sidebar(epoch, snapshot.generation, account, result);
            }),
        );
    }

    fn finish_sidebar(
        self: &Arc<Self>,
        epoch: u64,
        generation: u64,
        account: Option<String>,
        result: Result<(), ApiError>,
    ) {
        let (again, library) = {
            let mut state = self.sidebar();
            if state.epoch != epoch {
                return;
            }
            state.reading = false;
            state.has_more = false;
            match &result {
                Ok(()) => state.read_at = Some(Instant::now()),
                Err(error) if error.is_cancelled() => {}
                Err(ApiError::Offline | ApiError::Network(_)) => {
                    state.failed = Some(SidebarState::Offline);
                }
                Err(error) => state.failed = Some(SidebarState::Failed(error.to_string())),
            }
            let again = std::mem::take(&mut state.again) && result.is_ok();
            (again, result.is_ok().then(|| state.library.clone()))
        };
        let failed = result.is_err();
        if let Err(error) = &result
            && error.requires_sign_in()
        {
            self.handle_sign_in_error(error, Some(generation));
        }
        if let Some((library, (dir, account))) = library.zip(self.sidebar_dir.get().zip(account))
            && self.sidebar_account().as_deref() == Some(account.as_str())
        {
            sidebar::save(dir, &account, &library);
        }
        self.show_sidebar();
        self.startup_step(
            warm::Step::Library,
            if failed { StartupStepState::Failed } else { StartupStepState::Done },
        );
        if again {
            self.refresh_sidebar();
        }
    }

    /// Updates one playlist's song count in the sidebar and its saved copy.
    pub(super) fn update_sidebar_playlist_count(&self, playlist_id: &str, count: Option<u32>) {
        let Some(count) = count else { return };
        let id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        let (changed, library, save) = {
            let mut state = self.sidebar();
            let mut changed = false;
            if let Some(liked) = state.library.liked.as_mut()
                && liked.id == id
                && liked.count != Some(count)
            {
                liked.count = Some(count);
                changed = true;
            }
            for playlist in &mut state.library.playlists {
                if playlist.id == id && playlist.count != Some(count) {
                    playlist.count = Some(count);
                    changed = true;
                }
            }
            if changed {
                state.shared = state.library.playlists.clone().into();
                state.revision = state.revision.saturating_add(1);
            }
            let save = self.sidebar_dir.get().cloned().zip(self.sidebar_account());
            (changed, state.library.clone(), save)
        };
        if changed {
            if let Some((dir, account)) = save {
                sidebar::save(&dir, &account, &library);
            }
            self.show_sidebar();
        }
    }

    /// The first sidebar playlists to prefetch, and whether the list is still
    /// waiting for its first page.
    pub(super) fn sidebar_prefetch_candidates(&self) -> (Vec<String>, bool) {
        let state = self.sidebar();
        let waiting = state.shared.is_empty() && state.read_at.is_none() && state.failed.is_none();
        let ids = state
            .shared
            .iter()
            .filter(|playlist| playlist.id != LIKED_ID && !playlist.id.is_empty())
            .map(|playlist| playlist.id.clone())
            .collect();
        (ids, waiting)
    }

    /// Every playlist a song can be added to, from the one list.
    pub(super) fn sidebar_choices(&self) -> Vec<PlaylistChoice> {
        self.sidebar()
            .shared
            .iter()
            // A show is not a list songs can be added to.
            .filter(|list| !list.id.starts_with("MPSP"))
            .map(|list| PlaylistChoice {
                id: list.id.clone(),
                title: list.title.clone(),
                artwork: list.artwork.clone(),
                count: list.count,
            })
            .collect()
    }

    /// Notes which playlist the queue belongs to.
    pub(super) fn sidebar_player(&self, state: &PlayerState) {
        let playing = state
            .playlist_id
            .as_deref()
            .filter(|_| state.track.is_some())
            .map(|id| id.strip_prefix("VL").unwrap_or(id));
        let changed = {
            let mut sidebar = self.sidebar();
            let changed = sidebar.playing_id.as_deref() != playing;
            if changed {
                sidebar.playing_id = playing.map(str::to_owned);
            }
            changed
        };
        if changed {
            self.show_sidebar();
        }
    }

    /// Plays a playlist from its first song, or a random one with shuffle on.
    /// Pressed on the one playing, it pauses or resumes.
    pub(super) fn play_playlist(self: &Arc<Self>, playlist_id: String) {
        let state = self.backend.state();
        if self.sidebar().playing_id.as_deref() == Some(playlist_id.as_str()) {
            self.execute_commands(vec![Command::PlayPause]);
            return;
        }
        let shuffled = state.queue.as_ref().is_some_and(|queue| queue.shuffle_enabled);
        let id = if playlist_id.is_empty() { LIKED_ID.to_owned() } else { playlist_id };
        // Playing a playlist makes its page a likely next click as well.
        self.prefetch_hovered(Route::Playlist {
            id: id.strip_prefix("VL").unwrap_or(&id).to_owned(),
        });
        let asked = self.playlist_asked.fetch_add(1, Ordering::SeqCst) + 1;
        let snapshot = self.request_session_snapshot();
        let weak = Arc::downgrade(self);
        self.runner.spawn(
            "ytm-play-playlist",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                let cancel = Cancellation::new();
                let api = Arc::clone(&inner.api);
                let result = inner.run_api_with_refresh(snapshot.clone(), false, || {
                    block_on(api.queue(None, Some(&id), None, &cancel))
                });
                // A later click, or another account, wins.
                if inner.playlist_asked.load(Ordering::SeqCst) != asked
                    || !inner.session_is_current(snapshot.generation)
                {
                    return;
                }
                let songs: Vec<String> = match result {
                    Ok(queue) => queue
                        .current
                        .into_iter()
                        .chain(queue.up_next.into_iter().map(|entry| entry.track))
                        .map(|track| track.video_id)
                        .collect(),
                    Err(error) => {
                        ytm_log::warn!("could not load a playlist: {error}");
                        Vec::new()
                    }
                };
                let pick = if shuffled { random_below(songs.len()) } else { 0 };
                let Some(video_id) = songs.into_iter().nth(pick) else {
                    inner.toast(Toast::error("That playlist couldn't be played."));
                    return;
                };
                // A saved show's songs are its episodes.
                let show = inner
                    .sidebar()
                    .shared
                    .iter()
                    .find(|list| list.id == id && id.starts_with("MPSP"))
                    .map(|list| list.title.clone());
                if let Some(show) = show {
                    inner.execute_commands(vec![Command::Episodes(vec![(video_id.clone(), show)])]);
                }
                inner.execute_commands(vec![
                    Command::Navigate(NavigateTarget {
                        video_id,
                        playlist_id: Some(id),
                        as_video: false,
                    }),
                    Command::Play,
                ]);
            }),
        );
    }
}

fn random_below(count: usize) -> usize {
    let mut bytes = [0u8; 8];
    if count == 0 || getrandom::fill(&mut bytes).is_err() {
        return 0;
    }
    (u64::from_le_bytes(bytes) % count as u64) as usize
}
