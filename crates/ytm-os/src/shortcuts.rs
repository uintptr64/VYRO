//! Global shortcuts (spec §22, F327–F331).
//!
//! Ten bindings, stored as accelerators in `shortcuts.*`, each mapped to one remote
//! command. The original unregistered everything on every reconcile and then registered
//! whichever bindings were non-empty, setting a `memoryStore.shortcuts*RegisterFailed`
//! flag for each one the OS refused (F328).
//!
//! Two things are different here, both recorded in `docs/DECISIONS.md`:
//!
//! * the success/failure answer is *structured* ([`ShortcutFailure`]) instead of ten
//!   booleans in a memory store, because the settings UI needs the reason;
//! * on Wayland the answer is honest. `XGrabKey` cannot see global keys under a
//!   compositor, so registration there reports [`ShortcutOutcome::Unsupported`] with an
//!   explanation instead of claiming a key is bound when it will never fire. The
//!   `org.freedesktop.portal.GlobalShortcuts` portal is not spoken to — see D-019 — so
//!   this is a *known* limitation, not an accident.

use std::sync::Mutex;

use ytm_core::{Command, CoreError};

use crate::accelerator::AcceleratorError;
use crate::{RequestSink, SessionKind};

pub use crate::accelerator::{Accelerator, NativeCodes};

/// One of the ten shortcut slots, in the spec's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutAction {
    /// `shortcuts.playPause` → `playPause`.
    PlayPause,
    /// `shortcuts.next` → `next`.
    Next,
    /// `shortcuts.previous` → `previous`.
    Previous,
    /// `shortcuts.thumbsUp` → `toggleLike`.
    ThumbsUp,
    /// `shortcuts.thumbsDown` → `toggleDislike`.
    ThumbsDown,
    /// `shortcuts.volumeUp` → `volumeUp`.
    VolumeUp,
    /// `shortcuts.volumeDown` → `volumeDown`.
    VolumeDown,
    /// `shortcuts.volumeMute` → `toggleMute`.
    VolumeMute,
    /// `shortcuts.toggleShuffle` → `shuffle`.
    ToggleShuffle,
    /// `shortcuts.toggleRepeat` → `cycleRepeatMode`.
    ToggleRepeat,
}

/// All ten slots, in the spec's order.
pub const ALL_SHORTCUTS: [ShortcutAction; 10] = [
    ShortcutAction::PlayPause,
    ShortcutAction::Next,
    ShortcutAction::Previous,
    ShortcutAction::ThumbsUp,
    ShortcutAction::ThumbsDown,
    ShortcutAction::VolumeUp,
    ShortcutAction::VolumeDown,
    ShortcutAction::VolumeMute,
    ShortcutAction::ToggleShuffle,
    ShortcutAction::ToggleRepeat,
];

impl ShortcutAction {
    /// The store key, verbatim from `config.json`.
    pub const fn store_key(self) -> &'static str {
        match self {
            ShortcutAction::PlayPause => "shortcuts.playPause",
            ShortcutAction::Next => "shortcuts.next",
            ShortcutAction::Previous => "shortcuts.previous",
            ShortcutAction::ThumbsUp => "shortcuts.thumbsUp",
            ShortcutAction::ThumbsDown => "shortcuts.thumbsDown",
            ShortcutAction::VolumeUp => "shortcuts.volumeUp",
            ShortcutAction::VolumeDown => "shortcuts.volumeDown",
            ShortcutAction::VolumeMute => "shortcuts.volumeMute",
            ShortcutAction::ToggleShuffle => "shortcuts.toggleShuffle",
            ShortcutAction::ToggleRepeat => "shortcuts.toggleRepeat",
        }
    }

    /// The remote command name the original sent (`execute` argument).
    pub const fn remote_command(self) -> &'static str {
        match self {
            ShortcutAction::PlayPause => "playPause",
            ShortcutAction::Next => "next",
            ShortcutAction::Previous => "previous",
            ShortcutAction::ThumbsUp => "toggleLike",
            ShortcutAction::ThumbsDown => "toggleDislike",
            ShortcutAction::VolumeUp => "volumeUp",
            ShortcutAction::VolumeDown => "volumeDown",
            ShortcutAction::VolumeMute => "toggleMute",
            ShortcutAction::ToggleShuffle => "shuffle",
            ShortcutAction::ToggleRepeat => "cycleRepeatMode",
        }
    }

    /// The typed command for this shortcut.
    pub const fn command(self) -> Command {
        match self {
            ShortcutAction::PlayPause => Command::PlayPause,
            ShortcutAction::Next => Command::Next,
            ShortcutAction::Previous => Command::Previous,
            ShortcutAction::ThumbsUp => Command::ToggleLike,
            ShortcutAction::ThumbsDown => Command::ToggleDislike,
            ShortcutAction::VolumeUp => Command::VolumeUp,
            ShortcutAction::VolumeDown => Command::VolumeDown,
            ShortcutAction::VolumeMute => Command::ToggleMute,
            ShortcutAction::ToggleShuffle => Command::Shuffle,
            ShortcutAction::ToggleRepeat => Command::CycleRepeatMode,
        }
    }

    /// Resolves a store key back to its slot.
    pub fn from_store_key(key: &str) -> Option<Self> {
        ALL_SHORTCUTS.into_iter().find(|action| action.store_key() == key)
    }
}

/// The ten stored accelerator strings.
///
/// Field order follows the spec's table. An empty string means "not bound": the original
/// skipped registration and cleared the failure flag.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutTable {
    /// `shortcuts.playPause`.
    pub play_pause: String,
    /// `shortcuts.next`.
    pub next: String,
    /// `shortcuts.previous`.
    pub previous: String,
    /// `shortcuts.thumbsUp`.
    pub thumbs_up: String,
    /// `shortcuts.thumbsDown`.
    pub thumbs_down: String,
    /// `shortcuts.volumeUp`.
    pub volume_up: String,
    /// `shortcuts.volumeDown`.
    pub volume_down: String,
    /// `shortcuts.volumeMute`.
    pub volume_mute: String,
    /// `shortcuts.toggleShuffle`.
    pub toggle_shuffle: String,
    /// `shortcuts.toggleRepeat`.
    pub toggle_repeat: String,
}

impl ShortcutTable {
    /// The stored string for one slot.
    pub fn get(&self, action: ShortcutAction) -> &str {
        match action {
            ShortcutAction::PlayPause => &self.play_pause,
            ShortcutAction::Next => &self.next,
            ShortcutAction::Previous => &self.previous,
            ShortcutAction::ThumbsUp => &self.thumbs_up,
            ShortcutAction::ThumbsDown => &self.thumbs_down,
            ShortcutAction::VolumeUp => &self.volume_up,
            ShortcutAction::VolumeDown => &self.volume_down,
            ShortcutAction::VolumeMute => &self.volume_mute,
            ShortcutAction::ToggleShuffle => &self.toggle_shuffle,
            ShortcutAction::ToggleRepeat => &self.toggle_repeat,
        }
    }

    /// Sets one slot's stored string.
    pub fn set(&mut self, action: ShortcutAction, value: impl Into<String>) {
        let slot = match action {
            ShortcutAction::PlayPause => &mut self.play_pause,
            ShortcutAction::Next => &mut self.next,
            ShortcutAction::Previous => &mut self.previous,
            ShortcutAction::ThumbsUp => &mut self.thumbs_up,
            ShortcutAction::ThumbsDown => &mut self.thumbs_down,
            ShortcutAction::VolumeUp => &mut self.volume_up,
            ShortcutAction::VolumeDown => &mut self.volume_down,
            ShortcutAction::VolumeMute => &mut self.volume_mute,
            ShortcutAction::ToggleShuffle => &mut self.toggle_shuffle,
            ShortcutAction::ToggleRepeat => &mut self.toggle_repeat,
        };
        *slot = value.into();
    }

    /// Every non-empty binding, in spec order.
    pub fn bound(&self) -> Vec<(ShortcutAction, &str)> {
        ALL_SHORTCUTS
            .into_iter()
            .map(|action| (action, self.get(action)))
            .filter(|(_, accelerator)| !accelerator.trim().is_empty())
            .collect()
    }
}

/// Why a binding is not in effect.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShortcutFailure {
    /// The stored string is not a valid accelerator.
    #[error("{action:?}: '{accelerator}' is not a valid shortcut: {reason}")]
    Invalid {
        /// Which slot.
        action: ShortcutAction,
        /// The string as stored.
        accelerator: String,
        /// The parser's complaint.
        reason: AcceleratorError,
    },
    /// The accelerator cannot be expressed on this platform (an unmappable key).
    #[error("{action:?}: '{accelerator}' can't be used on this computer")]
    Unmappable {
        /// Which slot.
        action: ShortcutAction,
        /// The string as stored.
        accelerator: String,
    },
    /// The OS refused the grab: another application already owns the combination.
    #[error("{action:?}: '{accelerator}' is already in use by another app")]
    Taken {
        /// Which slot.
        action: ShortcutAction,
        /// The string as stored.
        accelerator: String,
    },
    /// This session cannot deliver global keys at all (Wayland, headless).
    #[error("{action:?}: shortcuts aren't available here: {reason}")]
    Unsupported {
        /// Which slot.
        action: ShortcutAction,
        /// A sentence the settings UI can show verbatim.
        reason: String,
    },
}

impl ShortcutFailure {
    /// The slot this failure belongs to.
    pub const fn action(&self) -> ShortcutAction {
        match self {
            ShortcutFailure::Invalid { action, .. }
            | ShortcutFailure::Unmappable { action, .. }
            | ShortcutFailure::Taken { action, .. }
            | ShortcutFailure::Unsupported { action, .. } => *action,
        }
    }
}

/// What happened to one binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutOutcome {
    /// Not bound (the stored string was empty). Not an error.
    Unbound,
    /// Bound and working.
    Registered,
    /// Not bound, and here is why.
    Failed(ShortcutFailure),
}

impl ShortcutOutcome {
    /// Whether the binding is live.
    pub const fn is_registered(&self) -> bool {
        matches!(self, ShortcutOutcome::Registered)
    }
}

/// The backend's own view of what it can do, so the settings UI can explain itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutBackend {
    /// Whether any global key can be grabbed at all.
    pub available: bool,
    /// Whether the session is Wayland (where it cannot).
    pub session: SessionKind,
    /// A sentence for the UI; empty when `available`.
    pub note: String,
}

impl ShortcutBackend {
    /// Reports what this platform/session can do, without touching any OS state.
    pub fn detect() -> Self {
        #[cfg(target_os = "linux")]
        {
            let session = SessionKind::detect();
            if session.can_grab_globally() {
                Self { available: true, session, note: String::new() }
            } else {
                Self {
                    available: false,
                    session,
                    note: if session == SessionKind::Wayland {
                        "Global shortcuts aren't supported on Wayland: it doesn't let an app \
                         see keys pressed in other windows. Use your desktop's own shortcut \
                         settings to bind a command to the media keys."
                            .to_string()
                    } else {
                        "Global shortcuts need an X11 or Wayland desktop; none was detected."
                            .to_string()
                    },
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let session = SessionKind::Unknown;
            Self { available: true, session, note: String::new() }
        }
    }
}

/// Owns the registrations.
///
/// Not `Clone`, not `Sync`-by-accident: the backend keeps process-global registrations, so
/// there is exactly one of these per process, inside [`crate::OsLayer`].
#[derive(Debug, Default)]
pub struct ShortcutManager {
    failures: Mutex<Vec<ShortcutFailure>>,
}

impl ShortcutManager {
    /// A manager with nothing registered.
    pub fn new() -> Self {
        Self::default()
    }

    /// What this platform can do, and why not when it cannot.
    pub fn backend_note(&self) -> ShortcutBackend {
        ShortcutBackend::detect()
    }

    /// The bindings that are not in effect, as an owned list.
    ///
    /// An owned list rather than a borrow: the failures can change under any later
    /// `reconcile`, and a settings UI reading them must not hold the lock.
    pub fn failure_snapshot(&self) -> Vec<ShortcutFailure> {
        self.failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Registers every non-empty binding, replacing whatever was registered before.
    ///
    /// Returns an error only when the OS backend itself broke; a binding the OS *refuses*
    /// is recorded in [`ShortcutManager::failure_snapshot`] instead, because one taken
    /// combination must not stop the other nine from working.
    pub fn reconcile(
        &self,
        table: &ShortcutTable,
        sink: &RequestSink,
    ) -> Result<Vec<ShortcutOutcome>, CoreError> {
        let backend = ShortcutBackend::detect();
        uninstall()?;
        let mut outcomes = Vec::with_capacity(ALL_SHORTCUTS.len());
        let mut failures = Vec::new();
        for action in ALL_SHORTCUTS {
            let accelerator = table.get(action);
            let outcome = self.register_one(action, accelerator, &backend, sink)?;
            if let ShortcutOutcome::Failed(failure) = &outcome {
                failures.push(failure.clone());
            }
            outcomes.push(outcome);
        }
        *self.failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = failures;
        Ok(outcomes)
    }

    fn register_one(
        &self,
        action: ShortcutAction,
        accelerator: &str,
        backend: &ShortcutBackend,
        sink: &RequestSink,
    ) -> Result<ShortcutOutcome, CoreError> {
        if accelerator.trim().is_empty() {
            return Ok(ShortcutOutcome::Unbound);
        }
        let parsed = match Accelerator::parse(accelerator) {
            Ok(parsed) => parsed,
            Err(reason) => {
                return Ok(ShortcutOutcome::Failed(ShortcutFailure::Invalid {
                    action,
                    accelerator: accelerator.to_string(),
                    reason,
                }));
            }
        };
        if parsed.native_codes(crate::Platform::current()).code.is_none() {
            return Ok(ShortcutOutcome::Failed(ShortcutFailure::Unmappable {
                action,
                accelerator: accelerator.to_string(),
            }));
        }
        if !backend.available {
            return Ok(ShortcutOutcome::Failed(ShortcutFailure::Unsupported {
                action,
                reason: backend.note.clone(),
            }));
        }
        match register_native(action, &parsed, sink) {
            Ok(true) => Ok(ShortcutOutcome::Registered),
            Ok(false) => Ok(ShortcutOutcome::Failed(ShortcutFailure::Taken {
                action,
                accelerator: accelerator.to_string(),
            })),
            Err(error) => Err(error),
        }
    }

    /// Unregisters everything. Idempotent.
    pub fn uninstall(&self) -> Result<(), CoreError> {
        uninstall()?;
        self.failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        Ok(())
    }
}

/// Drops every registration, for `disable` and for tests.
pub(crate) fn uninstall() -> Result<(), CoreError> {
    #[cfg(target_os = "linux")]
    {
        crate::linux::shortcuts::uninstall()?;
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::shortcuts::uninstall()?;
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::shortcuts::uninstall()?;
    }
    Ok(())
}

/// Registers one accelerator with the platform backend.
///
/// `Ok(false)` means "that combination is taken"; `Err` means the backend failed.
fn register_native(
    action: ShortcutAction,
    accelerator: &Accelerator,
    sink: &RequestSink,
) -> Result<bool, CoreError> {
    #[cfg(target_os = "linux")]
    {
        crate::linux::shortcuts::register(action, accelerator, sink)
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::shortcuts::register(action, accelerator, sink)
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::shortcuts::register(action, accelerator, sink)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (action, accelerator, sink);
        Ok(false)
    }
}

/// Sends a fired shortcut to the request queue as [`OsRequest::Shortcut`].
#[cfg(target_os = "linux")]
pub(crate) fn fire(action: ShortcutAction, sink: &RequestSink) {
    sink.push(crate::OsRequest::Shortcut(action));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ten_slots_match_the_store_keys_and_commands() {
        let expected = [
            ("shortcuts.playPause", "playPause", Command::PlayPause),
            ("shortcuts.next", "next", Command::Next),
            ("shortcuts.previous", "previous", Command::Previous),
            ("shortcuts.thumbsUp", "toggleLike", Command::ToggleLike),
            ("shortcuts.thumbsDown", "toggleDislike", Command::ToggleDislike),
            ("shortcuts.volumeUp", "volumeUp", Command::VolumeUp),
            ("shortcuts.volumeDown", "volumeDown", Command::VolumeDown),
            ("shortcuts.volumeMute", "toggleMute", Command::ToggleMute),
            ("shortcuts.toggleShuffle", "shuffle", Command::Shuffle),
            ("shortcuts.toggleRepeat", "cycleRepeatMode", Command::CycleRepeatMode),
        ];
        assert_eq!(ALL_SHORTCUTS.len(), expected.len());
        for (action, (key, remote, command)) in ALL_SHORTCUTS.into_iter().zip(expected) {
            assert_eq!(action.store_key(), key);
            assert_eq!(action.remote_command(), remote);
            assert_eq!(action.command(), command);
            assert_eq!(action.command().as_remote_name(), remote);
            assert_eq!(ShortcutAction::from_store_key(key), Some(action));
        }
        assert_eq!(ShortcutAction::from_store_key("shortcuts.nope"), None);
    }

    #[test]
    fn table_get_and_set_are_symmetric() {
        let mut table = ShortcutTable::default();
        for action in ALL_SHORTCUTS {
            assert_eq!(table.get(action), "");
            table.set(action, format!("CmdOrCtrl+{}", action.remote_command()));
        }
        for action in ALL_SHORTCUTS {
            assert_eq!(table.get(action), format!("CmdOrCtrl+{}", action.remote_command()));
        }
        assert_eq!(table.bound().len(), 10);
        assert_eq!(table.bound()[0].0, ShortcutAction::PlayPause);
    }

    #[test]
    fn empty_bindings_are_unbound_not_failures() {
        let manager = ShortcutManager::new();
        let sink = RequestSink::default();
        let outcomes = manager.reconcile(&ShortcutTable::default(), &sink).unwrap();
        assert_eq!(outcomes.len(), 10);
        assert!(outcomes.iter().all(|o| *o == ShortcutOutcome::Unbound));
        assert!(manager.failure_snapshot().is_empty());
        assert!(sink.is_empty());
    }

    #[test]
    fn invalid_accelerators_are_reported_per_slot() {
        let manager = ShortcutManager::new();
        let sink = RequestSink::default();
        let mut table = ShortcutTable::default();
        table.set(ShortcutAction::PlayPause, "Alt+Alt+Q");
        table.set(ShortcutAction::Next, "CmdOrCtrl+Shift+");
        table.set(ShortcutAction::Previous, "CmdOrCtrl+Multiplier");
        let outcomes = manager.reconcile(&table, &sink).unwrap();
        assert!(matches!(outcomes[0], ShortcutOutcome::Failed(ShortcutFailure::Invalid { .. })));
        assert!(matches!(outcomes[1], ShortcutOutcome::Failed(ShortcutFailure::Invalid { .. })));
        assert!(matches!(outcomes[2], ShortcutOutcome::Failed(ShortcutFailure::Unmappable { .. })));
        let failures = manager.failure_snapshot();
        assert_eq!(failures.len(), 3);
        assert_eq!(failures[0].action(), ShortcutAction::PlayPause);
        // The messages are human-readable and name the slot.
        assert!(failures[0].to_string().contains("PlayPause"), "{failures:?}");
    }

    #[test]
    fn wayland_reports_unsupported_instead_of_pretending() {
        let backend = ShortcutBackend {
            available: false,
            session: SessionKind::Wayland,
            note: "no compositor support".into(),
        };
        let manager = ShortcutManager::new();
        let sink = RequestSink::default();
        let outcome = manager
            .register_one(ShortcutAction::PlayPause, "CmdOrCtrl+Shift+P", &backend, &sink)
            .unwrap();
        match outcome {
            ShortcutOutcome::Failed(ShortcutFailure::Unsupported { reason, .. }) => {
                assert_eq!(reason, "no compositor support");
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[test]
    fn backend_detection_explains_itself_when_unavailable() {
        let backend = ShortcutBackend::detect();
        if backend.available {
            assert!(backend.note.is_empty());
        } else {
            assert!(!backend.note.is_empty());
        }
    }

    #[test]
    fn failures_carry_the_offending_string() {
        let failure = ShortcutFailure::Invalid {
            action: ShortcutAction::VolumeUp,
            accelerator: "Alt+Alt+X".into(),
            reason: AcceleratorError::MalformedModifiers("Alt+Alt+X".into()),
        };
        let text = failure.to_string();
        assert!(text.contains("VolumeUp"));
        assert!(text.contains("Alt+Alt+X"));
        assert_eq!(failure.action(), ShortcutAction::VolumeUp);
    }
}
