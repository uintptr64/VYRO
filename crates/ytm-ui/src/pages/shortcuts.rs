//! Keyboard shortcuts shared by all pages.
//!
//! Space toggles play/pause, Left/Right seek ±5 s, Up/Down change volume ±5,
//! Alt+Left/Right navigate history, and Ctrl/Cmd+F or `/` focuses search.
//! Shortcuts are ignored while typing, while a modal/menu is open, or while a
//! control has keyboard focus so Tab/Enter/Space accessibility stays intact.

use egui::{Context, Key, Modifiers};

use crate::UiAction;
use crate::pages::state::PagesState;
use crate::route::Route;
use crate::view_model::ViewModel;

/// Whether a text-editing widget (search field, settings input, dialog field,
/// etc.) currently owns keyboard focus.
pub fn text_input_focused(ctx: &Context) -> bool {
    ctx.text_edit_focused()
}

/// Whether a modal layer (settings, add-to-playlist dialog, menus) is active.
pub fn modal_active(ctx: &Context) -> bool {
    ctx.memory(|memory| memory.top_modal_layer().is_some())
}

/// True when global shortcuts must not consume keys at all because typing or a
/// modal owns the keyboard. Kept separate from the focused-control check so
/// Ctrl/Cmd+F and history shortcuts still work after clicking an ordinary button.
pub fn global_shortcuts_suppressed(ctx: &Context) -> bool {
    text_input_focused(ctx) || modal_active(ctx)
}

/// Consumes the global "focus search" accelerator (Ctrl/Cmd+F, Ctrl/Cmd+K or `/`).
///
/// This is the single place that reads global shortcut keys; shells that own their
/// own search field call it too, so no component keeps a private key listener.
pub fn search_focus_shortcut(ctx: &Context) -> bool {
    if global_shortcuts_suppressed(ctx) || egui::Popup::is_any_open(ctx) {
        return false;
    }
    ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::F))
        || ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::K))
        || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Slash))
}

/// Handles global shortcuts and returns any actions they produce.
pub fn handle_shortcuts(ctx: &Context, vm: &ViewModel, state: &mut PagesState) -> Vec<UiAction> {
    let mut actions = Vec::new();
    if state.add_to_playlist.is_open()
        || egui::Popup::is_any_open(ctx)
        || global_shortcuts_suppressed(ctx)
    {
        return actions;
    }

    let search_focus = search_focus_shortcut(ctx);
    if search_focus {
        state.search.focus_requested = true;
        if !matches!(vm.route, Route::Search { .. }) {
            actions.push(UiAction::Navigate(Route::Search {
                query: state.search.input.trim().to_owned(),
                filter: state.search.filter,
            }));
        }
    }

    if ctx.input_mut(|input| input.consume_key(Modifiers::ALT, Key::ArrowLeft))
        && vm.history.can_back()
    {
        actions.push(UiAction::Back);
    }
    if ctx.input_mut(|input| input.consume_key(Modifiers::ALT, Key::ArrowRight))
        && vm.history.can_forward()
    {
        actions.push(UiAction::Forward);
    }

    // Space/arrow shortcuts must also leave a focused button or other control
    // alone so Enter/Space activation and arrow navigation keep working.
    if ctx.memory(|memory| memory.focused()).is_some() {
        return actions;
    }

    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Space)) {
        actions.push(UiAction::PlayPause);
    }

    let player = &vm.player.state;
    if !player.ad_playing
        && let Some(track) = &player.track
    {
        let duration = f64::from(track.duration_seconds);
        if duration > 0.0 && !track.is_live {
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowLeft)) {
                actions.push(UiAction::SeekTo((player.video_progress - 5.0).clamp(0.0, duration)));
            }
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowRight)) {
                actions.push(UiAction::SeekTo((player.video_progress + 5.0).clamp(0.0, duration)));
            }
        }
    }
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp)) {
        actions.push(UiAction::SetVolume(player.volume.saturating_add(5).min(100)));
    }
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown)) {
        actions.push(UiAction::SetVolume(player.volume.saturating_sub(5)));
    }
    actions
}

/// Human-readable shortcut help used by tests/docs.
pub fn shortcut_summary() -> &'static str {
    "Space play/pause · ←/→ seek 5s · ↑/↓ volume · Alt+←/→ back/forward · Ctrl+F/Ctrl+K or / search"
}
