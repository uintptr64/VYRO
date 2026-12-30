//! Events: everything that has happened, published on the [`crate::EventBus`].
//!
//! Consumers (OS layer, integrations, companion server, UI) subscribe instead of
//! being wired to the producer, which is what keeps the choice between a webview and
//! a native main screen open. Producers publish; nothing waits for a return value.

use serde::{Deserialize, Serialize};

use crate::models::{PlayerState, Rect};

/// A hint from the playback engine that the track "restarted" (the original's
/// `playerSignal: "NEW_PLAYBACK"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaybackSignal {
    /// A new playback session started for the same or a different track.
    NewPlayback,
    /// The queue reached its end: the last song ended, or Next was pressed
    /// with nothing after it. Discovery may fill the queue with recommendations.
    EndOfQueue,
}

/// Loading state of the main screen.
///
/// The numbers are part of the renderer contract (`ytmView:statusChanged`), so they
/// are pinned even though a native main screen may only ever use a subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ViewStatus {
    /// Not loaded yet.
    Loading,
    /// Page loaded, waiting for the playback hook.
    Hooking,
    /// Ready to be used.
    Ready,
    /// Loading failed; see the accompanying error event.
    LoadFailed,
}

impl ViewStatus {
    /// Wire value used by the renderer contract (`Loading 0 … LoadFailed 3`).
    pub const fn as_u8(self) -> u8 {
        match self {
            ViewStatus::Loading => 0,
            ViewStatus::Hooking => 1,
            ViewStatus::Ready => 2,
            ViewStatus::LoadFailed => 3,
        }
    }
}

/// Something worth telling the rest of the app about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// The full player state changed. Carries the new value; consumers that need
    /// the old one keep their own copy (as the original's listeners did).
    PlayerState(Box<PlayerState>),
    /// The current track restarted.
    PlaybackSignal(PlaybackSignal),
    /// A playlist was created from within the main screen.
    PlaylistCreated {
        /// Title the user typed.
        title: String,
        /// Id YouTube Music assigned.
        id: String,
    },
    /// A playlist was deleted from within the main screen.
    PlaylistDeleted {
        /// Id of the deleted playlist.
        playlist_id: String,
    },
    /// One setting changed. `key` is the dotted key from `ytm-store`, `old`/`new` are
    /// JSON values, so this event crosses crate boundaries without depending on the
    /// settings schema.
    SettingChanged {
        /// Dotted key, e.g. `appearance.zoom`.
        key: String,
        /// Previous value, `None` when the key was added.
        old: Option<serde_json::Value>,
        /// New value, `None` when the key was removed.
        new: Option<serde_json::Value>,
    },
    /// The whole settings document was replaced (import, migration, external edit).
    SettingsReloaded {
        /// The new document as JSON.
        state: Box<serde_json::Value>,
    },
    /// The main screen reached a new loading state.
    ViewStatus(ViewStatus),
    /// The main screen failed to load.
    ViewLoadFailed {
        /// Platform error code.
        code: i32,
        /// Human-readable description.
        description: String,
    },
    /// The main screen stopped responding, or started again.
    ViewUnresponsive(bool),
    /// The main screen was recreated (webview reload, crash recovery, …).
    ViewRecreated,
    /// A window's bounds changed and should be persisted.
    WindowBounds {
        /// Which window. `main`, `miniplayer`, … — stable identifiers, not titles.
        window: String,
        /// New bounds, `None` when the window is gone.
        bounds: Option<Rect>,
    },
    /// An integration was enabled, disabled or failed.
    IntegrationState {
        /// Stable integration name, e.g. `discord`, `companion`.
        name: String,
        /// The new lifecycle state.
        state: IntegrationState,
    },
    /// An external action was requested (deep link, second launch, OS media key).
    ///
    /// Carries the raw string so that the OS layer stays free of URL types: the
    /// app decides how to interpret it.
    ExternalRequest {
        /// What kind of request arrived.
        source: ExternalSource,
        /// The request payload: a URL, a command line element, or a command name.
        payload: String,
    },
}

/// Lifecycle state reported in [`Event::IntegrationState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IntegrationState {
    /// Enabled and running.
    Enabled,
    /// Disabled, either because the user turned it off or because it failed.
    Disabled,
    /// Enable failed. The string is for logs and the "Integration Error" dialog.
    Failed(String),
}

/// Where an [`Event::ExternalRequest`] came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExternalSource {
    /// A `ytmd://` deep link (OS-registered scheme).
    DeepLink,
    /// A second launch of the app.
    SecondInstance,
    /// An OS media control (MPRIS, SMTC, macOS Now Playing).
    MediaControl,
    /// A global keyboard shortcut.
    Shortcut,
    /// The tray icon.
    Tray,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_status_wire_values_are_pinned() {
        assert_eq!(ViewStatus::Loading.as_u8(), 0);
        assert_eq!(ViewStatus::Hooking.as_u8(), 1);
        assert_eq!(ViewStatus::Ready.as_u8(), 2);
        assert_eq!(ViewStatus::LoadFailed.as_u8(), 3);
    }

    #[test]
    fn events_round_trip_through_json() {
        let events = vec![
            Event::PlayerState(Box::default()),
            Event::PlaybackSignal(PlaybackSignal::NewPlayback),
            Event::PlaybackSignal(PlaybackSignal::EndOfQueue),
            Event::PlaylistCreated { title: "t".into(), id: "PL".into() },
            Event::PlaylistDeleted { playlist_id: "PL".into() },
            Event::SettingChanged {
                key: "appearance.zoom".into(),
                old: Some(serde_json::json!(100)),
                new: Some(serde_json::json!(110)),
            },
            Event::SettingsReloaded { state: Box::new(serde_json::json!({"a": 1})) },
            Event::ViewStatus(ViewStatus::Hooking),
            Event::ViewLoadFailed { code: -105, description: "NAME_NOT_RESOLVED".into() },
            Event::ViewUnresponsive(true),
            Event::ViewRecreated,
            Event::WindowBounds {
                window: "main".into(),
                bounds: Some(Rect { x: 1, y: 2, width: 800, height: 600 }),
            },
            Event::IntegrationState { name: "discord".into(), state: IntegrationState::Enabled },
            Event::IntegrationState {
                name: "companion".into(),
                state: IntegrationState::Failed("no keyring".into()),
            },
            Event::ExternalRequest {
                source: ExternalSource::DeepLink,
                payload: "ytmd://play/abc".into(),
            },
        ];
        for event in events {
            let json = serde_json::to_string(&event).unwrap();
            let back: Event = serde_json::from_str(&json).unwrap();
            assert_eq!(back, event, "event did not survive a round trip: {json}");
        }
    }
}
