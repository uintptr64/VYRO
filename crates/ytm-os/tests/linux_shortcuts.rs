#![cfg(target_os = "linux")]

//! Global-shortcut reporting: an honest answer on Wayland, and a clear error per binding.
//!
//! The Wayland half has to run with `XDG_SESSION_TYPE=wayland`, which is why it is a child
//! process. The failure-list half is pure and runs in-process.

mod common;

use common::{TempDir, is_child, run_child, wait_child};

#[test]
fn wayland_says_shortcuts_cannot_be_registered_instead_of_pretending() {
    if is_child() {
        return;
    }
    let dir = TempDir::new("shortcuts-wayland");
    let child = run_child(
        "shortcuts_child_on_wayland_reports_unsupported",
        &[
            ("XDG_SESSION_TYPE", "wayland"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("HOME", dir.path().to_str().unwrap()),
            ("XDG_RUNTIME_DIR", dir.path().to_str().unwrap()),
        ],
    );
    wait_child(child, "the Wayland shortcut child");
}

#[test]
fn shortcuts_child_on_wayland_reports_unsupported() {
    if !is_child() {
        return;
    }
    assert_eq!(std::env::var("XDG_SESSION_TYPE").as_deref(), Ok("wayland"));
    let backend = ytm_os::ShortcutManager::new().backend_note();
    assert!(!backend.available, "Wayland cannot deliver global keys");
    assert_eq!(backend.session, ytm_os::SessionKind::Wayland);
    assert!(!backend.session.can_grab_globally());
    assert!(backend.note.contains("Wayland"), "the note must name the reason: {}", backend.note);
    assert!(
        backend.note.contains("media keys") || backend.note.contains("shortcut settings"),
        "the note must say what to do instead: {}",
        backend.note
    );

    // A bound shortcut must come back as `Unsupported` with that explanation, never as
    // "registered".
    let manager = ytm_os::ShortcutManager::new();
    let sink: ytm_os::RequestSink = Default::default();
    let mut table = ytm_os::ShortcutTable::default();
    table.set(ytm_os::ShortcutAction::PlayPause, "CmdOrCtrl+Shift+P");
    table.set(ytm_os::ShortcutAction::Next, "CmdOrCtrl+Shift+Right");
    let outcomes = manager.reconcile(&table, &sink).expect("reconcile reports, never throws");
    assert_eq!(outcomes.len(), 10);
    let failures = manager.failure_snapshot();
    assert_eq!(failures.len(), 2, "both bound shortcuts must be reported: {failures:?}");
    for failure in &failures {
        match failure {
            ytm_os::ShortcutFailure::Unsupported { reason, .. } => {
                assert!(reason.contains("Wayland"), "{reason}");
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }
    // Nothing may have been queued as if a key had been pressed.
    assert!(sink.is_empty());
    // The unbound slots are not failures.
    assert!(!failures.iter().any(|f| f.action() == ytm_os::ShortcutAction::ThumbsUp));
}

#[test]
fn a_malformed_binding_is_a_clear_per_slot_error() {
    let manager = ytm_os::ShortcutManager::new();
    let sink: ytm_os::RequestSink = Default::default();
    let mut table = ytm_os::ShortcutTable::default();
    table.set(ytm_os::ShortcutAction::PlayPause, "Alt+Alt+Q");
    table.set(ytm_os::ShortcutAction::VolumeUp, "CmdOrCtrl+NotAKey");
    let outcomes = manager.reconcile(&table, &sink).expect("reconcile");
    // Even on a headless box the parse/unmappable errors come first: they need no OS.
    assert!(matches!(
        outcomes[0],
        ytm_os::ShortcutOutcome::Failed(ytm_os::ShortcutFailure::Invalid { .. })
    ));
    assert!(matches!(
        outcomes[5],
        ytm_os::ShortcutOutcome::Failed(ytm_os::ShortcutFailure::Unmappable { .. })
    ));
    let failures = manager.failure_snapshot();
    assert_eq!(failures.len(), 2);
    let text = failures[0].to_string();
    assert!(text.contains("PlayPause"), "{text}");
    assert!(text.contains("Alt+Alt+Q"), "{text}");
    // Empty strings are unbound, not failures.
    assert!(matches!(outcomes[1], ytm_os::ShortcutOutcome::Unbound));
}

#[test]
fn the_ten_slots_and_their_commands_are_pinned() {
    let expected = [
        ("shortcuts.playPause", "playPause"),
        ("shortcuts.next", "next"),
        ("shortcuts.previous", "previous"),
        ("shortcuts.thumbsUp", "toggleLike"),
        ("shortcuts.thumbsDown", "toggleDislike"),
        ("shortcuts.volumeUp", "volumeUp"),
        ("shortcuts.volumeDown", "volumeDown"),
        ("shortcuts.volumeMute", "toggleMute"),
        ("shortcuts.toggleShuffle", "shuffle"),
        ("shortcuts.toggleRepeat", "cycleRepeatMode"),
    ];
    for action in ytm_os::shortcuts::ALL_SHORTCUTS {
        let index = ytm_os::shortcuts::ALL_SHORTCUTS
            .iter()
            .position(|candidate| *candidate == action)
            .unwrap();
        assert_eq!(action.store_key(), expected[index].0);
        assert_eq!(action.remote_command(), expected[index].1);
        assert_eq!(action.command().as_remote_name(), expected[index].1);
    }
}
