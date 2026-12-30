//! Commands: the only way anything in the app tells the player to do something.
//!
//! The original app defined 22 `RemoteControl` commands (spec §11.4). Those exact
//! strings are a wire protocol — the companion server's `POST /api/v1/command`, the
//! framed IPC socket, the tray, the taskbar buttons, hotkeys and deep links all use
//! them. [`Command::as_remote_name`] reproduces them; [`Command`] itself is the typed
//! form used inside the app.
//!
//! Nothing here performs I/O. A command is data; [`crate::PlayerBackend::execute`]
//! is what acts on it.

use crate::volume::VOLUME_KEY_STEP;
use serde::{Deserialize, Serialize};

use crate::models::{QueueItem, RepeatMode};

/// A navigation target for [`Command::Navigate`].
///
/// The original passed a raw `{ watchEndpoint: { videoId, playlistId } }` object
/// straight into the page. This is the typed equivalent; `video_id` is required
/// because that is the only field the page script actually uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigateTarget {
    /// Video to load.
    pub video_id: String,
    /// Playlist to load it from, if any.
    pub playlist_id: Option<String>,
    /// The user picked this item as a video, so it plays as it is even when
    /// album versions are preferred.
    #[serde(default)]
    pub as_video: bool,
}

impl NavigateTarget {
    /// A target for a single video, with no playlist.
    pub fn video(video_id: impl Into<String>) -> Self {
        Self { video_id: video_id.into(), playlist_id: None, as_video: false }
    }

    /// A target within a playlist.
    pub fn in_playlist(video_id: impl Into<String>, playlist_id: impl Into<String>) -> Self {
        Self { video_id: video_id.into(), playlist_id: Some(playlist_id.into()), as_video: false }
    }
}

/// Where to insert an item when adding to the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueAddRequest {
    /// Video to add.
    pub video_id: String,
    /// Playlist to take it from, if any.
    pub playlist_id: Option<String>,
    /// Insertion index; `None` appends.
    pub index: Option<usize>,
}

/// A playback, queue or volume command.
///
/// Every variant is intentionally serialisable: the companion server's `command`
/// endpoint and the framed IPC protocol carry them as JSON, and the OS layer passes
/// them between the UI thread and the integration threads.
///
/// `PartialEq` only, not `Eq`: [`Command::SeekTo`] carries an `f64`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Command {
    /// Says which videos are podcast episodes, as `(video id, show name)`; the
    /// name is empty when unknown. Sent before playing or queueing them.
    Episodes(Vec<(String, String)>),
    /// Toggle between playing and paused.
    PlayPause,
    /// Start playing.
    Play,
    /// Pause.
    Pause,
    /// Skip to the next track.
    Next,
    /// Skip to the previous track.
    Previous,
    /// Like the current track, or clear the like if it is already liked.
    ToggleLike,
    /// Dislike the current track, or clear the dislike if it is already disliked.
    ToggleDislike,
    /// Increase volume by 10, clamped to 100.
    VolumeUp,
    /// Decrease volume by 10, clamped to 0.
    VolumeDown,
    /// Set the volume. Rejected unless `0..=100`.
    SetVolume(u8),
    /// Mute.
    Mute,
    /// Unmute.
    Unmute,
    /// Toggle mute.
    ToggleMute,
    /// Set an absolute repeat mode.
    RepeatMode(RepeatMode),
    /// `NONE → ALL → ONE → NONE`.
    CycleRepeatMode,
    /// Seek within the current track. Rejected unless `>= 0`.
    SeekTo(f64),
    /// Toggle shuffle.
    Shuffle,
    /// Play the entry at `index`; indices past the explicit queue address the
    /// automix tail (the original's overflow behaviour, spec §11.4).
    PlayQueueIndex(usize),
    /// Load a video (optionally from a playlist).
    Navigate(NavigateTarget),
    /// Append an item to the queue.
    QueueAdd(QueueAddRequest),
    /// Remove the entry at `index`.
    QueueRemove(usize),
    /// Move an entry from `from_index` to `to_index`.
    QueueMove {
        /// Index of the entry to move.
        from_index: usize,
        /// Index it should end up at, in the queue after removal.
        to_index: usize,
    },
    /// Remove everything after the current song, keeping the current song playing.
    ///
    /// Not part of the original remote protocol; used by the app's queue page.
    ClearQueue,
    /// Restore saved queue entries, with their metadata.
    ///
    /// `index` inserts at that position when set, otherwise appends. Not part of the
    /// original remote protocol; used by the app's queue undo.
    QueueRestore {
        /// Entries to restore, in order.
        items: Vec<QueueItem>,
        /// Where to insert them; `None` appends.
        index: Option<usize>,
    },
}

impl Command {
    /// The `RemoteControl` command name of the original app, i.e. the string that
    /// travels over ProtectedAPI, the framed IPC socket and `/api/v1/command`.
    ///
    /// These names are a compatibility surface: do not change them.
    pub const fn as_remote_name(&self) -> &'static str {
        match self {
            // Internal: no remote name of the original maps to it.
            Command::Episodes(_) => "episodes",
            Command::PlayPause => "playPause",
            Command::Play => "play",
            Command::Pause => "pause",
            Command::Next => "next",
            Command::Previous => "previous",
            Command::ToggleLike => "toggleLike",
            Command::ToggleDislike => "toggleDislike",
            Command::VolumeUp => "volumeUp",
            Command::VolumeDown => "volumeDown",
            Command::SetVolume(_) => "setVolume",
            Command::Mute => "mute",
            Command::Unmute => "unmute",
            Command::ToggleMute => "toggleMute",
            Command::RepeatMode(_) => "repeatMode",
            Command::CycleRepeatMode => "cycleRepeatMode",
            Command::SeekTo(_) => "seekTo",
            Command::Shuffle => "shuffle",
            Command::PlayQueueIndex(_) => "playQueueIndex",
            Command::Navigate(_) => "navigate",
            Command::QueueAdd(_) => "queueAdd",
            Command::QueueRemove(_) => "queueRemove",
            Command::QueueMove { .. } => "queueMove",
            Command::ClearQueue => "clearQueue",
            Command::QueueRestore { .. } => "queueRestore",
        }
    }

    /// Volume after applying [`Command::VolumeUp`] / [`Command::VolumeDown`] to
    /// `current`.
    ///
    /// **Deliberate deviation.** The original tested the *old* volume before adding
    /// (`if (v > 100) v = 100; else v += 10`), so pressing volume-up at 100 produced
    /// 110 and volume-down at 0 produced -10 (spec §31, F186). This implementation
    /// saturates at the boundary instead. See `docs/DECISIONS.md` (D-001).
    pub fn step_volume(current: u8, up: bool) -> u8 {
        if up {
            current.saturating_add(VOLUME_KEY_STEP).min(100)
        } else {
            current.saturating_sub(VOLUME_KEY_STEP)
        }
    }

    /// `true` when the command changes what the user hears, as opposed to editing a
    /// queue or navigating. Used by the taskbar/tray to decide whether to redraw
    /// transport controls.
    pub const fn is_transport(&self) -> bool {
        matches!(
            self,
            Command::PlayPause
                | Command::Play
                | Command::Pause
                | Command::Next
                | Command::Previous
                | Command::SeekTo(_)
                | Command::PlayQueueIndex(_)
        )
    }

    /// Every command name the original supported, for completeness tests and for
    /// the companion server's request validation.
    /// The original 22 remote command names. `ClearQueue` and `QueueRestore` are
    /// internal app commands and are deliberately not part of this compatibility list.
    pub const ALL_REMOTE_NAMES: [&'static str; 22] = [
        "playPause",
        "play",
        "pause",
        "next",
        "previous",
        "toggleLike",
        "toggleDislike",
        "volumeUp",
        "volumeDown",
        "setVolume",
        "mute",
        "unmute",
        "toggleMute",
        "repeatMode",
        "cycleRepeatMode",
        "seekTo",
        "shuffle",
        "playQueueIndex",
        "navigate",
        "queueAdd",
        "queueRemove",
        "queueMove",
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_of_each() -> Vec<Command> {
        vec![
            Command::PlayPause,
            Command::Play,
            Command::Pause,
            Command::Next,
            Command::Previous,
            Command::ToggleLike,
            Command::ToggleDislike,
            Command::VolumeUp,
            Command::VolumeDown,
            Command::SetVolume(50),
            Command::Mute,
            Command::Unmute,
            Command::ToggleMute,
            Command::RepeatMode(RepeatMode::All),
            Command::CycleRepeatMode,
            Command::SeekTo(12.5),
            Command::Shuffle,
            Command::PlayQueueIndex(3),
            Command::Navigate(NavigateTarget::video("abc")),
            Command::QueueAdd(QueueAddRequest {
                video_id: "abc".into(),
                playlist_id: None,
                index: None,
            }),
            Command::QueueRemove(1),
            Command::QueueMove { from_index: 0, to_index: 2 },
        ]
    }

    fn internal_commands() -> Vec<Command> {
        vec![
            Command::ClearQueue,
            Command::QueueRestore { items: vec![QueueItem::new("abc", "Song")], index: Some(1) },
        ]
    }

    #[test]
    fn remote_names_match_the_original_protocol() {
        let names: Vec<&str> = one_of_each().iter().map(Command::as_remote_name).collect();
        assert_eq!(names, Command::ALL_REMOTE_NAMES.to_vec());
    }

    #[test]
    fn remote_names_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for name in Command::ALL_REMOTE_NAMES {
            assert!(seen.insert(name), "duplicate remote command name: {name}");
        }
        assert_eq!(seen.len(), 22);
    }

    #[test]
    fn volume_steps_saturate_instead_of_overflowing() {
        assert_eq!(Command::step_volume(0, false), 0);
        assert_eq!(Command::step_volume(5, false), 0);
        assert_eq!(Command::step_volume(100, true), 100);
        assert_eq!(Command::step_volume(95, true), 100);
        assert_eq!(Command::step_volume(50, true), 55);
        assert_eq!(Command::step_volume(50, false), 45);
        // The two original bugs, explicitly not reproduced:
        assert_ne!(Command::step_volume(100, true), 110);
        assert_ne!(Command::step_volume(0, false), 0u8.wrapping_sub(10));
    }

    #[test]
    fn transport_classification() {
        assert!(Command::PlayPause.is_transport());
        assert!(Command::SeekTo(1.0).is_transport());
        assert!(!Command::ToggleLike.is_transport());
        assert!(!Command::QueueMove { from_index: 0, to_index: 1 }.is_transport());
    }

    #[test]
    fn commands_round_trip_through_json() {
        for command in one_of_each().into_iter().chain(internal_commands()) {
            let json = serde_json::to_string(&command).unwrap();
            let back: Command = serde_json::from_str(&json).unwrap();
            assert_eq!(back, command);
        }
    }

    #[test]
    fn internal_commands_are_not_transport_commands() {
        for command in internal_commands() {
            assert!(!command.is_transport());
            assert!(!Command::ALL_REMOTE_NAMES.contains(&command.as_remote_name()));
        }
    }

    #[test]
    fn navigate_helpers() {
        assert_eq!(NavigateTarget::video("v").playlist_id, None);
        assert_eq!(
            NavigateTarget::in_playlist("v", "PL"),
            NavigateTarget {
                video_id: "v".into(),
                playlist_id: Some("PL".into()),
                as_video: false
            }
        );
    }
}
