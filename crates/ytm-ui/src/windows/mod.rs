//! Window and chrome renderers.
//!
//! **Owner: settings/windows engineer.** This module owns the title bar, navigation
//! chrome, player-bar slot, settings window, miniplayer, changelog, updater splash,
//! authorize-companion request, dialogs, crash/offline screens and the old-app import.
//!
//! Every window renderer is a pure function over a plain view model plus ephemeral UI
//! state; it emits an action enum and never calls `MusicApi`, a backend or a store.
//! `src/shell.rs` is the composition root.

pub mod changelog;
pub(crate) mod components;
pub mod dialogs;
pub mod miniplayer;
pub mod model;
pub mod screens;
pub mod settings;
mod settings_audio;
mod settings_discover;
pub use settings_audio::{AudioQualityView, PREMIUM_NOTE, ask_premium_warning};
pub mod updater;

pub use changelog::{ChangelogAction, show_changelog};
pub use dialogs::{
    AuthorizeAction, ImportAction, IntegrationErrorAction, show_authorize, show_import_dialog,
    show_integration_error,
};
pub use miniplayer::{MiniplayerAction, show_miniplayer, show_miniplayer_with_artwork};
pub use model::*;
pub use screens::{CrashAction, OfflineAction, show_crash, show_offline, show_splash};
pub use settings::{
    SettingsAction, SettingsState, SettingsTab, ShortcutRecorderMessage,
    ShortcutRecorderMessageKind, show_settings, show_settings_modal,
};
pub use updater::show_updater;
