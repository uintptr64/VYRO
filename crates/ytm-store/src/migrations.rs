//! One-time adjustments applied when `config.json` is loaded.
//!
//! These are our own load-time fixes, not the old app's numbered version
//! migrations. They never force a write by themselves; the adjusted values are
//! saved with the next real change.

use serde_json::{Value, json};

use crate::document::Document;

/// Marks a file whose Premium switch has had the new default applied.
pub const PREMIUM_DEFAULT_KEY: &str = "__internal__.premiumDefaultOn";

/// Premium quality became the default. Older files hold the old default
/// (`false`) explicitly: a switch that was never turned on (its warning never
/// accepted) is turned on, once. A switch the user turned off stays off.
///
/// Not a numbered step, and it forces no write: until something else writes the
/// file, the next start does the same again.
pub fn apply_premium_default(document: &mut Document) {
    if document.get(PREMIUM_DEFAULT_KEY).is_some() {
        return;
    }
    let off = |key: &str| document.get(key).and_then(Value::as_bool) != Some(true);
    if off("playback.premiumQuality") && off("playback.premiumWarningAccepted") {
        document.set_default("playback.premiumQuality", json!(true));
    }
    document.set_default(PREMIUM_DEFAULT_KEY, json!(true));
}

/// Settings of features that no longer exist. Their saved values are dropped the
/// next time the file is written.
pub fn drop_removed_settings(document: &mut Document) {
    document.remove("general.showNotificationOnSongChange");
    document.remove("playback.normaliseVolume");
    for key in [
        "integrations.lastFMEnabled",
        "lastfm.sessionKey",
        "lastfm.scrobblePercent",
        "lastfm.api_key",
        "lastfm.secret",
        "lastfm.token",
    ] {
        document.remove(key);
    }
    document.remove_empty_section("lastfm");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document_with(premium: bool, accepted: bool) -> Document {
        let mut document = Document::from_value(
            json!({
                "playback": {
                    "premiumQuality": premium,
                    "premiumWarningAccepted": accepted
                }
            }),
            std::path::Path::new("config.json"),
        )
        .unwrap();
        document.commit();
        document
    }

    #[test]
    fn premium_is_turned_on_once_for_a_switch_nobody_touched() {
        let premium = |document: &Document| document.get("playback.premiumQuality").cloned();
        let mut untouched = document_with(false, false);
        apply_premium_default(&mut untouched);
        assert_eq!(premium(&untouched), Some(json!(true)));
        // Turned off afterwards: stays off.
        untouched.set_unchecked("playback.premiumQuality", json!(false));
        apply_premium_default(&mut untouched);
        assert_eq!(premium(&untouched), Some(json!(false)));
        // Turned on once and off again before the upgrade: stays off.
        let mut declined = document_with(false, true);
        apply_premium_default(&mut declined);
        assert_eq!(premium(&declined), Some(json!(false)));
    }
}
