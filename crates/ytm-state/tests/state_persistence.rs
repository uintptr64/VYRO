//! `ytm-state` against a real `config.json`: what lands on disk, when it lands, and what a
//! restored window does when its monitor is gone.
//!
//! The clock is manual, so the 30 s debounce is tested in microseconds rather than by making
//! the suite wait.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ytm_core::Rect;
use ytm_state::{
    FlushOutcome, ManualClock, Monitor, STATE_KEYS, StateStore, StateUpdate, WRITE_DELAY_MS,
};
use ytm_store::{SettingsStore, StorePaths};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("vyro-state-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn settings(&self) -> SettingsStore {
        SettingsStore::load(StorePaths::from_user_data(self.path())).expect("load settings")
    }

    fn document(&self) -> serde_json::Value {
        let text = std::fs::read_to_string(self.path().join("config.json")).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect { x, y, width, height }
}

#[test]
fn f115_state_writes_are_debounced_by_thirty_seconds() {
    let dir = TempDir::new("debounce");
    let clock = ManualClock::new();
    let state = StateStore::with_clock(dir.settings(), Arc::new(clock.clone()));

    state.update(StateUpdate::new().window_bounds(rect(40, 40, 1280, 720)));
    // Nothing on disk yet: the file does not even exist until the first flush.
    assert!(!dir.path().join("config.json").exists());

    clock.advance(WRITE_DELAY_MS - 1);
    assert!(matches!(state.flush_if_due(), FlushOutcome::Waiting { .. }));
    assert!(!dir.path().join("config.json").exists());

    clock.advance(1);
    assert_eq!(state.flush_if_due(), FlushOutcome::Written);
    let document = dir.document();
    assert_eq!(document["state"]["windowBounds"]["width"], 1280);
    assert_eq!(document["state"]["windowBounds"]["x"], 40);
    assert_eq!(document["state"]["lastUrl"], "https://music.youtube.com/");
    assert_eq!(state.writes(), 1);
}

#[test]
fn f116_a_crashed_process_does_not_overwrite_good_state() {
    let dir = TempDir::new("crash");
    let clock = ManualClock::new();
    let state = StateStore::with_clock(dir.settings(), Arc::new(clock.clone()));
    state.set_window_bounds(rect(10, 10, 900, 700));
    state.flush();
    assert_eq!(state.writes(), 1);

    // A new window position arrives, and then the process crashes before it is written.
    state.set_window_bounds(rect(999, 999, 100, 100));
    state.block_writes();

    // The app's quit path tries to force a write; it must be refused.
    assert_eq!(state.flush(), FlushOutcome::Blocked);
    assert_eq!(state.flush_if_due(), FlushOutcome::Clean);
    clock.advance(WRITE_DELAY_MS * 2);
    assert_eq!(state.flush_if_due(), FlushOutcome::Clean);

    // The file still holds the last good state.
    let document = dir.document();
    assert_eq!(document["state"]["windowBounds"]["width"], 900);
    assert_eq!(document["state"]["windowBounds"]["x"], 10);

    // Reads keep working, so a recovery path can see the state it has; the queued write was
    // cancelled, so nothing new reached the file.
    assert_eq!(state.read().window_bounds, Some(rect(999, 999, 100, 100)));
    assert!(!state.is_stale(), "the queued write was cancelled");

    // Recovery: re-sync from disk, then allow writes again (D-010).
    state.clear_blocked();
    let restored = state.reload();
    assert_eq!(restored.window_bounds, Some(rect(10, 10, 900, 700)));
    assert_eq!(state.flush(), FlushOutcome::Clean);
    state.set_window_bounds(rect(64, 64, 640, 480));
    assert_eq!(state.flush(), FlushOutcome::Written);
    assert_eq!(dir.document()["state"]["windowBounds"]["width"], 640);
}

#[test]
fn f117_a_forced_write_on_exit_ignores_the_deadline() {
    let dir = TempDir::new("exit");
    let clock = ManualClock::new();
    let state = StateStore::with_clock(dir.settings(), Arc::new(clock.clone()));
    state.set_last_track("dQw4w9WgXcQ", "PL123");
    state.set_last_url("https://music.youtube.com/watch?v=dQw4w9WgXcQ");
    // The deadline is 30 s away, but this is the quit path.
    assert_eq!(state.flush(), FlushOutcome::Written);
    let document = dir.document();
    assert_eq!(document["state"]["lastVideoId"], "dQw4w9WgXcQ");
    assert_eq!(document["state"]["lastPlaylistId"], "PL123");
    assert_eq!(document["state"]["lastUrl"], "https://music.youtube.com/watch?v=dQw4w9WgXcQ");
    // A second flush has nothing to do.
    assert_eq!(state.flush(), FlushOutcome::Clean);
}

#[test]
fn a_saved_window_off_screen_is_corrected_on_restore() {
    let dir = TempDir::new("off-screen");
    let clock = ManualClock::new();
    // First run on a two-monitor desk: the window lives on the second screen.
    let state = StateStore::with_clock(dir.settings(), Arc::new(clock.clone()));
    state.set_window_bounds(rect(2600, 200, 1000, 700));
    state.set_miniplayer_bounds(rect(2700, 900, 600, 400));
    state.flush();

    // Next launch, the second monitor is gone.
    let reopened = StateStore::with_clock(dir.settings(), Arc::new(clock.clone()));
    let monitors = [Monitor::new(rect(0, 0, 1920, 1080))];
    let main = reopened.main_window_bounds(&monitors);
    assert_eq!(main.width, 1000);
    assert_eq!(main.height, 700);
    assert_eq!(main.x, (1920 - 1000) / 2);
    assert_eq!(main.y, (1080 - 700) / 2);
    assert!(ytm_state::is_visible(main, monitors[0].work_area));

    let mini = reopened.miniplayer_bounds(&monitors);
    assert!(mini.x >= 0 && mini.x + mini.width as i32 <= 1920, "miniplayer on screen: {mini:?}");
}

#[test]
fn the_state_object_is_written_as_the_six_schema_keys() {
    let dir = TempDir::new("keys");
    let state = StateStore::with_clock(dir.settings(), Arc::new(ManualClock::new()));
    state.set_last_url("https://music.youtube.com/explore");
    state.set_window_maximized(true);
    state.flush();

    let document = dir.document();
    let object = document["state"].as_object().expect("state object");
    for key in STATE_KEYS {
        let leaf = key.strip_prefix("state.").expect("state key");
        assert!(object.contains_key(leaf), "{key} is missing from {object:?}");
    }
    // Untouched defaults still round-trip.
    assert_eq!(object["miniplayerWindowBounds"], serde_json::Value::Null);
    assert_eq!(object["windowMaximized"], true);
}

#[test]
fn a_hand_edited_file_with_a_broken_field_still_opens_a_window() {
    let dir = TempDir::new("broken");
    std::fs::write(
        dir.path().join("config.json"),
        br#"{
          "metadata": { "version": 1, "appVersion": "2.1.0" },
          "state": { "lastVideoId": "abc", "windowBounds": "not a rect" },
          "appearance": { "zoom": 100 }
        }"#,
    )
    .expect("write config");

    let state = StateStore::with_clock(dir.settings(), Arc::new(ManualClock::new()));
    let restored = state.read();
    assert_eq!(restored.last_video_id, "abc");
    assert_eq!(restored.window_bounds, None, "the broken field falls back to None");
    assert_eq!(restored.last_url, "https://music.youtube.com/");
    // A window can still be placed.
    let placed = state.main_window_bounds(&[Monitor::new(rect(0, 0, 1920, 1080))]);
    assert_eq!(placed.width, 1280);
}

#[test]
fn resume_uses_the_saved_track_only_when_asked() {
    let dir = TempDir::new("resume");
    let state = StateStore::with_clock(dir.settings(), Arc::new(ManualClock::new()));
    state.set_last_track("vid1", "PL9");
    state.set_last_url("https://music.youtube.com/watch?v=vid1&list=PL9");
    state.flush();

    assert_eq!(state.resume_track(false), None);
    assert_eq!(state.start_url(false), "https://music.youtube.com/");
    assert_eq!(state.resume_track(true), Some(("vid1".to_string(), "PL9".to_string())));
    assert_eq!(state.start_url(true), "https://music.youtube.com/watch?v=vid1&list=PL9");
}

#[test]
fn f037_f038_saved_bounds_and_maximized_state_survive_restart() {
    let dir = TempDir::new("bounds-restart");
    let clock = ManualClock::new();
    let state = StateStore::with_clock(dir.settings(), Arc::new(clock.clone()));
    // Live resize/move updates and maximize/unmaximize (spec §4.4): each update marks the
    // state stale and the close path force-writes the latest values.
    state.set_window_bounds(rect(100, 120, 1280, 720));
    state.set_window_bounds(rect(140, 160, 1100, 650));
    state.set_window_maximized(true);
    state.set_window_maximized(false);
    state.set_window_bounds(rect(180, 200, 1000, 600));
    assert_eq!(state.flush(), FlushOutcome::Written);

    let reopened = StateStore::with_clock(dir.settings(), Arc::new(clock));
    let read = reopened.read();
    assert_eq!(read.window_bounds, Some(rect(180, 200, 1000, 600)));
    assert!(!read.window_maximized);
    let monitors = [Monitor::new(rect(0, 0, 1920, 1080))];
    assert_eq!(reopened.main_window_bounds(&monitors), rect(180, 200, 1000, 600));
    // Saved bounds are used as-is, not divided by the display scale factor.
    assert_eq!(reopened.main_window_bounds(&monitors).width, 1000);

    // Maximize is persisted separately from bounds.
    reopened.set_window_maximized(true);
    assert_eq!(reopened.flush(), FlushOutcome::Written);
    let again = StateStore::with_clock(dir.settings(), Arc::new(ManualClock::new()));
    assert!(again.read().window_maximized);
    assert_eq!(again.read().window_bounds, Some(rect(180, 200, 1000, 600)));
}
