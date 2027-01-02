//! Copying settings from the old Electron desktop app (v1) into Vyro.
//!
//! The old app keeps its file in a sibling folder named `youtube-music-desktop-app`.
//! That file is only ever read: nothing here opens it for writing, and copying custom
//! CSS reads the old stylesheet without touching it. A marker named `.first-run` in our
//! own data folder records that the question has been settled, so it is never asked a
//! second time. The previous Rust build used the same marker, so a folder copied over
//! from it already carries the answer.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::Path;

use serde_json::{Value, json};

use crate::document::Document;
use crate::error::StoreError;
use crate::paths::StorePaths;

/// Largest old settings file we are willing to read.
const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;

/// Name of the custom stylesheet copied into our data folder.
const CUSTOM_CSS_NAME: &str = "custom_css.css";

/// Old key that switched custom CSS on.
const CUSTOM_CSS_FLAG: &str = "settings-custom-css-page";

/// Old setting names paired with their destination in our schema.
pub const SETTING_MAP: &[(&str, &str)] = &[
    ("settings-companion-server", "integrations.companionServerEnabled"),
    ("settings-continue-where-left-of", "playback.continueWhereYouLeftOff"),
    ("settings-decibel-volume", "playback.ratioVolume"),
    ("settings-discord-rich-presence", "integrations.discordPresenceEnabled"),
    ("settings-page-zoom", "appearance.zoom"),
    ("settings-keep-background", "general.hideToTrayOnClose"),
    ("settings-start-minimized", "general.startMinimized"),
    ("settings-start-on-boot", "general.startOnBoot"),
    ("settings-surround-sound", "playback.enableSpeakerFill"),
];

/// Old accelerator ids paired with their destination shortcut key.
pub const SHORTCUT_MAP: &[(&str, &str)] = &[
    ("media-play-pause", "shortcuts.playPause"),
    ("media-track-next", "shortcuts.next"),
    ("media-track-previous", "shortcuts.previous"),
    ("media-track-like", "shortcuts.thumbsUp"),
    ("media-track-dislike", "shortcuts.thumbsDown"),
    ("media-volume-up", "shortcuts.volumeUp"),
    ("media-volume-down", "shortcuts.volumeDown"),
];

/// Parsed settings of the old Electron app.
#[derive(Debug, Clone)]
pub struct V1Config {
    root: Value,
}

impl V1Config {
    /// Reads a JSON object from bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, StoreError> {
        let root: Value = serde_json::from_slice(bytes).map_err(|error| StoreError::Corrupt {
            path: "<old app settings>".into(),
            message: error.to_string(),
        })?;
        if !root.is_object() {
            return Err(StoreError::NotAnObject { path: "<old app settings>".into() });
        }
        Ok(Self { root })
    }

    /// Reads the old file at `path`. A missing file is not an error.
    ///
    /// The file is opened read-only and capped in size.
    pub fn load(path: &Path) -> Result<Option<Self>, StoreError> {
        match crate::document::read_limited(path, MAX_SOURCE_BYTES) {
            Ok(bytes) => Self::parse(&bytes).map(Some),
            Err(StoreError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// A raw value from the old file.
    pub fn raw(&self, key: &str) -> Option<&Value> {
        self.root.get(key)
    }

    /// Whether the old file asked for custom CSS.
    pub fn custom_css_enabled(&self) -> bool {
        self.root.get(CUSTOM_CSS_FLAG).and_then(Value::as_bool).unwrap_or(false)
    }

    fn accelerator_raw(&self, id: &str) -> Option<&Value> {
        self.root.get("settings-accelerators")?.get(id)
    }

    /// One usable accelerator string, or `None` when it is empty, null or disabled.
    pub fn shortcut(&self, id: &str) -> Option<String> {
        let value = self.accelerator_raw(id)?;
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Null => return None,
            other => other.to_string(),
        };
        if text.trim().is_empty() || text.eq_ignore_ascii_case("disabled") {
            return None;
        }
        Some(text)
    }
}

/// What a copy did, for the log and the result dialog.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportSummary {
    /// Settings keys written into our document.
    pub applied: Vec<String>,
    /// Old keys left out, with the reason.
    pub skipped: Vec<(String, String)>,
    /// Path of the copied stylesheet, when one was copied.
    pub css_copy: Option<String>,
}

/// The old-app settings import bound to one set of paths.
#[derive(Debug)]
pub struct V1Import {
    paths: StorePaths,
}

impl V1Import {
    /// Binds the import to our paths; the old folder is found next to ours.
    pub fn new(paths: StorePaths) -> Self {
        Self { paths }
    }

    /// Whether an old settings file exists and can be parsed.
    pub fn available(&self) -> bool {
        V1Config::load(&self.paths.v1_config_file()).ok().flatten().is_some()
    }

    /// Loads the old settings file, if there is one.
    pub fn load(&self) -> Result<Option<V1Config>, StoreError> {
        V1Config::load(&self.paths.v1_config_file())
    }

    /// Creates the marker and returns whether this is the first run.
    ///
    /// The marker lives in our own data folder and is never rewritten. An existing
    /// marker (including one copied from the build before the rename) means the
    /// question has already been dealt with.
    pub fn claim_first_run(&self) -> Result<bool, StoreError> {
        let marker = self.paths.v1_marker_file();
        if marker.exists() {
            return Ok(false);
        }
        if let Some(parent) = marker.parent() {
            fs::create_dir_all(parent).map_err(|error| StoreError::io(parent, error))?;
        }
        match OpenOptions::new().write(true).create_new(true).open(&marker) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(StoreError::io(&marker, error)),
        }
    }

    /// Old keys that the import would read, for the question dialog.
    pub fn preview(&self) -> Result<Vec<String>, StoreError> {
        let Some(config) = self.load()? else {
            return Ok(Vec::new());
        };
        let mut keys = Vec::new();
        for (old_key, _) in SETTING_MAP {
            if config.raw(old_key).is_some() {
                keys.push((*old_key).to_string());
            }
        }
        if config.custom_css_enabled() {
            keys.push(CUSTOM_CSS_FLAG.to_string());
        }
        for (old_id, _) in SHORTCUT_MAP {
            if config.shortcut(old_id).is_some() {
                keys.push(format!("settings-accelerators.{old_id}"));
            }
        }
        Ok(keys)
    }

    /// Copies `config` into `document` without writing our settings file yet.
    ///
    /// A value that fails validation is left out and reported; the other settings
    /// still arrive. The old settings file and old stylesheet are never written.
    pub fn apply(
        &self,
        document: &mut Document,
        config: &V1Config,
    ) -> Result<ImportSummary, StoreError> {
        let mut summary = ImportSummary::default();

        for (old_key, new_key) in SETTING_MAP {
            let Some(value) = config.raw(old_key).cloned() else { continue };
            match document.set(new_key, value) {
                Ok(()) => summary.applied.push((*new_key).to_string()),
                Err(error) => summary.skipped.push(((*old_key).to_string(), error.to_string())),
            }
        }

        for (old_id, new_key) in SHORTCUT_MAP {
            let Some(shortcut) = config.shortcut(old_id) else {
                if config.accelerator_raw(old_id).is_some() {
                    summary.skipped.push((
                        format!("settings-accelerators.{old_id}"),
                        "empty or switched off in the old app".into(),
                    ));
                }
                continue;
            };
            match document.set(new_key, json!(shortcut)) {
                Ok(()) => summary.applied.push((*new_key).to_string()),
                Err(error) => summary
                    .skipped
                    .push((format!("settings-accelerators.{old_id}"), error.to_string())),
            }
        }

        if config.custom_css_enabled() {
            let source = self.paths.v1_custom_css_file();
            if source.is_file() {
                let bytes = crate::document::read_limited(&source, MAX_SOURCE_BYTES)?;
                let target = self.paths.user_data().join(CUSTOM_CSS_NAME);
                crate::atomic::write_atomic(&target, &bytes)?;
                let path = target.to_string_lossy().to_string();
                let mut copied = true;
                for (key, value) in [
                    ("appearance.customCSSPath", json!(path)),
                    ("appearance.customCSSEnabled", json!(true)),
                ] {
                    match document.set(key, value) {
                        Ok(()) => summary.applied.push(key.to_string()),
                        Err(error) => {
                            copied = false;
                            summary.skipped.push((key.to_string(), error.to_string()));
                        }
                    }
                }
                if copied {
                    summary.css_copy = Some(path);
                }
            } else {
                summary.skipped.push((
                    CUSTOM_CSS_FLAG.to_string(),
                    "the old app has no custom CSS file".into(),
                ));
            }
        }

        Ok(summary)
    }
}

/// A made-up old settings object for tests.
pub fn sample_v1_config() -> Value {
    json!({
        "settings-companion-server": true,
        "settings-continue-where-left-of": false,
        "settings-custom-css-page": true,
        "settings-decibel-volume": true,
        "settings-discord-rich-presence": true,
        "settings-page-zoom": 125,
        "settings-keep-background": true,
        "settings-start-minimized": true,
        "settings-start-on-boot": true,
        "settings-surround-sound": true,
        "settings-accelerators": {
            "media-play-pause": "CmdOrCtrl+Alt+Space",
            "media-track-next": "CmdOrCtrl+Right",
            "media-track-previous": "disabled",
            "media-track-like": "CmdOrCtrl+L",
            "media-track-dislike": null,
            "media-volume-up": "CmdOrCtrl+Up",
            "media-volume-down": "CmdOrCtrl+Down"
        }
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    struct Fixture {
        root: PathBuf,
        paths: StorePaths,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("vyro-import-v1-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let ours = root.join("vyro");
            fs::create_dir_all(&ours).unwrap();
            fs::create_dir_all(root.join("youtube-music-desktop-app")).unwrap();
            Self { root, paths: StorePaths::from_user_data(ours) }
        }

        fn write_v1(&self, value: &Value) {
            let dir = self.paths.v1_dir();
            fs::create_dir_all(&dir).unwrap();
            fs::write(self.paths.v1_config_file(), serde_json::to_vec_pretty(value).unwrap())
                .unwrap();
        }

        fn write_v1_raw(&self, bytes: &[u8]) {
            let dir = self.paths.v1_dir();
            fs::create_dir_all(&dir).unwrap();
            fs::write(self.paths.v1_config_file(), bytes).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn every_mapped_setting_and_shortcut_is_copied() {
        let fixture = Fixture::new("mapping");
        fixture.write_v1(&sample_v1_config());
        let import = V1Import::new(fixture.paths.clone());
        assert!(import.available());

        let config = import.load().unwrap().unwrap();
        let mut document = Document::defaults("2.1.0");
        let summary = import.apply(&mut document, &config).unwrap();

        assert_eq!(document.get("integrations.companionServerEnabled"), Some(&json!(true)));
        assert_eq!(document.get("playback.continueWhereYouLeftOff"), Some(&json!(false)));
        assert_eq!(document.get("playback.ratioVolume"), Some(&json!(true)));
        assert_eq!(document.get("integrations.discordPresenceEnabled"), Some(&json!(true)));
        assert_eq!(document.get("appearance.zoom"), Some(&json!(125)));
        assert_eq!(document.get("general.hideToTrayOnClose"), Some(&json!(true)));
        assert_eq!(document.get("general.startMinimized"), Some(&json!(true)));
        assert_eq!(document.get("general.startOnBoot"), Some(&json!(true)));
        assert_eq!(document.get("playback.enableSpeakerFill"), Some(&json!(true)));
        assert_eq!(document.get("shortcuts.playPause"), Some(&json!("CmdOrCtrl+Alt+Space")));
        assert_eq!(document.get("shortcuts.next"), Some(&json!("CmdOrCtrl+Right")));
        assert_eq!(document.get("shortcuts.thumbsUp"), Some(&json!("CmdOrCtrl+L")));
        assert_eq!(document.get("shortcuts.volumeUp"), Some(&json!("CmdOrCtrl+Up")));
        assert_eq!(document.get("shortcuts.volumeDown"), Some(&json!("CmdOrCtrl+Down")));
        assert_eq!(document.get("shortcuts.previous"), Some(&json!("")));
        assert_eq!(document.get("shortcuts.thumbsDown"), Some(&json!("")));
        assert!(summary.skipped.iter().any(|(key, _)| key == CUSTOM_CSS_FLAG));
        assert_eq!(document.get("appearance.customCSSEnabled"), Some(&json!(false)));
    }

    #[test]
    fn custom_css_is_copied_without_touching_the_old_file() {
        let fixture = Fixture::new("css");
        fixture.write_v1(&sample_v1_config());
        let old_css = fixture.paths.v1_custom_css_file();
        fs::create_dir_all(old_css.parent().unwrap()).unwrap();
        fs::write(&old_css, "body { color: red; }").unwrap();

        let import = V1Import::new(fixture.paths.clone());
        let config = import.load().unwrap().unwrap();
        let mut document = Document::defaults("2.1.0");
        let summary = import.apply(&mut document, &config).unwrap();

        let copied = summary.css_copy.expect("stylesheet should be copied");
        assert_eq!(fs::read_to_string(&copied).unwrap(), "body { color: red; }");
        assert_eq!(document.get("appearance.customCSSPath"), Some(&json!(copied)));
        assert_eq!(document.get("appearance.customCSSEnabled"), Some(&json!(true)));
        assert_eq!(fs::read_to_string(&old_css).unwrap(), "body { color: red; }");
    }

    #[test]
    fn the_old_settings_file_is_never_modified() {
        let fixture = Fixture::new("readonly");
        fixture.write_v1(&sample_v1_config());
        let source = fixture.paths.v1_config_file();
        let before = fs::read(&source).unwrap();
        let modified_before = fs::metadata(&source).unwrap().modified().unwrap();

        let import = V1Import::new(fixture.paths.clone());
        let config = import.load().unwrap().unwrap();
        let mut document = Document::defaults("2.1.0");
        import.apply(&mut document, &config).unwrap();
        document.set("appearance.zoom", json!(150)).unwrap();
        crate::document::save_document(&fixture.paths.config_file(), &mut document).unwrap();

        assert_eq!(fs::read(&source).unwrap(), before);
        assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), modified_before);
    }

    #[test]
    fn an_invalid_value_is_skipped_and_the_rest_still_arrives() {
        let fixture = Fixture::new("invalid");
        fixture.write_v1(&json!({
            "settings-page-zoom": 1000,
            "settings-keep-background": true
        }));
        let import = V1Import::new(fixture.paths.clone());
        let config = import.load().unwrap().unwrap();
        let mut document = Document::defaults("2.1.0");
        let summary = import.apply(&mut document, &config).unwrap();
        assert_eq!(document.get("appearance.zoom"), Some(&json!(100)));
        assert_eq!(document.get("general.hideToTrayOnClose"), Some(&json!(true)));
        assert!(summary.skipped.iter().any(|(key, _)| key == "settings-page-zoom"));
    }

    #[test]
    fn retired_notification_setting_is_not_imported() {
        let fixture = Fixture::new("retired-notify");
        fixture.write_v1(&json!({
            "settings-show-notifications": true,
            "settings-keep-background": true
        }));
        let import = V1Import::new(fixture.paths.clone());
        assert!(import.preview().unwrap().iter().all(|key| key != "settings-show-notifications"));
        let config = import.load().unwrap().unwrap();
        let mut document = Document::defaults("2.1.0");
        let summary = import.apply(&mut document, &config).unwrap();
        assert_eq!(document.get("general.showNotificationOnSongChange"), None);
        assert_eq!(document.get("general.hideToTrayOnClose"), Some(&json!(true)));
        assert!(!summary.applied.iter().any(|key| key == "general.showNotificationOnSongChange"));
    }

    #[test]
    fn a_missing_file_gives_no_offer() {
        let fixture = Fixture::new("missing");
        let import = V1Import::new(fixture.paths.clone());
        assert!(!import.available());
        assert!(import.load().unwrap().is_none());
        assert!(import.preview().unwrap().is_empty());
    }

    #[test]
    fn a_corrupt_file_gives_no_offer() {
        let fixture = Fixture::new("corrupt");
        fixture.write_v1_raw(b"{ not json");
        let import = V1Import::new(fixture.paths.clone());
        assert!(!import.available());
        assert!(import.load().is_err());
    }

    #[test]
    fn the_marker_is_created_only_once() {
        let fixture = Fixture::new("firstrun");
        let import = V1Import::new(fixture.paths.clone());
        assert!(import.claim_first_run().unwrap());
        assert!(fixture.paths.v1_marker_file().exists());
        assert!(!import.claim_first_run().unwrap());
    }

    #[test]
    fn a_marker_from_the_renamed_copy_suppresses_the_offer() {
        let fixture = Fixture::new("renamed");
        fixture.write_v1(&sample_v1_config());
        fs::write(fixture.paths.v1_marker_file(), b"").unwrap();
        let import = V1Import::new(fixture.paths.clone());
        assert!(import.available());
        assert!(!import.claim_first_run().unwrap());
    }

    #[test]
    fn the_preview_lists_only_keys_that_are_present() {
        let fixture = Fixture::new("preview");
        fixture.write_v1(&json!({
            "settings-companion-server": true,
            "settings-accelerators": {
                "media-play-pause": "CmdOrCtrl+P",
                "media-track-next": "disabled"
            }
        }));
        let import = V1Import::new(fixture.paths.clone());
        assert_eq!(
            import.preview().unwrap(),
            vec!["settings-companion-server", "settings-accelerators.media-play-pause"]
        );
    }

    #[test]
    fn shortcuts_skip_disabled_empty_null_and_keep_other_values() {
        let config = V1Config::parse(
            json!({"settings-accelerators": {
                "a": "disabled", "b": "DISABLED", "c": "", "d": null, "e": 5, "f": "CmdOrCtrl+K"
            }})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(config.shortcut("a"), None);
        assert_eq!(config.shortcut("b"), None);
        assert_eq!(config.shortcut("c"), None);
        assert_eq!(config.shortcut("d"), None);
        assert_eq!(config.shortcut("e").as_deref(), Some("5"));
        assert_eq!(config.shortcut("f").as_deref(), Some("CmdOrCtrl+K"));
        assert_eq!(config.shortcut("missing"), None);
    }
}
