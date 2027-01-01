//! Page renderers.
//!
//! Owned by the pages/widgets engineer. Every page reads [`ViewModel`] plus
//! [`PagesState`] and returns `Vec<UiAction>`; no page calls `MusicApi`, a player
//! backend or a store directly. The shell composes this module inside its central
//! panel and applies the returned actions on the controller.
//!
//! Entry points:
//! * [`render`] — renders the current route/content and overlays the add-to-playlist
//!   dialog and keyboard shortcuts.
//! * [`shortcuts::handle_shortcuts`] — global keyboard shortcuts, exposed for shells
//!   that want to handle keys before their own chrome.
//! * [`lyrics::show_document`] — renders a `ytm-lyrics` document standalone.

pub mod album;
pub mod artist;
pub mod common;
pub mod explore;
pub mod history;
pub mod home;
pub mod home_demo;
pub mod library;
pub mod lyrics;
pub mod playlist;
mod podcast;
pub mod queue;
pub mod search;
pub mod shortcuts;
pub mod state;

/// Remembers which videos the player and the open page call podcast episodes.
/// Nothing is allocated unless one is new.
fn note_episodes(ctx: &egui::Context, vm: &ViewModel, state: &mut PagesState) {
    let player = &vm.player.state;
    let queued = player.queue.iter().flat_map(|q| q.items.iter().chain(&q.automix_items));
    let playing = player.track.iter().filter(|track| track.podcast.is_some()).map(|t| &t.id);
    let listed = match &vm.content {
        ContentState::Playlist { load: LoadState::Ready(page), .. } => page.podcast.as_ref(),
        _ => None,
    };
    let ids = queued
        .filter(|item| item.podcast.is_some())
        .map(|item| &item.video_id)
        .chain(playing)
        .chain(listed.iter().flat_map(|p| p.episodes.iter().map(|e| &e.video_id)));
    let mut changed = false;
    for id in ids {
        if !state.episodes.contains(id) {
            std::sync::Arc::make_mut(&mut state.episodes).insert(id.clone());
            changed = true;
        }
    }
    if changed {
        let known = state.episodes.clone();
        ctx.data_mut(|data| {
            data.insert_temp(crate::widgets::context_menu::episodes_id(), known);
        });
    }
}

#[cfg(test)]
mod tests;

pub use state::{LyricsDocument, PagesState, PendingSearch, SearchState};
pub use widgets::add_to_playlist::PlaylistChoice;

use crate::route::{ContentState, LoadState, Route};
use egui::Ui;

use crate::theme::ThemeTokens;
use crate::view_model::SidebarState;
use crate::view_model::ViewModel;
use crate::widgets::add_to_playlist::show_dialog;
use crate::{UiAction, widgets};

/// Renders the current page (and dialog/shortcuts) into `ui`, returning actions.
pub fn render(ui: &mut Ui, vm: &ViewModel, state: &mut PagesState) -> Vec<UiAction> {
    crate::widgets::write_block::set_current(ui.ctx(), crate::widgets::write_block::reason_for(vm));
    crate::widgets::virtual_list::reset_near_end(ui.ctx());
    crate::widgets::play_disc::set_state(ui.ctx(), vm.player.state.track_state);
    let tokens = vm.theme.clone();
    let search_input = state.search.input.clone();
    state::ensure_content_fonts(ui.ctx(), vm, state, &[search_input.as_str()]);

    let on_search_page = matches!(vm.route, Route::Search { .. });
    if on_search_page && !state.last_route_was_search {
        // Entering Search (sidebar Explore, global search Enter, or a focus
        // shortcut while away) focuses the inline field so subsequent typing and
        // Space go into the query instead of triggering global playback keys.
        state.search.focus_requested = true;
    }
    state.last_route_was_search = on_search_page;
    state.now_playing_paused = vm.player.state.track_state == ytm_core::VideoState::Paused;
    note_episodes(ui.ctx(), vm, state);
    if state.not_interested != *vm.not_interested {
        state.not_interested.clone_from(&vm.not_interested);
    }

    let mut actions = shortcuts::handle_shortcuts(ui.ctx(), vm, state);
    let now_playing_id = vm.player.state.track.as_ref().map(|track| track.id.as_str());

    // Home's own cards may still be on their way behind a page already shown:
    // their arrival must not fade that whole page in again.
    let loading = vm.content.is_loading()
        || (matches!(vm.route, Route::Home) && vm.home.loading && !vm.content.is_ready());
    widgets::skeleton::reveal(ui, egui::Id::unique(&vm.route), loading);

    match (&vm.route, &vm.content) {
        (Route::Home, ContentState::Home(load)) => {
            actions.extend(home::show(ui, &tokens, state, vm, load, now_playing_id));
        }
        (route @ (Route::Explore | Route::ExploreDetail { .. }), ContentState::Explore(load)) => {
            actions.extend(explore::show(ui, &tokens, state, route, load, now_playing_id));
        }
        (Route::Search { query, filter }, ContentState::Search { load, .. }) => {
            actions.extend(search::show(ui, &tokens, state, query, *filter, load, now_playing_id));
        }
        (Route::Artist { .. }, ContentState::Artist { load, .. }) => {
            actions.extend(artist::show(ui, &tokens, state, load, now_playing_id));
        }
        (Route::Album { .. }, ContentState::Album { load, .. }) => {
            actions.extend(album::show(ui, &tokens, state, load, now_playing_id));
        }
        (Route::Playlist { id }, ContentState::Playlist { load, .. }) => {
            actions.extend(if podcast::is_podcast(id, load) {
                podcast::show(ui, &tokens, state, load, now_playing_id)
            } else {
                playlist::show(ui, &tokens, state, load, now_playing_id)
            });
        }
        (Route::Library { section }, ContentState::Library { load, .. }) => {
            actions.extend(library::show(
                ui,
                &tokens,
                state,
                *section,
                load,
                &vm.account,
                vm.library.playing_id.as_deref(),
                now_playing_id,
            ));
        }
        (Route::History, ContentState::History(load)) => {
            actions.extend(history::show(ui, &tokens, state, load, &vm.account, now_playing_id));
        }
        (Route::Queue, ContentState::Queue(load)) => {
            actions.extend(queue::show(ui, &tokens, state, load, vm, now_playing_id));
        }
        (Route::Lyrics { video_id }, ContentState::Lyrics { link, .. }) => {
            let position_ms = (vm.player.state.video_progress.max(0.0) * 1000.0) as u64;
            let track_title = vm
                .player
                .state
                .track
                .as_ref()
                .filter(|track| track.id == *video_id)
                .map(|track| track.title.as_str());
            actions.extend(lyrics::show(
                ui,
                &tokens,
                state,
                video_id,
                link,
                position_ms,
                track_title,
            ));
        }
        (Route::SignIn, _) => {
            actions.extend(common::signed_out_state(ui, &tokens, false));
        }
        (Route::Settings, _) => {
            actions.extend(common::empty_state(
                ui,
                &tokens,
                widgets::icons::Icon::Settings,
                "Settings",
                "Settings are shown in the settings window.",
                Some(("Open settings", widgets::icons::Icon::Settings, UiAction::OpenSettings)),
            ));
        }
        (_, content) => {
            let _ = content;
            actions.extend(common::empty_state(
                ui,
                &tokens,
                widgets::icons::Icon::Info,
                "Page unavailable",
                "Something went wrong while opening this page.",
                Some(("Try again", widgets::icons::Icon::Retry, UiAction::Refresh)),
            ));
        }
    }

    state.add_to_playlist.loading = matches!(vm.library.state, SidebarState::Loading);
    if state.add_to_playlist.is_open()
        && let Some(action) = show_dialog(
            ui.ctx(),
            &tokens,
            &mut state.add_to_playlist,
            &state.playlist_choices,
            &mut state.images,
        )
    {
        actions.push(action);
    }
    actions
}

/// A convenience helper for shells: returns whether the current content is loading.
pub fn is_loading(content: &ContentState) -> bool {
    matches!(
        content,
        ContentState::Home(LoadState::Loading)
            | ContentState::Search { load: LoadState::Loading, .. }
            | ContentState::Artist { load: LoadState::Loading, .. }
            | ContentState::Album { load: LoadState::Loading, .. }
            | ContentState::Playlist { load: LoadState::Loading, .. }
            | ContentState::Library { load: LoadState::Loading, .. }
            | ContentState::History(LoadState::Loading)
            | ContentState::Queue(LoadState::Loading)
            | ContentState::Lyrics { link: LoadState::Loading, .. }
    )
}

/// The theme tokens as a small helper for shells embedding pages.
pub fn page_tokens(vm: &ViewModel) -> ThemeTokens {
    vm.theme.clone()
}
