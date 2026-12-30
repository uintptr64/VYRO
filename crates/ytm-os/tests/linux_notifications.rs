#![cfg(target_os = "linux")]

//! Now-playing notifications against a mock `org.freedesktop.Notifications` daemon on a
//! private session bus (§18, F312, F313).
//!
//! The child process installs the OS layer with `showNotificationOnSongChange` on, the test
//! serves a notification daemon that records every `Notify` call and replies with an id.
//! Pushing a playing track must produce exactly one `Notify` with the spec's arguments;
//! pushing the same track again must not produce a second one; pausing and resuming the same
//! track must not either; a new track must.

mod common;

use std::sync::{Arc, Mutex};

use common::{MockWatcher, PrivateBus, TempDir, icons_dir, is_child, run_child, wait_child};

/// What the mock daemon received.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Received {
    app_name: String,
    summary: String,
    body: String,
    urgency: u8,
    suppress_sound: bool,
    timeout: i32,
}

#[test]
fn a_song_change_shows_one_silent_low_urgency_notification() {
    if is_child() {
        return;
    }
    let dir = TempDir::new("notify");
    let bus = PrivateBus::start(dir.path());
    let child = run_child(
        "notify_child_observes_the_notify_calls",
        &[
            ("DBUS_SESSION_BUS_ADDRESS", bus.address.as_str()),
            ("HOME", dir.path().to_str().unwrap()),
            ("XDG_CONFIG_HOME", dir.path().join("config").to_str().unwrap()),
            ("XDG_RUNTIME_DIR", dir.path().to_str().unwrap()),
            ("XDG_SESSION_TYPE", "wayland"),
        ],
    );
    wait_child(child, "the notification child");
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl MockNotifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        _replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let urgency: u8 =
            hints.get("urgency").and_then(|value| value.clone().try_into().ok()).unwrap_or(1);
        let suppress_sound: bool = hints
            .get("suppress-sound")
            .and_then(|value| value.clone().try_into().ok())
            .unwrap_or(false);
        self.received.lock().unwrap().push(Received {
            app_name,
            summary,
            body,
            urgency,
            suppress_sound,
            timeout: expire_timeout,
        });
        1
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec!["actions".into(), "body".into()]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        ("ytm-os-test-daemon".into(), "ytm-os".into(), "1.0".into(), "1.2".into())
    }

    fn close_notification(&self, _id: u32) {}
}

struct MockNotifications {
    received: Arc<Mutex<Vec<Received>>>,
}

#[test]
fn notify_child_observes_the_notify_calls() {
    if !is_child() {
        return;
    }
    let received = Arc::new(Mutex::new(Vec::new()));
    let connection = zbus::blocking::Connection::session().expect("bus");
    connection
        .object_server()
        .at("/org/freedesktop/Notifications", MockNotifications { received: Arc::clone(&received) })
        .expect("serve the mock daemon");
    connection.request_name("org.freedesktop.Notifications").expect("claim the daemon name");
    let _watcher = MockWatcher::install();

    use ytm_core::Integration;
    let layer = ytm_os::OsLayer::new(ytm_os::OsLayerConfig {
        tray_icon_style: 1,
        icons_dir: Some(icons_dir()),
        notify_on_song_change: true,
        start_on_boot: false,
        enhanced_media: false,
        progress_in_taskbar: false,
        executable: std::path::PathBuf::from("/usr/bin/vyro"),
        window: None,
        ..ytm_os::OsLayerConfig::default()
    });
    layer.enable().expect("enable with notifications");

    // A playing track with no thumbnails (so no https fetch is attempted).
    layer.update_player_state(&track("vid1", "First Song", "First Artist")).expect("push");
    // Same track again: no second notification.
    layer.update_player_state(&track("vid1", "First Song", "First Artist")).expect("push");
    // Paused then resumed: still the same track, still no second notification.
    let mut paused = track("vid1", "First Song", "First Artist");
    paused.track_state = ytm_core::VideoState::Paused;
    layer.update_player_state(&paused).expect("push paused");
    layer.update_player_state(&track("vid1", "First Song", "First Artist")).expect("push");
    // A different track: one more notification.
    layer.update_player_state(&track("vid2", "Second Song", "Second Artist")).expect("push");

    // F067: toggling `general.showNotificationOnSongChange` off/on through apply_config
    // stops/resumes notifications without reinstalling the layer.
    layer
        .apply_config(ytm_os::OsLayerConfig { notify_on_song_change: false, ..layer.config() })
        .expect("disable notifications");
    layer.update_player_state(&track("vid3", "Muted Song", "Muted Artist")).expect("push");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(received.lock().unwrap().len(), 2, "disabled config must not notify");
    layer
        .apply_config(ytm_os::OsLayerConfig { notify_on_song_change: true, ..layer.config() })
        .expect("enable notifications");
    layer.update_player_state(&track("vid3", "Third Song", "Third Artist")).expect("push");

    // Notification delivery is synchronous in `update_player_state`, but wait briefly so a
    // slow daemon reply cannot make the test flaky.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && received.lock().unwrap().len() < 3 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let got = received.lock().unwrap().clone();
    assert_eq!(got.len(), 3, "exactly one notification per track change, got {got:?}");
    assert_eq!(got[0].summary, "First Song");
    assert_eq!(got[0].body, "First Artist");
    assert_eq!(got[0].urgency, 0, "urgency: low");
    assert!(got[0].suppress_sound, "silent: true");
    assert_eq!(got[0].timeout, 5_000, "auto-close after 5 s");
    assert_eq!(got[1].summary, "Second Song");
    assert_eq!(got[1].body, "Second Artist");
    assert_eq!(got[2].summary, "Third Song");
    assert_eq!(got[2].body, "Third Artist");

    drop(connection);
}

fn track(id: &str, title: &str, author: &str) -> ytm_core::PlayerState {
    let mut track = ytm_core::Track::placeholder(id);
    track.title = title.into();
    track.author = author.into();
    track.duration_seconds = 180;
    track.metadata_filled = true;
    ytm_core::PlayerState {
        track_state: ytm_core::VideoState::Playing,
        track: Some(track),
        ..ytm_core::PlayerState::default()
    }
}
