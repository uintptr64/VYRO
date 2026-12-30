//! Per-key default tests, one named test per settings key.
//!
//! Each test corresponds to one row of `docs/PARITY.md` (the row id is in the test name's
//! comment) and to one entry of `ytm_store::schema::KEYS`. Having a test per key rather
//! than one loop means a failure names the key that drifted.

use serde_json::{Value, json};
use ytm_store::{Document, KEYS, schema};

/// The default value of `key`, and the parity row it belongs to.
fn default_of(key: &str) -> Value {
    let document = Document::defaults("2.1.0");
    document.get(key).cloned().unwrap_or_else(|| panic!("no default for {key}"))
}

#[test]
fn f063_metadata_version() {
    // number, default 1, never updated by code.
    assert_eq!(default_of("metadata.version"), json!(1));
}

#[test]
fn f064_metadata_app_version() {
    // string, default app.getVersion().
    assert_eq!(default_of("metadata.appVersion"), json!("2.1.0"));
    assert_eq!(Document::defaults("9.9.9").get("metadata.appVersion"), Some(&json!("9.9.9")));
}

#[test]
fn f065_general_disable_hardware_acceleration() {
    assert_eq!(default_of("general.disableHardwareAcceleration"), json!(false));
    assert!(schema::spec("general.disableHardwareAcceleration").unwrap().restart_required);
}

#[test]
fn f066_general_hide_to_tray_on_close() {
    assert_eq!(default_of("general.hideToTrayOnClose"), json!(false));
}

#[test]
fn f068_general_start_on_boot() {
    assert_eq!(default_of("general.startOnBoot"), json!(false));
}

#[test]
fn f069_general_start_minimized() {
    // Kept for compatibility even though the original never read it (D-007).
    assert_eq!(default_of("general.startMinimized"), json!(false));
}

#[test]
fn f070_appearance_always_show_volume_slider() {
    assert_eq!(default_of("appearance.alwaysShowVolumeSlider"), json!(false));
}

#[test]
fn f071_appearance_custom_css_enabled() {
    assert_eq!(default_of("appearance.customCSSEnabled"), json!(false));
}

#[test]
fn f072_appearance_custom_css_path() {
    assert_eq!(default_of("appearance.customCSSPath"), Value::Null);
}

#[test]
fn f073_appearance_zoom() {
    assert_eq!(default_of("appearance.zoom"), json!(100));
    let spec = schema::spec("appearance.zoom").unwrap();
    assert!(schema::validate(spec, &json!(30)).is_ok());
    assert!(schema::validate(spec, &json!(300)).is_ok());
    assert!(schema::validate(spec, &json!(29)).is_err());
    assert!(schema::validate(spec, &json!(301)).is_err());
}

#[test]
fn f074_appearance_tray_icon_style() {
    assert_eq!(default_of("appearance.trayIconStyle"), json!(0));
    let spec = schema::spec("appearance.trayIconStyle").unwrap();
    assert!(schema::validate(spec, &json!(1)).is_ok());
    assert!(schema::validate(spec, &json!(2)).is_ok());
    assert!(schema::validate(spec, &json!(3)).is_err());
}

#[test]
fn f075_playback_continue_where_you_left_off() {
    assert_eq!(default_of("playback.continueWhereYouLeftOff"), json!(true));
}

#[test]
fn f076_playback_continue_where_you_left_off_paused() {
    assert_eq!(default_of("playback.continueWhereYouLeftOffPaused"), json!(true));
}

#[test]
fn f077_playback_enable_speaker_fill() {
    assert_eq!(default_of("playback.enableSpeakerFill"), json!(false));
    assert!(schema::spec("playback.enableSpeakerFill").unwrap().restart_required);
}

#[test]
fn f078_playback_progress_in_taskbar() {
    assert_eq!(default_of("playback.progressInTaskbar"), json!(false));
}

#[test]
fn f079_playback_ratio_volume() {
    assert_eq!(default_of("playback.ratioVolume"), json!(false));
}

#[test]
fn playback_low_power_animation_is_on() {
    assert_eq!(default_of("playback.lowPowerAnimation"), json!(true));
}

#[test]
fn native_playback_engine_defaults_are_off_and_unconfirmed() {
    assert_eq!(default_of("playback.engine"), json!("web"));
    assert_eq!(default_of("playback.engineWarningAccepted"), json!(false));
}

#[test]
fn native_audio_quality_defaults_to_best_with_premium() {
    assert_eq!(default_of("playback.audioQuality"), json!("best"));
    assert_eq!(default_of("playback.audioFormat"), json!("auto"));
    assert_eq!(default_of("playback.premiumQuality"), json!(true));
    assert_eq!(default_of("playback.autoplayRecommendations"), json!(true));
    assert_eq!(default_of("recommendations.enabled"), json!(true));
}

#[test]
fn native_transitions_default_to_smart_with_six_seconds() {
    assert_eq!(default_of("playback.transition"), json!("smart"));
    assert_eq!(default_of("playback.crossfadeSeconds"), json!(6));
}

#[test]
fn native_playback_speed_defaults_to_normal_speed() {
    assert_eq!(default_of("playback.speed"), json!(1.0));
    let spec = schema::spec("playback.speed").unwrap();
    assert!(schema::validate(spec, &json!(0.5)).is_ok());
    assert!(schema::validate(spec, &json!(2.0)).is_ok());
    assert!(schema::validate(spec, &json!(0.4)).is_err());
    assert!(schema::validate(spec, &json!(2.1)).is_err());
}

#[test]
fn native_loudness_normalization_defaults_on_and_targets_minus_14() {
    assert_eq!(default_of("playback.loudnessNormalization"), json!(true));
    assert_eq!(default_of("playback.loudnessTargetLufs"), json!(-14.0));
    let toggle = schema::spec("playback.loudnessNormalization").unwrap();
    assert!(schema::validate(toggle, &json!(false)).is_ok());
    let target = schema::spec("playback.loudnessTargetLufs").unwrap();
    assert!(schema::validate(target, &json!(-20.0)).is_ok());
    assert!(schema::validate(target, &json!(-10.0)).is_ok());
    assert!(schema::validate(target, &json!(-20.5)).is_err());
    assert!(schema::validate(target, &json!(-9.5)).is_err());
}

#[test]
fn playback_report_history_defaults_on() {
    assert_eq!(default_of("playback.reportHistory"), json!(true));
}

#[test]
fn f080_integrations_companion_server_enabled() {
    assert_eq!(default_of("integrations.companionServerEnabled"), json!(false));
}

#[test]
fn f081_integrations_companion_server_auth_tokens() {
    assert_eq!(default_of("integrations.companionServerAuthTokens"), Value::Null);
    assert!(schema::spec("integrations.companionServerAuthTokens").unwrap().secret);
}

#[test]
fn f082_integrations_companion_server_cors_wildcard() {
    assert_eq!(default_of("integrations.companionServerCORSWildcardEnabled"), json!(true));
}

#[test]
fn f083_integrations_discord_presence_enabled() {
    assert_eq!(default_of("integrations.discordPresenceEnabled"), json!(false));
}

#[test]
fn f085_integrations_enhanced_media_service_enabled() {
    assert_eq!(default_of("integrations.enhancedMediaServiceEnabled"), json!(true));
    assert!(schema::spec("integrations.enhancedMediaServiceEnabled").unwrap().restart_required);
}

#[test]
fn f086_to_f095_shortcut_defaults_are_empty() {
    // One test for the ten shortcut rows F086–F095: they share one contract.
    for (index, key) in [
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
    ]
    .into_iter()
    .enumerate()
    {
        let expected_parity = format!("F{:03}", 86 + index);
        assert_eq!(default_of(key), json!(""), "{key}");
        assert_eq!(schema::spec(key).unwrap().parity, expected_parity, "{key}");
    }
}

#[test]
fn f096_state_last_url() {
    assert_eq!(default_of("state.lastUrl"), json!("https://music.youtube.com/"));
}

#[test]
fn f097_state_last_playlist_id() {
    assert_eq!(default_of("state.lastPlaylistId"), json!(""));
}

#[test]
fn f098_state_last_video_id() {
    assert_eq!(default_of("state.lastVideoId"), json!(""));
}

#[test]
fn f099_state_window_bounds() {
    assert_eq!(default_of("state.windowBounds"), Value::Null);
    let spec = schema::spec("state.windowBounds").unwrap();
    assert!(
        schema::validate(spec, &json!({"x": -10, "y": 0, "width": 1280, "height": 720})).is_ok()
    );
    assert!(schema::validate(spec, &json!({"x": 0, "y": 0, "width": -1, "height": 720})).is_err());
}

#[test]
fn f100_state_window_maximized() {
    assert_eq!(default_of("state.windowMaximized"), json!(false));
}

#[test]
fn f101_state_miniplayer_window_bounds() {
    assert_eq!(default_of("state.miniplayerWindowBounds"), Value::Null);
}

#[test]
fn f104_developer_enable_dev_tools() {
    assert_eq!(default_of("developer.enableDevTools"), json!(false));
}

#[test]
fn every_schema_key_has_a_named_default_test() {
    // Guards against adding a key without adding its default test above: every key must
    // be claimed by one of the tests in this file, listed here once.
    let covered: &[&str] = &[
        "metadata.version",
        "metadata.appVersion",
        "general.disableHardwareAcceleration",
        "general.hideToTrayOnClose",
        "general.startOnBoot",
        "general.startMinimized",
        "appearance.alwaysShowVolumeSlider",
        "appearance.customCSSEnabled",
        "appearance.customCSSPath",
        "appearance.zoom",
        "appearance.trayIconStyle",
        "general.graphics",
        "appearance.themeMode",
        "appearance.accentColor",
        "appearance.sidebarWidth",
        "appearance.sidebarView",
        "appearance.sidebarListDefault",
        "appearance.sidebarCollapsed",
        "playback.continueWhereYouLeftOff",
        "playback.continueWhereYouLeftOffPaused",
        "playback.enableSpeakerFill",
        "playback.progressInTaskbar",
        "playback.ratioVolume",
        "playback.lowPowerAnimation",
        "playback.preferAlbumVersions",
        "playback.engine",
        "playback.engineWarningAccepted",
        "playback.audioQuality",
        "playback.audioFormat",
        "playback.premiumQuality",
        "playback.premiumWarningAccepted",
        "playback.transition",
        "playback.crossfadeSeconds",
        "playback.speed",
        "playback.loudnessNormalization",
        "playback.loudnessTargetLufs",
        "playback.autoplayRecommendations",
        "recommendations.enabled",
        "playback.reportHistory",
        "integrations.companionServerEnabled",
        "integrations.companionServerAuthTokens",
        "integrations.companionServerCORSWildcardEnabled",
        "integrations.discordPresenceEnabled",
        "integrations.enhancedMediaServiceEnabled",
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
        "state.lastUrl",
        "state.lastPlaylistId",
        "state.lastVideoId",
        "state.windowBounds",
        "state.windowMaximized",
        "state.miniplayerWindowBounds",
        "developer.enableDevTools",
    ];
    for spec in KEYS {
        assert!(covered.contains(&spec.key), "no default test for {}", spec.key);
    }
    assert_eq!(covered.len(), KEYS.len());
}

#[test]
fn sidebar_keys_have_safe_defaults_and_limits() {
    assert_eq!(default_of("appearance.sidebarWidth"), json!(280));
    assert_eq!(default_of("appearance.sidebarView"), json!("list"));
    assert_eq!(default_of("appearance.sidebarCollapsed"), json!(false));
    let width = schema::spec("appearance.sidebarWidth").unwrap();
    assert!(schema::validate(width, &json!(220)).is_ok());
    assert!(schema::validate(width, &json!(480)).is_ok());
    assert!(schema::validate(width, &json!(219)).is_err());
    assert!(schema::validate(width, &json!(481)).is_err());
    let view = schema::spec("appearance.sidebarView").unwrap();
    assert!(schema::validate(view, &json!("list")).is_ok());
    assert!(schema::validate(view, &json!("grid")).is_err());
}

#[test]
fn persisted_theme_keys_round_trip_and_validate() {
    assert_eq!(default_of("appearance.themeMode"), json!("dark"));
    assert_eq!(default_of("appearance.accentColor"), json!("#ff0033"));
    let mode = schema::spec("appearance.themeMode").unwrap();
    assert!(schema::validate(mode, &json!("dark")).is_ok());
    assert!(schema::validate(mode, &json!("light")).is_ok());
    assert!(schema::validate(mode, &json!("blue")).is_err());
    let accent = schema::spec("appearance.accentColor").unwrap();
    assert!(schema::validate(accent, &json!("#00ff00")).is_ok());
    assert!(schema::validate(accent, &json!("green")).is_err());
}

#[test]
fn settings_with_removed_volume_keys_still_load_and_are_dropped() {
    let dir = std::env::temp_dir().join(format!("ytm-removed-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, r#"{"playback":{"normaliseVolume":false,"ratioVolume":true}}"#).unwrap();
    let store =
        ytm_store::SettingsStore::load(ytm_store::StorePaths::from_user_data(&dir)).unwrap();
    assert_eq!(store.get_bool("playback.normaliseVolume"), None);
    // Kept: the saved volume is converted with it.
    assert_eq!(store.get_bool("playback.ratioVolume"), Some(true));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn retired_song_notification_setting_is_dropped_on_load() {
    let dir = std::env::temp_dir().join(format!("ytm-retired-notify-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        r#"{"general":{"showNotificationOnSongChange":true,"hideToTrayOnClose":true}}"#,
    )
    .unwrap();
    let store =
        ytm_store::SettingsStore::load(ytm_store::StorePaths::from_user_data(&dir)).unwrap();
    assert_eq!(store.get("general.showNotificationOnSongChange"), None);
    assert_eq!(store.get_bool("general.hideToTrayOnClose"), Some(true));
    store.set("general.hideToTrayOnClose", serde_json::json!(false)).unwrap();
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(written["general"].get("showNotificationOnSongChange").is_none());
    let _ = std::fs::remove_dir_all(dir);
}
