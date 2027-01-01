//! End-to-end tests for `ytm-store` against a real directory.
//!
//! These cover the four situations the original app got wrong or handled by accident:
//! a corrupt file, an interrupted write, an unknown key, and concurrent writers. They use
//! the same public API the app uses, so they also pin the contract other crates rely on.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use ytm_store::{
    LoadOutcome, SettingsStore, StoreError, StoreEvent, StorePaths, atomic, document, schema,
};

/// A throwaway settings directory.
struct Fixture {
    root: std::path::PathBuf,
    paths: StorePaths,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("ytm-store-it-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let paths = StorePaths::from_user_data(root.join("userdata"));
        Self { root, paths }
    }

    fn load(&self) -> SettingsStore {
        SettingsStore::load_with_version(self.paths.clone(), "2.1.0").unwrap()
    }

    fn write_raw(&self, text: &str) {
        fs::create_dir_all(self.paths.user_data()).unwrap();
        fs::write(self.paths.config_file(), text).unwrap();
    }

    fn read_file(&self) -> String {
        fs::read_to_string(self.paths.config_file()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_missing_file_yields_defaults_and_creates_nothing() {
    let fixture = Fixture::new("missing");
    let store = fixture.load();
    assert!(!fixture.paths.config_file().exists(), "loading must not create the file");
    assert_eq!(store.get_number("appearance.zoom"), Some(100));
    assert_eq!(store.get_bool("playback.continueWhereYouLeftOff"), Some(true));
    assert_eq!(store.get_string("state.lastUrl").as_deref(), Some(schema::DEFAULT_URL));
    assert!(!store.is_dirty());
}

#[test]
fn every_default_is_visible_through_the_store() {
    let fixture = Fixture::new("defaults");
    let store = fixture.load();
    for spec in schema::KEYS {
        assert!(store.get(spec.key).is_some(), "missing default for {}", spec.key);
    }
    assert_eq!(store.get_bool("integrations.enhancedMediaServiceEnabled"), Some(true));
    assert_eq!(store.get_bool("integrations.companionServerCORSWildcardEnabled"), Some(true));
    assert_eq!(store.get_non_null("appearance.customCSSPath"), None);
    for key in [
        "shortcuts.playPause",
        "shortcuts.next",
        "shortcuts.previous",
        "shortcuts.thumbsUp",
        "shortcuts.thumbsDown",
        "shortcuts.volumeUp",
        "shortcuts.volumeDown",
        "shortcuts.volumeMute",
        "shortcuts.toggleShuffle",
        "shortcuts.toggleRepeat",
    ] {
        assert_eq!(store.get_string(key).as_deref(), Some(""), "{key}");
    }
}

#[test]
fn a_written_setting_survives_a_restart() {
    let fixture = Fixture::new("persist");
    {
        let store = fixture.load();
        store.set("appearance.zoom", json!(130)).unwrap();
        store.set("general.hideToTrayOnClose", json!(true)).unwrap();
        store.set("shortcuts.playPause", json!("CmdOrCtrl+Alt+P")).unwrap();
        store.set("playback.speed", json!(1.5)).unwrap();
    }
    let store = fixture.load();
    assert_eq!(store.get_number("appearance.zoom"), Some(130));
    assert_eq!(store.get_bool("general.hideToTrayOnClose"), Some(true));
    assert_eq!(store.get_string("shortcuts.playPause").as_deref(), Some("CmdOrCtrl+Alt+P"));
    assert_eq!(store.get_f64("playback.speed"), Some(1.5));
}

#[test]
fn an_electron_file_is_read_and_unknown_keys_survive_a_write() {
    let fixture = Fixture::new("electron");
    fixture.write_raw(
        &json!({
            "__internal__": {"migrations": {"version": "2.1.0"}},
            "metadata": {"appVersion": "2.1.0"},
            "appearance": {"zoom": 90, "customCSSPath": "/home/u/skin.css"},
            "shortcuts": {"playPause": "CmdOrCtrl+P"},
            "someFutureKey": {"nested": [1, 2, 3]},
            "state": {"lastUrl": "https://music.youtube.com/watch?v=xyz"}
        })
        .to_string(),
    );
    let store = fixture.load();
    assert_eq!(store.get_number("appearance.zoom"), Some(90));
    assert_eq!(store.get_string("appearance.customCSSPath").as_deref(), Some("/home/u/skin.css"));
    assert_eq!(store.get_string("shortcuts.playPause").as_deref(), Some("CmdOrCtrl+P"));
    assert_eq!(
        store.get_string("state.lastUrl").as_deref(),
        Some("https://music.youtube.com/watch?v=xyz")
    );

    store.set("appearance.zoom", json!(95)).unwrap();
    let written: Value = serde_json::from_str(&fixture.read_file()).unwrap();
    assert_eq!(written["someFutureKey"]["nested"], json!([1, 2, 3]));
    assert_eq!(written["__internal__"]["migrations"]["version"], json!("2.1.0"));
    assert_eq!(written["appearance"]["zoom"], json!(95));
}

#[test]
fn an_unknown_key_cannot_be_written_but_does_not_break_loading() {
    let fixture = Fixture::new("unknown");
    fixture.write_raw(&json!({"totallyUnknown": "kept", "appearance": {"zoom": 100}}).to_string());
    let store = fixture.load();
    assert_eq!(store.get("totallyUnknown"), Some(json!("kept")));
    let error = store.set("appearance.alsoUnknown", json!(1)).unwrap_err();
    assert!(error.to_string().contains("unknown settings key"), "{error}");
    // The rejected write changed nothing at all.
    assert_eq!(store.get_number("appearance.zoom"), Some(100));
    assert!(!fixture.read_file().contains("alsoUnknown"));
}

/// 0.8.3 and older stored two loudness settings. Whatever they hold, the file
/// loads and every other setting stays.
#[test]
fn removed_loudness_settings_do_not_disturb_the_rest() {
    for (name, on, target) in
        [("loudness-old", json!(true), json!(-11.0)), ("loudness-odd", json!("on"), json!(99))]
    {
        let fixture = Fixture::new(name);
        fixture.write_raw(
            &json!({
                "appearance": {"zoom": 90},
                "playback": {
                    "loudnessNormalization": on,
                    "loudnessTargetLufs": target,
                    "speed": 1.5
                }
            })
            .to_string(),
        );
        let loaded = document::load_document(&fixture.paths.config_file(), "2.1.0").unwrap();
        assert!(!matches!(loaded.outcome, LoadOutcome::Corrupt { .. }));
        let store = fixture.load();
        assert_eq!(store.get_number("appearance.zoom"), Some(90));
        assert_eq!(store.get_f64("playback.speed"), Some(1.5));
        store.set("appearance.zoom", json!(95)).unwrap();
        assert_eq!(store.get_f64("playback.speed"), Some(1.5));
    }
}

#[test]
fn a_corrupt_file_is_backed_up_and_defaults_are_used() {
    let fixture = Fixture::new("corrupt");
    fixture.write_raw("{ this is not json ");
    // The outcome is also reported synchronously for callers that want to log it.
    let loaded = document::load_document(&fixture.paths.config_file(), "2.1.0").unwrap();
    assert!(matches!(loaded.outcome, LoadOutcome::Corrupt { .. }));
    // A second load sees the still-broken file and backs it up again (index -2), which is
    // exactly what "never overwrite the broken file" implies.
    let store = fixture.load();
    // Defaults, not a hard failure.
    assert_eq!(store.get_number("appearance.zoom"), Some(100));

    // The unreadable content is preserved for the user.
    let backups: Vec<_> = fs::read_dir(fixture.paths.user_data())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.contains("corrupt"))
        .collect();
    assert_eq!(backups.len(), 2, "{backups:?}");
    for name in &backups {
        let backup = fixture.paths.user_data().join(name);
        assert_eq!(fs::read_to_string(&backup).unwrap(), "{ this is not json ");
    }

    // And the still-broken original is not overwritten by merely loading.
    assert_eq!(fs::read_to_string(fixture.paths.config_file()).unwrap(), "{ this is not json ");
}

#[test]
fn an_oversized_config_file_is_treated_as_corrupt_without_being_loaded() {
    let fixture = Fixture::new("oversized");
    let original = format!(
        "{{\"appearance\":{{\"zoom\":120}},\"padding\":\"{}\"}}",
        "x".repeat(9 * 1024 * 1024)
    );
    fixture.write_raw(&original);
    let loaded = document::load_document(&fixture.paths.config_file(), "2.1.0").unwrap();
    assert!(matches!(loaded.outcome, LoadOutcome::Corrupt { .. }), "{:?}", loaded.outcome);
    assert_eq!(loaded.document.get("appearance.zoom"), Some(&json!(100)));
    assert_eq!(fixture.read_file().len(), original.len(), "original must stay untouched");
    let backups: Vec<_> = fs::read_dir(fixture.paths.user_data())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().contains("corrupt"))
        .collect();
    assert_eq!(backups.len(), 1, "{backups:?}");
    assert_eq!(fs::read(&backups[0]).unwrap().len(), original.len());
}

#[test]
fn an_over_limit_config_reports_its_backup_and_keeps_the_original() {
    let fixture = Fixture::new("oversized-info");
    let original = format!(
        "{{\"appearance\":{{\"zoom\":120}},\"padding\":\"{}\"}}",
        "x".repeat(9 * 1024 * 1024)
    );
    fixture.write_raw(&original);
    let store = fixture.load();
    let corrupt = store.corrupt_file().expect("corrupt info must be retained for the caller");
    assert!(corrupt.reason.contains("exceeds"), "{}", corrupt.reason);
    assert!(corrupt.backup.exists(), "{}", corrupt.backup.display());
    assert_eq!(fs::read(&corrupt.backup).unwrap().len(), original.len());
    assert_eq!(fixture.read_file().len(), original.len(), "original must stay in place");
    assert_eq!(store.get_number("appearance.zoom"), Some(100));
}

#[test]
fn reloading_an_over_limit_or_corrupt_file_keeps_live_settings() {
    let fixture = Fixture::new("reload-corrupt");
    fixture.write_raw(&json!({"appearance": {"zoom": 125}}).to_string());
    let store = fixture.load();
    assert_eq!(store.get_number("appearance.zoom"), Some(125));
    let oversized = format!(
        "{{\"appearance\":{{\"zoom\":90}},\"padding\":\"{}\"}}",
        "x".repeat(9 * 1024 * 1024)
    );
    fixture.write_raw(&oversized);
    let error = store.reload().unwrap_err();
    assert!(matches!(error, StoreError::Corrupt { .. }), "{error:?}");
    assert_eq!(
        store.get_number("appearance.zoom"),
        Some(125),
        "live settings must survive a failed reload"
    );
    assert_eq!(fixture.read_file().len(), oversized.len(), "original stays untouched");
    let backups = fs::read_dir(fixture.paths.user_data())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains("corrupt"))
        .count();
    assert!(backups >= 1, "reload must preserve a backup");
}

#[test]
fn an_empty_file_is_treated_as_corrupt_not_as_defaults() {
    let fixture = Fixture::new("empty");
    fixture.write_raw("");
    let store = fixture.load();
    assert_eq!(store.get_number("appearance.zoom"), Some(100));
    let backups = fs::read_dir(fixture.paths.user_data())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains("corrupt"))
        .count();
    assert_eq!(backups, 1);
}

#[test]
fn a_non_object_document_is_treated_as_corrupt() {
    let fixture = Fixture::new("array");
    fixture.write_raw("[1, 2, 3]");
    let store = fixture.load();
    assert_eq!(store.get_number("appearance.zoom"), Some(100));
}

#[test]
fn an_interrupted_write_leaves_the_old_content_and_recovers() {
    let fixture = Fixture::new("interrupted");
    {
        let store = fixture.load();
        store.set("appearance.zoom", json!(120)).unwrap();
    }
    let good = fixture.read_file();

    // A process killed between creating the temp file and renaming it leaves exactly this.
    let temp = atomic::temp_path(&fixture.paths.config_file());
    fs::write(&temp, "{\"appearance\": {\"zoom\": ").unwrap();
    assert!(temp.exists());

    let store = fixture.load();
    // The temp file is gone and the real file was never touched.
    assert!(!temp.exists(), "stale temp file should be removed on load");
    assert_eq!(fixture.read_file(), good);
    assert_eq!(store.get_number("appearance.zoom"), Some(120));
    assert!(!store.is_dirty());
}

#[test]
fn a_write_that_cannot_rename_keeps_the_previous_file() {
    let fixture = Fixture::new("renamefail");
    let store = fixture.load();
    store.set("appearance.zoom", json!(120)).unwrap();
    let good = fixture.read_file();

    // Block the temp file by creating a directory where it would go.
    let temp = atomic::temp_path(&fixture.paths.config_file());
    fs::create_dir_all(&temp).unwrap();
    let error = store.set("appearance.zoom", json!(140)).unwrap_err();
    assert!(error.to_string().contains("config.json"), "{error}");
    assert_eq!(fixture.read_file(), good);
    // The change is kept in memory and reported as unsaved.
    assert_eq!(store.get_number("appearance.zoom"), Some(140));
    assert!(store.is_dirty());

    // Once the obstruction is gone, a flush writes it.
    fs::remove_dir_all(&temp).unwrap();
    store.flush().unwrap();
    assert!(!store.is_dirty());
    let written: Value = serde_json::from_str(&fixture.read_file()).unwrap();
    assert_eq!(written["appearance"]["zoom"], json!(140));
}

#[test]
fn concurrent_writers_all_land_and_the_file_stays_parseable() {
    let fixture = Fixture::new("concurrent");
    let store = Arc::new(fixture.load());
    let rounds = 40;

    let mut handles = Vec::new();
    for worker in 0..4u8 {
        let store = Arc::clone(&store);
        handles.push(std::thread::spawn(move || {
            for round in 0..rounds {
                let key = match worker {
                    0 => "appearance.zoom",
                    1 => "playback.crossfadeSeconds",
                    2 => "general.startOnBoot",
                    _ => "playback.progressInTaskbar",
                };
                let value = match worker {
                    0 => json!(30 + (round % 60) as i64),
                    1 => json!(1 + (round % 12) as i64),
                    2 => json!(round % 2 == 0),
                    _ => json!(round % 2 == 1),
                };
                store.set(key, value).unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    // The file on disk is a complete, parseable document containing every worker's key.
    let text = fixture.read_file();
    let written: Value = serde_json::from_str(&text).unwrap();
    for key in ["appearance.zoom", "playback.crossfadeSeconds"] {
        assert!(
            written[key.split_once('.').unwrap().0][key.split_once('.').unwrap().1].is_number()
        );
    }
    assert!(!atomic::temp_path(&fixture.paths.config_file()).exists());

    // And what a fresh load sees equals what the store in memory holds.
    let reloaded = fixture.load();
    assert_eq!(reloaded.snapshot(), store.snapshot());
}

#[test]
fn concurrent_readers_never_see_a_partial_document() {
    let fixture = Fixture::new("readers");
    let store = Arc::new(fixture.load());
    store.set("appearance.zoom", json!(100)).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let bad = Arc::new(AtomicUsize::new(0));

    let reader = {
        let paths = fixture.paths.clone();
        let stop = Arc::clone(&stop);
        let bad = Arc::clone(&bad);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Ok(text) = fs::read_to_string(paths.config_file())
                    && serde_json::from_str::<Value>(&text).is_err()
                {
                    bad.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
    };
    for round in 0..100 {
        store.set("appearance.zoom", json!(30 + (round % 60))).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert_eq!(bad.load(Ordering::Relaxed), 0, "a reader saw a partially written file");
}

#[test]
fn subscribers_see_one_notification_per_real_change() {
    let fixture = Fixture::new("notify");
    let store = fixture.load();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let _sub = store.subscribe(move |event| {
        if let StoreEvent::Changed { changes, .. } = event {
            sink.lock().unwrap().push(changes.clone());
        }
    });

    store.set("appearance.zoom", json!(110)).unwrap();
    // Same value again: nothing to say.
    store.set("appearance.zoom", json!(110)).unwrap();
    store
        .set_many(&[("appearance.zoom", json!(120)), ("general.hideToTrayOnClose", json!(true))])
        .unwrap();

    let events = events.lock().unwrap();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].len(), 1);
    assert_eq!(events[0][0].key, "appearance.zoom");
    assert_eq!(events[0][0].old, Some(json!(100)));
    assert_eq!(events[0][0].new, Some(json!(110)));
    assert_eq!(events[1].len(), 2);
}

#[test]
fn a_set_many_is_all_or_nothing() {
    let fixture = Fixture::new("setmany");
    let store = fixture.load();
    let error = store
        .set_many(&[("appearance.zoom", json!(120)), ("appearance.zoomTooBig", json!(1))])
        .unwrap_err();
    assert!(error.to_string().contains("unknown settings key"), "{error}");
    assert_eq!(store.get_number("appearance.zoom"), Some(100));
    assert!(!fixture.paths.config_file().exists());
}

#[test]
fn dropping_a_subscription_stops_notifications() {
    let fixture = Fixture::new("unsub");
    let store = fixture.load();
    let count = Arc::new(AtomicUsize::new(0));
    {
        let count = Arc::clone(&count);
        let _sub = store.subscribe(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        });
        store.set("appearance.zoom", json!(110)).unwrap();
    }
    store.set("appearance.zoom", json!(120)).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(store.subscriber_count(), 0);
}

#[test]
fn a_panicking_subscriber_does_not_stop_the_others() {
    let fixture = Fixture::new("panicsub");
    let store = fixture.load();
    let count = Arc::new(AtomicUsize::new(0));
    let _bomb = store.subscribe(|_| panic!("subscriber exploded"));
    let _counter = {
        let count = Arc::clone(&count);
        store.subscribe(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        })
    };
    store.set("appearance.zoom", json!(110)).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn a_pre_rewrite_backup_is_taken_once_and_never_overwritten() {
    let fixture = Fixture::new("backup");
    fixture.write_raw(&json!({"appearance": {"zoom": 100}, "legacy": true}).to_string());
    let original = fixture.read_file();

    let store = fixture.load();
    store.set("appearance.zoom", json!(115)).unwrap();

    let backup = fixture.paths.pre_rewrite_backup();
    assert!(backup.exists(), "a backup of the existing file should be taken");
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);

    // A later change must not replace the backup with a newer state.
    store.set("appearance.zoom", json!(125)).unwrap();
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);
}

#[test]
fn retired_lastfm_settings_are_dropped_on_load() {
    let fixture = Fixture::new("lastfm-dropped");
    fixture.write_raw(
        &json!({
            "__internal__": {"migrations": {"version": "2.0.0"}},
            "appearance": {"zoom": 80},
            "integrations": {"lastFMEnabled": true},
            "lastfm": {"api_key": "k"}
        })
        .to_string(),
    );
    let store = fixture.load();
    assert_eq!(store.get("integrations.lastFMEnabled"), None);
    assert_eq!(store.get("lastfm"), None);
    assert_eq!(store.get_number("appearance.zoom"), Some(80));
    assert_eq!(store.get_string("__internal__.migrations.version").as_deref(), Some("2.0.0"));
}

#[test]
fn retired_notification_setting_is_dropped_on_load_and_write() {
    let fixture = Fixture::new("notify-dropped");
    fixture.write_raw(
        &json!({
            "__internal__": {"migrations": {"version": "2.1.0"}},
            "general": {
                "showNotificationOnSongChange": true,
                "hideToTrayOnClose": true
            },
            "appearance": {"zoom": 80}
        })
        .to_string(),
    );
    let store = fixture.load();
    assert_eq!(store.get("general.showNotificationOnSongChange"), None);
    assert_eq!(store.get_bool("general.hideToTrayOnClose"), Some(true));
    assert_eq!(store.get_number("appearance.zoom"), Some(80));
    store.set("appearance.zoom", json!(90)).unwrap();
    let written: Value = serde_json::from_str(&fixture.read_file()).unwrap();
    assert!(written["general"].get("showNotificationOnSongChange").is_none());
    assert_eq!(written["general"]["hideToTrayOnClose"], json!(true));
}

#[test]
fn reload_picks_up_an_external_edit_and_reports_the_diff() {
    let fixture = Fixture::new("reload");
    let store = fixture.load();
    store.set("appearance.zoom", json!(110)).unwrap();

    let mut external: Value = serde_json::from_str(&fixture.read_file()).unwrap();
    external["appearance"]["zoom"] = json!(140);
    external["general"]["startOnBoot"] = json!(true);
    fixture.write_raw(&serde_json::to_string_pretty(&external).unwrap());

    let changes = store.reload().unwrap();
    assert_eq!(store.get_number("appearance.zoom"), Some(140));
    assert_eq!(store.get_bool("general.startOnBoot"), Some(true));
    let keys: Vec<&str> = changes.iter().map(|change| change.key.as_str()).collect();
    assert!(keys.contains(&"appearance.zoom"), "{keys:?}");
    assert!(keys.contains(&"general.startOnBoot"), "{keys:?}");
    assert!(!store.is_dirty(), "a reload commits what it read");
}

#[test]
fn removing_a_key_falls_back_to_its_default_on_the_next_load() {
    let fixture = Fixture::new("remove");
    {
        let store = fixture.load();
        store.set("appearance.customCSSPath", json!("/tmp/a.css")).unwrap();
        store.remove("appearance.customCSSPath").unwrap();
        assert_eq!(store.get("appearance.customCSSPath"), None);
    }
    let store = fixture.load();
    // Missing keys are refilled from the schema on load, so the original's `conf`
    // defaults keep working for files written by older versions.
    assert_eq!(store.get_non_null("appearance.customCSSPath"), None);
}

#[test]
fn an_invalid_value_is_rejected_before_it_reaches_the_disk() {
    let fixture = Fixture::new("invalid");
    let store = fixture.load();
    for (key, value) in [
        ("appearance.zoom", json!(400)),
        ("appearance.zoom", json!("large")),
        ("appearance.trayIconStyle", json!(7)),
        ("general.startOnBoot", json!("yes")),
        ("state.windowBounds", json!({"x": 1})),
    ] {
        assert!(store.set(key, value.clone()).is_err(), "{key} accepted {value}");
    }
    assert!(!fixture.paths.config_file().exists());
}

#[test]
fn secrets_report_availability_without_touching_a_real_keyring() {
    let fixture = Fixture::new("secrets");
    let store = fixture.load();
    // The description is never empty and never contains a secret.
    let description = store.secrets().describe();
    assert!(!description.is_empty(), "{description}");
}

#[test]
fn a_config_with_lastfm_keys_loads_without_error_and_keeps_other_settings() {
    let fixture = Fixture::new("lastfm-upgrade");
    fixture.write_raw(
        &json!({
            "__internal__": {"migrations": {"version": "2.1.0"}},
            "metadata": {"version": 1, "appVersion": "2.1.0"},
            "appearance": {"zoom": 130, "trayIconStyle": 2},
            "playback": {"continueWhereYouLeftOff": false},
            "integrations": {
                "companionServerEnabled": true,
                "lastFMEnabled": true
            },
            "lastfm": {
                "sessionKey": "abcdef",
                "scrobblePercent": 75,
                "api_key": "k",
                "secret": "s",
                "token": "t"
            },
            "shortcuts": {"playPause": "CmdOrCtrl+P"}
        })
        .to_string(),
    );
    let store = fixture.load();
    assert_eq!(store.get_number("appearance.zoom"), Some(130));
    assert_eq!(store.get_number("appearance.trayIconStyle"), Some(2));
    assert_eq!(store.get_bool("playback.continueWhereYouLeftOff"), Some(false));
    assert_eq!(store.get_bool("integrations.companionServerEnabled"), Some(true));
    assert_eq!(store.get_string("shortcuts.playPause").as_deref(), Some("CmdOrCtrl+P"));
    assert_eq!(store.get("integrations.lastFMEnabled"), None);
    assert_eq!(store.get("lastfm"), None);

    // The next write removes the retired keys from disk and keeps every other setting.
    store.set("appearance.zoom", json!(140)).unwrap();
    let written: Value = serde_json::from_str(&fixture.read_file()).unwrap();
    assert_eq!(written["appearance"]["zoom"], json!(140));
    assert_eq!(written["appearance"]["trayIconStyle"], json!(2));
    assert_eq!(written["playback"]["continueWhereYouLeftOff"], json!(false));
    assert_eq!(written["integrations"]["companionServerEnabled"], json!(true));
    assert!(written["integrations"].get("lastFMEnabled").is_none());
    assert!(written.get("lastfm").is_none());
    assert_eq!(written["shortcuts"]["playPause"], json!("CmdOrCtrl+P"));
}

/// The in-memory store promises not to touch the disk. It used to write to one shared
/// temporary directory, where parallel writers renamed each other's temporary file away.
#[test]
fn in_memory_stores_write_nothing_and_do_not_collide() {
    let directory = std::env::temp_dir().join("vyro-memory-store");
    let _ = std::fs::remove_dir_all(&directory);
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                let store = ytm_store::SettingsStore::in_memory("2.1.0");
                for round in 0..200 {
                    store
                        .set(
                            "integrations.companionServerCORSWildcardEnabled",
                            serde_json::json!(round % 2 == 0),
                        )
                        .unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert!(!directory.exists());
}
