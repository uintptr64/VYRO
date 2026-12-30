//! The settings schema: every key, its type, its default and its constraints.
//!
//! This is the compatibility surface for users upgrading from the Electron app, so the
//! key names, types and defaults are reproduced verbatim from the spec (§6.1). Each
//! entry is one row of the parity checklist `F062`–`F104`, which is why every key has a
//! test in `tests/defaults.rs`.

use serde_json::{Value, json};

/// How a key's value is validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `true` / `false`.
    Bool,
    /// A JSON number that must be an integer.
    Integer,
    /// A JSON number (integer or fractional).
    Number,
    /// A string.
    String,
    /// A string, or `null` for "not set".
    OptionalString,
    /// An object shaped like `{x, y, width, height}`, or `null`.
    OptionalRect,
    /// A JSON value of any shape, kept only so unknown keys can be preserved; never
    /// part of the schema itself.
    Any,
}

/// One settings key.
#[derive(Debug, Clone, Copy)]
pub struct KeySpec {
    /// Dotted key path, exactly as stored in `config.json` and sent over IPC.
    pub key: &'static str,
    /// Validation rule.
    pub kind: Kind,
    /// Whether the original treated the value as a secret (encrypted at rest).
    pub secret: bool,
    /// Whether changing it requires a restart in the original.
    pub restart_required: bool,
    /// Parity checklist row(s) this key corresponds to.
    pub parity: &'static str,
}

impl KeySpec {
    /// The object this key lives in (`general`, `appearance`, …): the first path segment.
    pub fn section(&self) -> &'static str {
        self.key.split_once('.').map(|(section, _)| section).unwrap_or("")
    }

    /// The key's own name inside its section (`zoom`, `lastUrl`, …).
    pub fn leaf(&self) -> &'static str {
        self.key.split_once('.').map(|(_, leaf)| leaf).unwrap_or(self.key)
    }
}

/// Every key in the schema, in the order the spec lists them.
pub const KEYS: &[KeySpec] = &[
    KeySpec {
        key: "metadata.version",
        kind: Kind::Integer,
        secret: false,
        restart_required: false,
        parity: "F063",
    },
    KeySpec {
        key: "metadata.appVersion",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F064",
    },
    KeySpec {
        key: "general.disableHardwareAcceleration",
        kind: Kind::Bool,
        secret: false,
        restart_required: true,
        parity: "F065",
    },
    KeySpec {
        key: "playback.lowPowerAnimation",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "new",
    },
    KeySpec {
        key: "general.hideToTrayOnClose",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F066",
    },
    KeySpec {
        key: "general.showNotificationOnSongChange",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F067",
    },
    KeySpec {
        key: "general.startOnBoot",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F068",
    },
    KeySpec {
        key: "general.startMinimized",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F069",
    },
    KeySpec {
        key: "appearance.alwaysShowVolumeSlider",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F070",
    },
    KeySpec {
        key: "appearance.customCSSEnabled",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F071",
    },
    KeySpec {
        key: "appearance.customCSSPath",
        kind: Kind::OptionalString,
        secret: false,
        restart_required: false,
        parity: "F072",
    },
    KeySpec {
        key: "appearance.zoom",
        kind: Kind::Integer,
        secret: false,
        restart_required: false,
        parity: "F073",
    },
    KeySpec {
        key: "appearance.trayIconStyle",
        kind: Kind::Integer,
        secret: false,
        restart_required: false,
        parity: "F074",
    },
    KeySpec {
        key: "general.graphics",
        kind: Kind::String,
        secret: false,
        restart_required: true,
        parity: "F074",
    },
    KeySpec {
        key: "appearance.themeMode",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F387",
    },
    KeySpec {
        key: "appearance.accentColor",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F387",
    },
    KeySpec {
        key: "appearance.sidebarWidth",
        kind: Kind::Integer,
        secret: false,
        restart_required: false,
        parity: "F387",
    },
    KeySpec {
        key: "appearance.sidebarView",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F387",
    },
    KeySpec {
        key: "appearance.sidebarListDefault",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F387",
    },
    KeySpec {
        key: "appearance.sidebarCollapsed",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F387",
    },
    KeySpec {
        key: "playback.continueWhereYouLeftOff",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F075",
    },
    KeySpec {
        key: "playback.continueWhereYouLeftOffPaused",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F076",
    },
    KeySpec {
        key: "playback.enableSpeakerFill",
        kind: Kind::Bool,
        secret: false,
        restart_required: true,
        parity: "F077",
    },
    KeySpec {
        key: "playback.progressInTaskbar",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F078",
    },
    KeySpec {
        key: "playback.preferAlbumVersions",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F079",
    },
    KeySpec {
        key: "playback.ratioVolume",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F079",
    },
    KeySpec {
        key: "playback.engine",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.engineWarningAccepted",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.audioQuality",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.audioFormat",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.premiumQuality",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.premiumWarningAccepted",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.autoplayRecommendations",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "recommendations.enabled",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.transition",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.crossfadeSeconds",
        kind: Kind::Integer,
        secret: false,
        restart_required: false,
        parity: "native",
    },
    KeySpec {
        key: "playback.speed",
        kind: Kind::Number,
        secret: false,
        restart_required: false,
        parity: "new",
    },
    KeySpec {
        key: "playback.loudnessNormalization",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "new",
    },
    KeySpec {
        key: "playback.loudnessTargetLufs",
        kind: Kind::Number,
        secret: false,
        restart_required: false,
        parity: "new",
    },
    KeySpec {
        key: "playback.reportHistory",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "history",
    },
    KeySpec {
        key: "integrations.companionServerEnabled",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F080",
    },
    KeySpec {
        key: "integrations.companionServerAuthTokens",
        kind: Kind::OptionalString,
        secret: true,
        restart_required: false,
        parity: "F081",
    },
    KeySpec {
        key: "integrations.companionServerCORSWildcardEnabled",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F082",
    },
    KeySpec {
        key: "integrations.discordPresenceEnabled",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F083",
    },
    KeySpec {
        key: "integrations.enhancedMediaServiceEnabled",
        kind: Kind::Bool,
        secret: false,
        restart_required: true,
        parity: "F085",
    },
    KeySpec {
        key: "shortcuts.playPause",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F086",
    },
    KeySpec {
        key: "shortcuts.next",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F087",
    },
    KeySpec {
        key: "shortcuts.previous",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F088",
    },
    KeySpec {
        key: "shortcuts.thumbsUp",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F089",
    },
    KeySpec {
        key: "shortcuts.thumbsDown",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F090",
    },
    KeySpec {
        key: "shortcuts.volumeUp",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F091",
    },
    KeySpec {
        key: "shortcuts.volumeDown",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F092",
    },
    KeySpec {
        key: "shortcuts.volumeMute",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F093",
    },
    KeySpec {
        key: "shortcuts.toggleShuffle",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F094",
    },
    KeySpec {
        key: "shortcuts.toggleRepeat",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F095",
    },
    KeySpec {
        key: "state.lastUrl",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F096",
    },
    KeySpec {
        key: "state.lastPlaylistId",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F097",
    },
    KeySpec {
        key: "state.lastVideoId",
        kind: Kind::String,
        secret: false,
        restart_required: false,
        parity: "F098",
    },
    KeySpec {
        key: "state.windowBounds",
        kind: Kind::OptionalRect,
        secret: false,
        restart_required: false,
        parity: "F099",
    },
    KeySpec {
        key: "state.windowMaximized",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F100",
    },
    KeySpec {
        key: "state.miniplayerWindowBounds",
        kind: Kind::OptionalRect,
        secret: false,
        restart_required: false,
        parity: "F101",
    },
    KeySpec {
        key: "developer.enableDevTools",
        kind: Kind::Bool,
        secret: false,
        restart_required: false,
        parity: "F104",
    },
];

/// The default URL the main screen starts on (spec §6.1, §12).
pub const DEFAULT_URL: &str = "https://music.youtube.com/";

/// Inclusive bounds for `appearance.zoom`, matching the settings UI slider.
pub const ZOOM_RANGE: (i64, i64) = (30, 300);

/// Valid values for `appearance.trayIconStyle`: 0 auto, 1 white, 2 black.
pub const TRAY_ICON_STYLES: (i64, i64) = (0, 2);

/// Inclusive bounds for `appearance.sidebarWidth`, in points.
pub const SIDEBAR_WIDTH_RANGE: (i64, i64) = (220, 480);

/// Valid values for `playback.transition`.
pub const TRANSITIONS: [&str; 4] = ["off", "gapless", "smart", "crossfade"];

/// Inclusive bounds for `playback.crossfadeSeconds`.
pub const CROSSFADE_SECONDS_RANGE: (i64, i64) = (1, 12);

/// Inclusive bounds for `playback.speed` (0.5x to 2.0x).
pub const PLAYBACK_SPEED_RANGE: (f64, f64) = (0.5, 2.0);

/// Inclusive bounds for `playback.loudnessTargetLufs`.
pub const LOUDNESS_TARGET_RANGE: (f64, f64) = (-20.0, -10.0);

/// The settings keys in their canonical order within a section.
pub const SECTIONS: [&str; 9] = [
    "metadata",
    "general",
    "appearance",
    "playback",
    "recommendations",
    "integrations",
    "shortcuts",
    "state",
    "developer",
];

/// The complete default document.
///
/// `metadata.appVersion` needs the running app version, so this takes it as an
/// argument; pass [`crate::DEFAULT_APP_VERSION`] when unknown.
pub fn defaults(app_version: &str) -> Value {
    json!({
        "metadata": {
            "version": 1,
            "appVersion": app_version
        },
        "general": {
            "disableHardwareAcceleration": false,
            "hideToTrayOnClose": false,
            "showNotificationOnSongChange": false,
            "startOnBoot": false,
            "graphics": "automatic",
            "startMinimized": false
        },
        "appearance": {
            "alwaysShowVolumeSlider": false,
            "customCSSEnabled": false,
            "customCSSPath": Value::Null,
            "zoom": 100,
            "trayIconStyle": 0,
            "themeMode": "dark",
            "accentColor": "#ff0033",
            "sidebarWidth": 280,
            "sidebarView": "list",
            "sidebarListDefault": false,
            "sidebarCollapsed": false
        },
        "playback": {
            "continueWhereYouLeftOff": true,
            "continueWhereYouLeftOffPaused": true,
            "enableSpeakerFill": false,
            "progressInTaskbar": false,
            "ratioVolume": false,
            "lowPowerAnimation": true,
            "preferAlbumVersions": true,
            "engine": "web",
            "engineWarningAccepted": false,
            "audioQuality": "best",
            "audioFormat": "auto",
            "premiumQuality": true,
            "premiumWarningAccepted": false,
            "transition": "smart",
            "crossfadeSeconds": 6,
            "speed": 1.0,
            "loudnessNormalization": true,
            "loudnessTargetLufs": -14.0,
            "autoplayRecommendations": true,
            "reportHistory": true
        },
        "recommendations": {
            "enabled": true
        },
        "integrations": {
            "companionServerEnabled": false,
            "companionServerAuthTokens": Value::Null,
            "companionServerCORSWildcardEnabled": true,
            "discordPresenceEnabled": false,
            "enhancedMediaServiceEnabled": true
        },
        "shortcuts": {
            "playPause": "",
            "next": "",
            "previous": "",
            "thumbsUp": "",
            "thumbsDown": "",
            "volumeUp": "",
            "volumeDown": "",
            "volumeMute": "",
            "toggleShuffle": "",
            "toggleRepeat": ""
        },
        "state": {
            "lastUrl": DEFAULT_URL,
            "lastPlaylistId": "",
            "lastVideoId": "",
            "windowBounds": Value::Null,
            "windowMaximized": false,
            "miniplayerWindowBounds": Value::Null
        },
        "developer": {
            "enableDevTools": false
        }
    })
}

/// Looks up a key's spec.
pub fn spec(key: &str) -> Option<&'static KeySpec> {
    KEYS.iter().find(|spec| spec.key == key)
}

/// Every key name in the schema.
pub fn key_names() -> impl Iterator<Item = &'static str> {
    KEYS.iter().map(|spec| spec.key)
}

/// Validates `value` against `spec`, including range checks the original enforced in
/// its UI and in command handlers.
pub fn validate(spec: &KeySpec, value: &Value) -> Result<(), String> {
    let type_ok = match spec.kind {
        Kind::Any => true,
        Kind::Bool => value.is_boolean(),
        Kind::Integer => value.is_i64() || value.is_u64(),
        Kind::Number => value.is_number(),
        Kind::String => value.is_string(),
        Kind::OptionalString => value.is_string() || value.is_null(),
        Kind::OptionalRect => match value {
            Value::Null => true,
            Value::Object(map) => {
                ["x", "y"].iter().all(|k| map.get(*k).is_some_and(Value::is_i64))
                    && ["width", "height"].iter().all(|k| map.get(*k).is_some_and(Value::is_u64))
            }
            _ => false,
        },
    };
    if !type_ok {
        return Err(format!("expected {}, got {value}", describe(spec.kind)));
    }

    match spec.key {
        "appearance.zoom" => {
            let zoom = value.as_i64().unwrap_or_default();
            if !(ZOOM_RANGE.0..=ZOOM_RANGE.1).contains(&zoom) {
                return Err(format!("expected an integer in {}..={}", ZOOM_RANGE.0, ZOOM_RANGE.1));
            }
        }
        "appearance.trayIconStyle" => {
            let style = value.as_i64().unwrap_or_default();
            if !(TRAY_ICON_STYLES.0..=TRAY_ICON_STYLES.1).contains(&style) {
                return Err(format!(
                    "expected an integer in {}..={}",
                    TRAY_ICON_STYLES.0, TRAY_ICON_STYLES.1
                ));
            }
        }
        "appearance.sidebarWidth" => {
            let width = value.as_i64().unwrap_or_default();
            if !(SIDEBAR_WIDTH_RANGE.0..=SIDEBAR_WIDTH_RANGE.1).contains(&width) {
                return Err(format!(
                    "expected an integer in {}..={}",
                    SIDEBAR_WIDTH_RANGE.0, SIDEBAR_WIDTH_RANGE.1
                ));
            }
        }
        "appearance.sidebarView" => {
            let view = value.as_str().unwrap_or_default();
            if !matches!(view, "tiles" | "list") {
                return Err("expected \"tiles\" or \"list\"".to_string());
            }
        }
        "playback.transition" => {
            let mode = value.as_str().unwrap_or_default();
            if !TRANSITIONS.contains(&mode) {
                return Err("expected \"off\", \"gapless\", \"smart\" or \"crossfade\"".to_string());
            }
        }
        "playback.crossfadeSeconds" => {
            let seconds = value.as_i64().unwrap_or_default();
            if !(CROSSFADE_SECONDS_RANGE.0..=CROSSFADE_SECONDS_RANGE.1).contains(&seconds) {
                return Err(format!(
                    "expected an integer in {}..={}",
                    CROSSFADE_SECONDS_RANGE.0, CROSSFADE_SECONDS_RANGE.1
                ));
            }
        }
        "playback.speed" => {
            let speed = value.as_f64().unwrap_or_default();
            if !speed.is_finite()
                || !(PLAYBACK_SPEED_RANGE.0..=PLAYBACK_SPEED_RANGE.1).contains(&speed)
            {
                return Err(format!(
                    "expected a number in {}..={}",
                    PLAYBACK_SPEED_RANGE.0, PLAYBACK_SPEED_RANGE.1
                ));
            }
        }
        "playback.loudnessTargetLufs" => {
            let target = value.as_f64().unwrap_or_default();
            if !target.is_finite()
                || !(LOUDNESS_TARGET_RANGE.0..=LOUDNESS_TARGET_RANGE.1).contains(&target)
            {
                return Err(format!(
                    "expected a number in {}..={}",
                    LOUDNESS_TARGET_RANGE.0, LOUDNESS_TARGET_RANGE.1
                ));
            }
        }
        "general.graphics" => {
            let graphics = value.as_str().unwrap_or_default();
            if !matches!(graphics, "automatic" | "composition" | "classic" | "compatibility") {
                return Err("expected \"automatic\", \"composition\", \"classic\" or \
                            \"compatibility\""
                    .to_string());
            }
        }
        "appearance.themeMode" => {
            let mode = value.as_str().unwrap_or_default();
            if !matches!(mode, "dark" | "light") {
                return Err("expected \"dark\" or \"light\"".to_string());
            }
        }
        "appearance.accentColor" => {
            let color = value.as_str().unwrap_or_default();
            let valid = color.len() == 7
                && color.starts_with('#')
                && color[1..].bytes().all(|byte| byte.is_ascii_hexdigit());
            if !valid {
                return Err("expected a #rrggbb colour".to_string());
            }
        }
        _ => {}
    }
    Ok(())
}

fn describe(kind: Kind) -> &'static str {
    match kind {
        Kind::Any => "any value",
        Kind::Bool => "a boolean",
        Kind::Integer => "an integer",
        Kind::Number => "a number",
        Kind::String => "a string",
        Kind::OptionalString => "a string or null",
        Kind::OptionalRect => "a {x,y,width,height} object or null",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_is_unique_and_namespaced() {
        let mut seen = std::collections::HashSet::new();
        for spec in KEYS {
            assert!(seen.insert(spec.key), "duplicate key {}", spec.key);
            let section = spec.key.split('.').next().unwrap();
            assert!(SECTIONS.contains(&section), "unknown section in {}", spec.key);
        }
        assert_eq!(seen.len(), KEYS.len());
    }

    #[test]
    fn schema_covers_every_spec_row() {
        // 62 keys: the spec §6.1 keys minus the removed Last.fm keys, plus the
        // sidebar, native audio quality, graphics, low-power-animation, playback
        // speed and loudness normalization keys. The three other SET rows in the
        // parity list are behaviours, not keys: F062 (file location), F105 (change
        // broadcast) and F106 (login-item reconcile).
        assert_eq!(KEYS.len(), 62);
        for row in [
            "F063", "F064", "F065", "F066", "F067", "F068", "F069", "F070", "F071", "F072", "F073",
            "F074", "F075", "F076", "F077", "F078", "F079", "F080", "F081", "F082", "F083", "F085",
            "F086", "F087", "F088", "F089", "F090", "F091", "F092", "F093", "F094", "F095", "F096",
            "F097", "F098", "F099", "F100", "F101", "F104",
        ] {
            if row == "F062" {
                continue;
            }
            assert!(KEYS.iter().any(|spec| spec.parity == row), "missing parity row {row}");
        }
    }

    #[test]
    fn defaults_contain_exactly_the_schema_keys() {
        let document = defaults("2.1.0");
        for spec in KEYS {
            let (section, leaf) = spec.key.split_once('.').unwrap();
            let section_value =
                document.get(section).unwrap_or_else(|| panic!("{}: section", spec.key));
            assert!(section_value.get(leaf).is_some(), "default document is missing {}", spec.key);
        }
    }

    #[test]
    fn defaults_validate_against_their_own_specs() {
        let document = defaults("2.1.0");
        for spec in KEYS {
            let (section, leaf) = spec.key.split_once('.').unwrap();
            let value = &document[section][leaf];
            validate(spec, value).unwrap_or_else(|error| panic!("{}: {error}", spec.key));
        }
    }

    #[test]
    fn validation_rejects_wrong_types_and_out_of_range_values() {
        let zoom = spec("appearance.zoom").unwrap();
        assert!(validate(zoom, &json!(30)).is_ok());
        assert!(validate(zoom, &json!(300)).is_ok());
        assert!(validate(zoom, &json!(29)).is_err());
        assert!(validate(zoom, &json!(301)).is_err());
        assert!(validate(zoom, &json!("100")).is_err());
        assert!(validate(zoom, &json!(100.5)).is_err());

        let transition = spec("playback.transition").unwrap();
        assert!(validate(transition, &json!("crossfade")).is_ok());
        assert!(validate(transition, &json!("dj")).is_err());
        let seconds = spec("playback.crossfadeSeconds").unwrap();
        assert!(validate(seconds, &json!(12)).is_ok());
        assert!(validate(seconds, &json!(0)).is_err());
        let speed = spec("playback.speed").unwrap();
        assert!(validate(speed, &json!(0.5)).is_ok());
        assert!(validate(speed, &json!(1)).is_ok());
        assert!(validate(speed, &json!(1.25)).is_ok());
        assert!(validate(speed, &json!(2.0)).is_ok());
        assert!(validate(speed, &json!(0.4)).is_err());
        assert!(validate(speed, &json!(2.5)).is_err());
        assert!(validate(speed, &json!("1x")).is_err());
        let loudness = spec("playback.loudnessNormalization").unwrap();
        assert!(validate(loudness, &json!(true)).is_ok());
        assert!(validate(loudness, &json!("on")).is_err());
        let target = spec("playback.loudnessTargetLufs").unwrap();
        assert!(validate(target, &json!(-14.0)).is_ok());
        assert!(validate(target, &json!(-20)).is_ok());
        assert!(validate(target, &json!(-10)).is_ok());
        assert!(validate(target, &json!(-9.5)).is_err());
        assert!(validate(target, &json!(-21)).is_err());
        assert!(validate(target, &json!("-14")).is_err());

        let tray = spec("appearance.trayIconStyle").unwrap();
        assert!(validate(tray, &json!(0)).is_ok());
        assert!(validate(tray, &json!(2)).is_ok());
        assert!(validate(tray, &json!(3)).is_err());

        let rect = spec("state.windowBounds").unwrap();
        assert!(validate(rect, &Value::Null).is_ok());
        assert!(validate(rect, &json!({"x": 0, "y": 0, "width": 1280, "height": 720})).is_ok());
        assert!(validate(rect, &json!({"x": 0, "y": 0, "width": 1280})).is_err());
        assert!(validate(rect, &json!({"x": -1.5, "y": 0, "width": 10, "height": 10})).is_err());
        assert!(validate(rect, &json!([])).is_err());

        let optional_string = spec("appearance.customCSSPath").unwrap();
        assert!(validate(optional_string, &Value::Null).is_ok());
        assert!(validate(optional_string, &json!("/tmp/x.css")).is_ok());
        assert!(validate(optional_string, &json!(5)).is_err());
    }

    #[test]
    fn secrets_and_restart_flags_match_the_spec() {
        let secrets: Vec<&str> =
            KEYS.iter().filter(|spec| spec.secret).map(|spec| spec.key).collect();
        assert_eq!(secrets, vec!["integrations.companionServerAuthTokens"]);
        let restart: Vec<&str> =
            KEYS.iter().filter(|spec| spec.restart_required).map(|spec| spec.key).collect();
        assert_eq!(
            restart,
            vec![
                "general.disableHardwareAcceleration",
                "general.graphics",
                "playback.enableSpeakerFill",
                "integrations.enhancedMediaServiceEnabled"
            ]
        );
    }
}
