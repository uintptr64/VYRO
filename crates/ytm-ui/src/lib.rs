//! `ytm-ui` — the UI contract layer and a compiling egui demo shell.
//!
//! This crate deliberately stops at the contract boundary plus one baseline shell:
//! it fixes the view-model state, [`UiAction`], [`UiEvent`], routes/navigation
//! history and theme tokens so the pages engineer and the settings/windows engineer
//! can build in parallel without stepping on each other.
//!
//! # Ownership map
//!
//! **Contract layer — frozen for this phase; changes go through the integrator:**
//!
//! * `src/route.rs` — [`Route`], [`NavigationHistory`], [`LoadState`],
//!   [`LoadedPage`], [`ContentState`].
//! * `src/action.rs` — [`UiAction`] (every intent a widget may emit).
//! * `src/input.rs` — [`UiEvent`] (every external event fed into the view model).
//! * `src/view_model.rs` — [`ViewModel`], [`PlayerView`], [`PlayerAvailability`],
//!   [`WindowState`], [`Toast`].
//! * `src/theme.rs` — [`ThemeTokens`], [`AccentColor`], [`Color`].
//! * `src/lib.rs` — module wiring and re-exports.
//!
//! **Pages engineer — owns `src/pages/**` only:**
//!
//! home, search, artist, album, playlist, library, history, queue and lyrics
//! renderers. Each module reads [`ViewModel`] and returns [`UiAction`]s; it never
//! calls [`ytm_api::MusicApi`] or a backend directly, and never edits `src/windows`
//! or the contract files.
//!
//! **Settings/windows engineer — owns `src/windows/**` and `src/shell.rs`:**
//!
//! title bar, sidebar/navigation chrome, player bar, settings window, miniplayer,
//! changelog and authorize windows, and window-state persistence. `src/shell.rs`
//! is the composition root that calls into `src/pages` and `src/windows`; it is
//! currently also the offline demo renderer. This engineer does not edit
//! `src/pages/**` or the contract files.
//!
//! **Integrator** wires both into `ytm-app`; neither engineer adds a route, event
//! or action variant on their own — ask for a contract change so both sides see the
//! same enum at the same time.
//!
//! # Offline shell
//!
//! [`shell::run_demo_shell`] opens a 1280×800 glow window and renders the
//! [`DemoApi`](ytm_api::DemoApi) home with generated artwork. It needs no network,
//! no account and no player host, and it never calls `request_repaint` while idle.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod action;
pub mod artwork_prefetch;
pub mod images;
pub mod input;
mod library_sidebar;
pub mod pages;
#[cfg(debug_assertions)]
pub mod probe;
pub mod route;
pub mod shell;
pub mod theme;
pub mod view_model;
pub mod widgets;
pub mod windows;

pub use action::UiAction;
pub use input::UiEvent;
pub use library_sidebar::demo_library;
pub use route::{ContentState, LoadState, LoadedPage, NavigationHistory, NavigationKind, Route};
pub use theme::{AccentColor, Color, ThemeTokens};
pub use view_model::{
    AuthorizationRequestView, FocusGroupVm, FocusVm, HomeCard, HomeOpen, HomeVm,
    IntegrationErrorView, LegacyImportPrompt, LibrarySidebarVm, LyricsDocumentView, LyricsLineView,
    LyricsLoadView, LyricsView, MAX_TOASTS, Mood, PlayerAvailability, PlayerView, SidebarPlaylist,
    SidebarState, SidebarView, Toast, ToastAction, ToastKind, UpdaterStateView, ViewModel,
    WindowState, home_media_card_key, home_shelf_key, plain_message,
};
pub use widgets::bidi;

/// Records a widget rectangle for the debug-only UI geometry probe.
///
/// In release builds the macro expands to nothing, so the probe names and
/// expressions are not compiled into the binary.
#[cfg(debug_assertions)]
#[macro_export]
macro_rules! probe_record {
    ($ctx:expr, $scope:expr, $name:expr, $rect:expr, $focused:expr) => {
        $crate::probe::record($ctx, $scope, $name, $rect, $focused)
    };
}

/// No-op counterpart of [`probe_record!`] for release builds.
#[cfg(not(debug_assertions))]
#[macro_export]
macro_rules! probe_record {
    ($($tt:tt)*) => {};
}
