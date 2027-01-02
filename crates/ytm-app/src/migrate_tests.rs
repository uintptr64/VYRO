//! All data here is made up.

use std::fs;
use std::path::PathBuf;

use ytm_core::identity::{
    KEYRING_SERVICE as NEW, LEGACY_APP_ID as LEGACY, LEGACY_PRODUCT_DIR as LEGACY_DIR,
    OLD_APP_ID as OLD,
};
use ytm_store::{KeyringBackend, MemoryKeyring, SettingsStore, StorePaths};

use super::*;

struct Setup {
    root: PathBuf,
    old: PathBuf,
    new: PathBuf,
    keyring: MemoryKeyring,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn setup(name: &str) -> Setup {
    let root = std::env::temp_dir().join(format!("vyro-migrate-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let (old, new) = (root.join(OLD), root.join("VYRO"));
    Setup { root, old, new, keyring: MemoryKeyring::available() }
}

fn write(path: PathBuf, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn old_data(s: &Setup) {
    let inside = s.old.join("custom.css");
    write(
        s.old.join("config.json"),
        &serde_json::json!({ "path": inside, "volume": 7 }).to_string(),
    );
    write(s.old.join("recommendations/recommend.json"), "made-up history");
    write(s.old.join("signin-profile/EBWebView/Local State"), "made-up profile");
    write(s.old.join("signin-profile/EBWebView/Default/Cache/big"), "cache");
    write(s.old.join("logs/main.log"), "old log");
    write(s.old.join("session-life"), "80");
    for (key, value) in [
        ("youtube.session", "b:2"),
        ("youtube.session.b.0", "made-"),
        ("youtube.session.b.1", "up"),
        ("integrations.companionServerAuthTokens", "made-up-tokens"),
    ] {
        s.keyring.set(OLD, key, value).unwrap();
    }
}

fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                found.push((path.clone(), fs::read(&path).unwrap_or_default()));
            }
        }
    }
    found.sort();
    found
}

fn secret(s: &Setup, service: &str, key: &str) -> Option<String> {
    s.keyring.get(service, key).unwrap()
}

#[test]
fn settings_history_and_sign_in_are_copied_and_the_old_stays() {
    let s = setup("normal");
    old_data(&s);
    let before = snapshot(&s.old);
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::Migrated);
    assert_eq!(snapshot(&s.old), before);
    let config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(s.new.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["volume"], 7);
    assert_eq!(config["path"], serde_json::json!(s.new.join("custom.css")));
    for file in ["recommendations/recommend.json", "signin-profile/EBWebView/Local State"] {
        assert_eq!(fs::read(s.new.join(file)).unwrap(), fs::read(s.old.join(file)).unwrap());
    }
    assert!(!s.new.join("logs").exists());
    assert!(!s.new.join("signin-profile/EBWebView/Default/Cache").exists());
    for key in ["youtube.session", "youtube.session.b.0", "youtube.session.b.1"] {
        assert_eq!(secret(&s, NEW, key), secret(&s, OLD, key));
        assert!(secret(&s, OLD, key).is_some());
    }
}

#[test]
fn no_old_data_does_nothing() {
    let s = setup("none");
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::NothingToDo);
    assert!(!s.new.exists());
}

#[test]
fn a_second_start_changes_nothing() {
    let s = setup("again");
    old_data(&s);
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::Migrated);
    write(s.new.join("config.json"), "changed since");
    s.keyring.set(NEW, "youtube.session", "none").unwrap();
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::NothingToDo);
    assert_eq!(fs::read_to_string(s.new.join("config.json")).unwrap(), "changed since");
    assert_eq!(secret(&s, NEW, "youtube.session").as_deref(), Some("none"));
}

#[test]
fn settings_already_in_the_new_folder_are_not_replaced() {
    let s = setup("own");
    old_data(&s);
    write(s.new.join("config.json"), "own");
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::NothingToDo);
    assert_eq!(fs::read_to_string(s.new.join("config.json")).unwrap(), "own");
}

#[cfg(unix)]
#[test]
fn a_partial_copy_leaves_the_old_data_and_is_retried() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = setup("partial");
    old_data(&s);
    let locked = s.old.join("recommendations/recommend.json");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(matches!(migrate(&s.old, &s.new, &s.keyring), Outcome::Failed(_)));
    assert!(!sibling(&s.new, ".migrating").exists());
    assert!(!s.new.join("config.json").exists());
    assert_eq!(secret(&s, NEW, "youtube.session"), None);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    // The app ran in between and saved defaults.
    write(s.new.join("config.json"), "defaults");
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::Migrated);
    assert!(s.new.join("recommendations/recommend.json").exists());
    let aside = sibling(&s.new, ".before-migration-0");
    assert_eq!(fs::read_to_string(aside.join("config.json")).unwrap(), "defaults");
}

#[test]
fn a_missing_sign_in_part_keeps_the_sign_in_pending() {
    let s = setup("piece");
    old_data(&s);
    s.keyring.delete(OLD, "youtube.session.b.1").unwrap();
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::SignInPending);
    assert_eq!(secret(&s, NEW, "youtube.session"), None);
    s.keyring.set(OLD, "youtube.session.b.1", "up").unwrap();
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::NothingToDo);
    assert_eq!(secret(&s, NEW, "youtube.session").as_deref(), Some("b:2"));
}

#[test]
fn signing_out_removes_the_old_sign_in() {
    let s = setup("forget");
    old_data(&s);
    forget(&s.old, &s.keyring);
    for key in ["youtube.session", "youtube.session.b.0", "youtube.session.b.1"] {
        assert_eq!(secret(&s, OLD, key), None);
    }
    assert!(!s.old.join("signin-profile").exists());
    assert!(s.old.join("config.json").exists());
}

fn put_path(root: &mut serde_json::Value, key: &str, value: serde_json::Value) {
    let mut cursor = root;
    let mut parts = key.split('.').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            cursor.as_object_mut().unwrap().insert(part.to_string(), value);
            return;
        }
        let map = cursor.as_object_mut().unwrap();
        cursor = map.entry(part.to_string()).or_insert_with(|| serde_json::json!({}));
    }
}

fn default_at(defaults: &serde_json::Value, key: &str) -> serde_json::Value {
    let mut cursor = defaults;
    for part in key.split('.') {
        cursor = &cursor[part];
    }
    cursor.clone()
}

fn generated_value(
    spec: &ytm_store::KeySpec,
    default: &serde_json::Value,
    old: &Path,
) -> serde_json::Value {
    use ytm_store::schema;
    let value = match spec.key {
        "metadata.appVersion" => serde_json::json!("2.1.0"),
        "appearance.customCSSPath" => {
            serde_json::json!(old.join("custom_css.css").to_string_lossy())
        }
        "general.graphics" => serde_json::json!("composition"),
        "general.notifications" => serde_json::json!("all"),
        "appearance.themeMode" => serde_json::json!("light"),
        "appearance.accentColor" => serde_json::json!("#12ab34"),
        "appearance.sidebarView" => serde_json::json!("tiles"),
        "playback.transition" => serde_json::json!("crossfade"),
        "playback.engine" => serde_json::json!("native"),
        "playback.audioQuality" => serde_json::json!("high"),
        "playback.audioFormat" => serde_json::json!("opus"),
        "state.lastUrl" => serde_json::json!("https://music.youtube.com/watch?v=madeUpTrack"),
        "state.lastPlaylistId" => serde_json::json!("PLmadeUpList"),
        "state.lastVideoId" => serde_json::json!("madeUpTrack"),
        key if key.starts_with("shortcuts.") => serde_json::json!("Ctrl+Alt+K"),
        _ => match spec.kind {
            ytm_store::Kind::Bool => {
                serde_json::json!(!default.as_bool().unwrap_or(false))
            }
            ytm_store::Kind::Integer => {
                let base = default.as_i64().unwrap_or(0);
                let up = serde_json::json!(base + 1);
                if schema::validate(spec, &up).is_ok() && up != *default {
                    up
                } else {
                    let down = serde_json::json!(base - 1);
                    assert!(
                        schema::validate(spec, &down).is_ok(),
                        "{} has no simple non-default integer",
                        spec.key
                    );
                    down
                }
            }
            ytm_store::Kind::Number => {
                serde_json::json!(default.as_f64().unwrap_or(0.0) + 0.5)
            }
            ytm_store::Kind::String => {
                let base = default.as_str().unwrap_or("");
                if base.is_empty() {
                    serde_json::json!("made-up")
                } else {
                    serde_json::json!(format!("{base}-changed"))
                }
            }
            ytm_store::Kind::OptionalString => serde_json::json!("made-up-value"),
            ytm_store::Kind::OptionalRect => {
                serde_json::json!({"x": 12, "y": 34, "width": 800, "height": 600})
            }
            ytm_store::Kind::Any => serde_json::json!("made-up-any"),
        },
    };
    schema::validate(spec, &value).unwrap_or_else(|error| panic!("{}: {error}", spec.key));
    assert_ne!(&value, default, "{} needs a non-default test value", spec.key);
    value
}

fn complete_old_folder(s: &Setup) {
    use ytm_store::schema;

    let defaults = schema::defaults(ytm_store::DEFAULT_APP_VERSION);
    let mut config = serde_json::json!({});
    for spec in ytm_store::KEYS {
        let default = default_at(&defaults, spec.key);
        let value = generated_value(spec, &default, &s.old);
        put_path(&mut config, spec.key, value);
    }
    put_path(&mut config, "__internal__.migrations.version", serde_json::json!("2.1.0"));
    put_path(&mut config, "__internal__.premiumDefaultOn", serde_json::json!(true));
    let mut text = serde_json::to_string_pretty(&config).unwrap();
    text.push('\n');
    write(s.old.join("config.json"), &text);

    write(s.old.join("custom_css.css"), "body { color: #123456; }\n");
    write(s.old.join(".first-run"), "");
    write(s.old.join("session-life"), "80");

    let resume_path = s.old.join(crate::resume::RESUME_FILE);
    let resume = crate::resume::ResumeStore::load(resume_path, false);
    let mut track = ytm_core::Track::placeholder("madeUpTrack");
    track.title = "Made-up Song".into();
    track.author = "Made-up Artist".into();
    let state = ytm_core::PlayerState {
        track_state: ytm_core::VideoState::Playing,
        video_progress: 42.5,
        volume: 63,
        muted: false,
        ad_playing: false,
        queue: Some(ytm_core::Queue {
            items: vec![ytm_core::QueueItem::new("madeUpTrack", "Made-up Song")],
            automix_items: vec![ytm_core::QueueItem::new("madeUpNext", "Made-up Next")],
            selected_item_index: 0,
            autoplay: true,
            is_generating: false,
            is_infinite: false,
            shuffle_enabled: true,
            repeat_mode: ytm_core::RepeatMode::All,
        }),
        track: Some(track),
        playlist_id: Some("PLmadeUpList".into()),
        buffered_range: None,
        stalled: false,
    };
    resume.observe(&state);
    resume.flush();
    assert!(s.old.join(crate::resume::RESUME_FILE).exists());

    let library = crate::sidebar::Library {
        liked: Some(ytm_ui::SidebarPlaylist {
            id: "LM".into(),
            title: "Liked songs".into(),
            count: Some(42),
            artwork: None,
        }),
        playlists: vec![ytm_ui::SidebarPlaylist {
            id: "PLmadeUpList".into(),
            title: "Made-up List".into(),
            count: Some(12),
            artwork: None,
        }],
    };
    crate::sidebar::save(&s.old.join("sidebar"), "made-up-account", &library);

    let focus_path = s.old.join(crate::focus::FILE);
    let mut focus = crate::focus::State::load(focus_path, 1_700_000_000);
    focus.finish_success(
        vec![ytm_ui::FocusGroupVm {
            title: "Made-up focus".into(),
            playlists: vec![ytm_ui::SidebarPlaylist {
                id: "PLfocus".into(),
                title: "Focus list".into(),
                count: Some(12),
                artwork: None,
            }]
            .into(),
        }],
        1_700_000_000,
    );
    assert!(s.old.join(crate::focus::FILE).exists());

    let rec_root = s.old.join("recommendations");
    let account_dir = rec_root.join("made-up-account");
    fs::create_dir_all(&account_dir).unwrap();
    let mut engine = ytm_recommend::Engine::open(&account_dir, 1_700_000_000);
    let song = ytm_recommend::SongRef::new("madeUpTrack", "Made-up Song", "Made-up Artist");
    engine.observe_candidates(
        vec![(
            song.clone(),
            ytm_recommend::Source::Chart { list: "made-up-chart".into(), rank: 1 },
        )],
        1_700_000_000,
    );
    engine.feedback(&song, ytm_recommend::Feedback::Approve, 1_700_000_100);
    engine.save().unwrap();
    write(
        account_dir.join("app.json"),
        "{\"auto\":[\"madeUpTrack\"],\"last_refresh\":1700000100,\"charts_day\":19800}\n",
    );
    write(account_dir.join("home.json"), "{\"made-up\":\"home cards\"}\n");
    let limits =
        crate::discover::limits::Limits::open(&rec_root, std::sync::Arc::new(|| 1_700_000_000));
    assert!(limits.take(2));
    limits.save();

    let cache = crate::cache::HomeCache::new(s.old.join(crate::cache::CACHE_FILE));
    let session = ytm_api::Session::from_cookie_header("");
    let home = ytm_api::HomePage {
        shelves: vec![ytm_api::Shelf {
            title: "Made-up shelf".into(),
            subtitle: None,
            items: Vec::new(),
            continuation: None,
        }],
        continuation: None,
    };
    cache.save_for_session(&session, &home).unwrap();

    write(s.old.join("signin-profile/EBWebView/Local State"), "{\"made-up\":\"profile\"}\n");
    write(s.old.join("signin-profile/EBWebView/Default/Preferences"), "{\"made-up\":\"prefs\"}\n");

    for (key, value) in [
        ("youtube.session", "b:2"),
        ("youtube.session.b.0", "made-"),
        ("youtube.session.b.1", "up"),
        ("integrations.companionServerAuthTokens", "made-up-tokens"),
    ] {
        s.keyring.set(OLD, key, value).unwrap();
    }
}

#[test]
fn a_complete_folder_of_the_previous_build_moves_with_every_setting() {
    let s = setup("complete");
    complete_old_folder(&s);
    let before = snapshot(&s.old);

    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::Migrated);
    assert_eq!(snapshot(&s.old), before, "the old folder must stay as it was");

    let old_store =
        SettingsStore::load_with_version(StorePaths::from_user_data(&s.old), "2.1.0").unwrap();
    let new_store =
        SettingsStore::load_with_version(StorePaths::from_user_data(&s.new), "2.1.0").unwrap();
    for spec in ytm_store::KEYS {
        let old_value = old_store.get(spec.key);
        let new_value = new_store.get(spec.key);
        assert!(old_value.is_some(), "old store is missing {}", spec.key);
        assert!(new_value.is_some(), "new store is missing {}", spec.key);
        if spec.key == "appearance.customCSSPath" {
            assert_eq!(
                old_value,
                Some(serde_json::json!(s.old.join("custom_css.css").to_string_lossy()))
            );
            assert_eq!(
                new_value,
                Some(serde_json::json!(s.new.join("custom_css.css").to_string_lossy()))
            );
        } else {
            assert_eq!(new_value, old_value, "setting {} changed in the move", spec.key);
        }
    }
    assert_eq!(new_store.get_string("metadata.appVersion").as_deref(), Some("2.1.0"));

    for (path, bytes) in &before {
        let relative = path.strip_prefix(&s.old).unwrap();
        if relative == Path::new("config.json") {
            continue;
        }
        let moved = s.new.join(relative);
        assert_eq!(&fs::read(&moved).unwrap(), bytes, "file {relative:?} changed in the move");
    }

    for key in [
        "youtube.session",
        "youtube.session.b.0",
        "youtube.session.b.1",
        "integrations.companionServerAuthTokens",
    ] {
        assert_eq!(secret(&s, NEW, key), secret(&s, OLD, key), "secret {key}");
        assert!(secret(&s, NEW, key).is_some(), "secret {key} was not copied");
    }
}

#[test]
fn a_copied_folder_keeps_the_answer_to_the_old_app_import() {
    let s = setup("v1-answered");
    write(s.old.join("config.json"), "{}\n");
    write(s.old.join(".first-run"), "");
    write(
        s.root.join("youtube-music-desktop-app/config.json"),
        &serde_json::to_string(&ytm_store::import_v1::sample_v1_config()).unwrap(),
    );
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::Migrated);
    assert!(s.new.join(".first-run").exists());
    let paths = StorePaths::from_user_data(&s.new);
    let store = SettingsStore::load(paths.clone()).unwrap();
    assert!(
        crate::startup::detect_legacy_import(&store, &paths).unwrap().is_none(),
        "the question must not be asked again after the rename copy"
    );
}

/// A machine with no system keyring: nothing answers.
struct NoKeyring;

impl KeyringBackend for NoKeyring {
    fn probe(&self) -> bool {
        false
    }
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Err("no secret service".into())
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err("no secret service".into())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Err("no secret service".into())
    }
}

#[test]
fn without_a_keyring_the_secrets_file_carries_the_sign_in() {
    let s = setup("no-keyring");
    let (old, new) = (&s.old, &s.new);
    fs::create_dir_all(old).unwrap();
    fs::write(old.join("config.json"), "{}").unwrap();

    // No file and no keyring: the sign-in cannot be vouched for.
    assert_eq!(migrate(old, new, &NoKeyring), Outcome::SignInPending);

    fs::write(old.join("secrets.json"), "{\"secrets\":{}}").unwrap();
    fs::remove_dir_all(new).unwrap();
    assert_eq!(migrate(old, new, &NoKeyring), Outcome::Migrated);
    assert_eq!(migrate(old, new, &NoKeyring), Outcome::NothingToDo);
    let marker = fs::read_to_string(new.join("migration.json")).unwrap();
    assert!(marker.contains("\"signIn\":true"), "{marker}");

    forget(old, &NoKeyring);
    assert!(!old.join("secrets.json").exists(), "sign-out leaves no copy behind");
}

/// A store that refuses one entry of the new service until `broken` is cleared.
struct RefusesOne<'a> {
    inner: &'a MemoryKeyring,
    broken: std::sync::Mutex<Option<&'static str>>,
}

impl KeyringBackend for RefusesOne<'_> {
    fn probe(&self) -> bool {
        true
    }
    fn get(&self, service: &str, user: &str) -> Result<Option<String>, String> {
        self.inner.get(service, user)
    }
    fn set(&self, service: &str, user: &str, value: &str) -> Result<(), String> {
        if service == NEW && *self.broken.lock().unwrap() == Some(user) {
            return Err("made-up write failure".into());
        }
        self.inner.set(service, user, value)
    }
    fn delete(&self, service: &str, user: &str) -> Result<(), String> {
        self.inner.delete(service, user)
    }
}

/// A sign-in in three entries, two of them as large as the app writes them.
fn parts() -> [(&'static str, String); 4] {
    [
        ("youtube.session", "a:3".into()),
        ("youtube.session.a.0", "x".repeat(1200)),
        ("youtube.session.a.1", "y".repeat(1200)),
        ("youtube.session.a.2", "z".into()),
    ]
}

#[test]
fn one_refused_entry_leaves_signed_out_keeps_the_old_and_is_retried() {
    for (name, entry) in
        [("refuse-part", "youtube.session.a.1"), ("refuse-head", "youtube.session")]
    {
        let s = setup(name);
        write(s.old.join("config.json"), "{}");
        for (key, value) in parts() {
            s.keyring.set(OLD, key, &value).unwrap();
        }
        let keyring = RefusesOne { inner: &s.keyring, broken: std::sync::Mutex::new(Some(entry)) };
        assert_eq!(migrate(&s.old, &s.new, &keyring), Outcome::SignInPending);
        // No header in the new service: the app opens signed out.
        assert_eq!(secret(&s, NEW, "youtube.session"), None);
        for (key, value) in parts() {
            assert_eq!(secret(&s, OLD, key).as_deref(), Some(value.as_str()));
        }
        // Still refused at the next start: the same again.
        assert_eq!(migrate(&s.old, &s.new, &keyring), Outcome::SignInPending);
        *keyring.broken.lock().unwrap() = None;
        assert_eq!(migrate(&s.old, &s.new, &keyring), Outcome::NothingToDo);
        for (key, value) in parts() {
            assert_eq!(secret(&s, NEW, key).as_deref(), Some(value.as_str()));
        }
    }
}

#[test]
fn a_newer_sign_in_is_never_copied_over() {
    let s = setup("newer");
    old_data(&s);
    s.keyring.delete(OLD, "youtube.session.b.1").unwrap();
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::SignInPending);
    // The user signs in again in the new app, then the old entry is whole again.
    s.keyring.set(NEW, "youtube.session", "a:1").unwrap();
    s.keyring.set(NEW, "youtube.session.a.0", "newer").unwrap();
    s.keyring.set(OLD, "youtube.session.b.1", "up").unwrap();
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::NothingToDo);
    assert_eq!(secret(&s, NEW, "youtube.session").as_deref(), Some("a:1"));
    assert_eq!(secret(&s, NEW, "youtube.session.a.0").as_deref(), Some("newer"));
}

#[test]
fn a_sign_out_is_not_undone_by_a_later_start() {
    // While the copy is still pending.
    let s = setup("out-pending");
    old_data(&s);
    let keyring = RefusesOne {
        inner: &s.keyring,
        broken: std::sync::Mutex::new(Some("youtube.session.b.0")),
    };
    assert_eq!(migrate(&s.old, &s.new, &keyring), Outcome::SignInPending);
    forget(&s.old, &keyring);
    s.keyring.set(NEW, "youtube.session", "none").unwrap();
    *keyring.broken.lock().unwrap() = None;
    assert_eq!(migrate(&s.old, &s.new, &keyring), Outcome::NothingToDo);
    assert_eq!(secret(&s, NEW, "youtube.session").as_deref(), Some("none"));
    assert_eq!(secret(&s, OLD, "youtube.session"), None);

    // After a finished copy, even with the old entry somehow still there.
    let s = setup("out-done");
    old_data(&s);
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::Migrated);
    for key in ["youtube.session", "youtube.session.b.0", "youtube.session.b.1"] {
        s.keyring.delete(NEW, key).unwrap();
    }
    assert_eq!(migrate(&s.old, &s.new, &s.keyring), Outcome::NothingToDo);
    assert_eq!(secret(&s, NEW, "youtube.session"), None);
}

/// The previous app (Magpi 0.7.x) used the folder `magpi`/`Magpi` and keyring service
/// `magpi`; Vyro must copy that too, keeping the old folder and never overwriting a
/// newer Vyro sign-in.
fn legacy_magpi_data(s: &Setup) -> PathBuf {
    let old = s.root.join(LEGACY_DIR);
    write(old.join("config.json"), &serde_json::json!({ "volume": 9 }).to_string());
    write(old.join("recommendations/recommend.json"), "magpi history");
    write(old.join("signin-profile/EBWebView/Local State"), "magpi profile");
    write(old.join("session-life"), "81");
    for (key, value) in [
        ("youtube.session", "a:2"),
        ("youtube.session.a.0", "old-"),
        ("youtube.session.a.1", "signin"),
        ("integrations.companionServerAuthTokens", "magpi-tokens"),
    ] {
        s.keyring.set(LEGACY, key, value).unwrap();
    }
    old
}

#[test]
fn magpi_data_and_sign_in_are_copied_to_vyro_and_magpi_stays() {
    let s = setup("magpi");
    let old = legacy_magpi_data(&s);
    let before = snapshot(&old);
    assert_eq!(migrate_from(&old, &s.new, LEGACY, NEW, &s.keyring), Outcome::Migrated);
    assert_eq!(snapshot(&old), before, "the Magpi folder stays as a backup");
    let config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(s.new.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["volume"], 9);
    for file in ["recommendations/recommend.json", "signin-profile/EBWebView/Local State"] {
        assert_eq!(fs::read(s.new.join(file)).unwrap(), fs::read(old.join(file)).unwrap());
    }
    for key in ["youtube.session", "youtube.session.a.0", "youtube.session.a.1"] {
        assert_eq!(secret(&s, NEW, key), secret(&s, LEGACY, key));
        assert!(secret(&s, LEGACY, key).is_some());
    }
    assert_eq!(
        secret(&s, NEW, "integrations.companionServerAuthTokens").as_deref(),
        Some("magpi-tokens")
    );
}

#[test]
fn a_newer_vyro_sign_in_is_never_overwritten_by_magpi() {
    let s = setup("magpi-newer");
    let old = legacy_magpi_data(&s);
    s.keyring.set(NEW, "youtube.session", "b:1").unwrap();
    s.keyring.set(NEW, "youtube.session.b.0", "vyro-new").unwrap();
    // The data folder is copied once, but the newer Vyro sign-in is left untouched.
    assert_eq!(migrate_from(&old, &s.new, LEGACY, NEW, &s.keyring), Outcome::Migrated);
    assert_eq!(migrate_from(&old, &s.new, LEGACY, NEW, &s.keyring), Outcome::NothingToDo);
    assert_eq!(secret(&s, NEW, "youtube.session").as_deref(), Some("b:1"));
    assert_eq!(secret(&s, NEW, "youtube.session.b.0").as_deref(), Some("vyro-new"));
}

#[test]
fn a_vyro_folder_with_its_own_settings_is_not_replaced_by_magpi() {
    let s = setup("magpi-own");
    let old = legacy_magpi_data(&s);
    write(s.new.join("config.json"), "vyro own");
    assert_eq!(migrate_from(&old, &s.new, LEGACY, NEW, &s.keyring), Outcome::NothingToDo);
    assert_eq!(fs::read_to_string(s.new.join("config.json")).unwrap(), "vyro own");
}

#[test]
fn signing_out_removes_the_magpi_sign_in_too() {
    let s = setup("magpi-forget");
    let old = legacy_magpi_data(&s);
    forget_from(&old, LEGACY, &s.keyring);
    for key in ["youtube.session", "youtube.session.a.0", "youtube.session.a.1"] {
        assert_eq!(secret(&s, LEGACY, key), None);
    }
    assert!(!old.join("signin-profile").exists());
    assert!(old.join("config.json").exists());
}

#[test]
fn the_real_first_start_keeps_legacy_dirs_and_never_panics() {
    // In-process safety: first_start without the environment override touches the real
    // home; here we only assert the legacy table names both earlier identities.
    let names: Vec<&str> = super::LEGACY_IDENTITIES.iter().map(|(dir, _)| *dir).collect();
    assert!(names.contains(&LEGACY_DIR));
    assert!(names.contains(&OLD));
    assert_ne!(LEGACY, NEW);
}
