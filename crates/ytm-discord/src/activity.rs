//! What VYRO shows on a Discord profile: the song as "Listening to", its cover
//! and album, the time bar while it plays, and one button that opens the same
//! song on YouTube Music.

use serde::Serialize;
use ytm_core::{Track, VideoState};

use crate::{FALLBACK_IMAGE_ASSET, FIELD_LIMIT};

/// Discord's activity type "Listening to".
pub const ACTIVITY_TYPE_LISTENING: u8 = 2;
/// Asks Discord to put the artist line beside the member's name.
pub const STATUS_DISPLAY_TYPE_STATE: u8 = 1;
/// Discord refuses a presence line shorter than this.
pub const FIELD_MINIMUM: usize = 2;
/// The longest cover address Discord takes.
pub const IMAGE_URL_LIMIT: usize = 256;
/// Label of the presence button.
pub const BUTTON_LABEL: &str = "Listen on YouTube Music";

/// Makes `text` acceptable as a presence line: cut with an ellipsis when too
/// long, `missing` when empty, and widened with a blank glyph when it is a single
/// character.
pub fn presence_line(text: &str, missing: &str) -> String {
    let text = text.trim();
    let mut line: String = if text.is_empty() { missing } else { text }.into();
    if line.chars().count() > FIELD_LIMIT {
        line = line.chars().take(FIELD_LIMIT - 1).collect::<String>().trim_end().into();
        line.push('\u{2026}');
    }
    while line.chars().count() < FIELD_MINIMUM {
        line.push('\u{2800}');
    }
    line
}

/// Start and end of the song in Unix milliseconds; empty while paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ActivityTimestamps {
    /// When the song would have started to be at the current position now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<i64>,
    /// When it will end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<i64>,
}

/// The cover and its caption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivityAssets {
    /// The song's cover address, or [`FALLBACK_IMAGE_ASSET`].
    pub large_image: String,
    /// The album, or that playback is paused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub large_text: Option<String>,
}

/// A presence button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivityButton {
    /// Visible label.
    pub label: String,
    /// The page it opens.
    pub url: String,
}

/// The activity sent with `SET_ACTIVITY`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Activity {
    /// Always [`ACTIVITY_TYPE_LISTENING`].
    #[serde(rename = "type")]
    pub activity_type: u8,
    /// Always [`STATUS_DISPLAY_TYPE_STATE`].
    pub status_display_type: u8,
    /// Song title.
    pub details: String,
    /// Artist.
    pub state: String,
    /// Cover and album.
    pub assets: ActivityAssets,
    /// Playback times.
    pub timestamps: ActivityTimestamps,
    /// The one button.
    pub buttons: Vec<ActivityButton>,
}

/// The activity for `track`, `position_secs` into it at `now_ms`.
pub fn build_activity(
    track: &Track,
    track_state: VideoState,
    position_secs: i64,
    now_ms: i64,
) -> Activity {
    let playing = track_state.is_playing();
    let mut timestamps = ActivityTimestamps::default();
    if playing {
        let start = now_ms - position_secs.saturating_mul(1000);
        timestamps.start = Some(start);
        // A live stream has no length, so no end.
        if track.duration_seconds > 0 {
            timestamps.end = Some(start + i64::from(track.duration_seconds) * 1000);
        }
    }
    let cover = track.best_thumbnail().filter(|url| url.len() <= IMAGE_URL_LIMIT);
    let album = track.album.as_ref().map(|album| album.text.trim()).filter(|a| !a.is_empty());
    let caption = if playing { album } else { Some("Paused") };
    Activity {
        activity_type: ACTIVITY_TYPE_LISTENING,
        status_display_type: STATUS_DISPLAY_TYPE_STATE,
        details: presence_line(&track.title, "Unknown title"),
        state: presence_line(&track.author, "Unknown artist"),
        assets: ActivityAssets {
            large_image: cover.unwrap_or(FALLBACK_IMAGE_ASSET).to_string(),
            large_text: caption.map(|text| presence_line(text, "Unknown album")),
        },
        timestamps,
        buttons: vec![ActivityButton {
            label: BUTTON_LABEL.to_string(),
            url: format!("https://music.youtube.com/watch?v={}", track.id),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::{Album, Thumbnail};

    fn track() -> Track {
        let mut track = Track::placeholder("vid123");
        track.title = "Title".into();
        track.author = "Author".into();
        track.album = Some(Album { id: "ALB".into(), text: "Album Name".into() });
        track.thumbnails =
            vec![Thumbnail { url: "https://img/big.jpg".into(), width: 544, height: 544 }];
        track.duration_seconds = 200;
        track
    }

    #[test]
    fn lines_are_cut_filled_and_widened() {
        let long = "\u{97f3}".repeat(200);
        let cut = presence_line(&long, "x");
        assert_eq!(cut.chars().count(), FIELD_LIMIT);
        assert!(cut.ends_with('\u{2026}'));
        let exact = "y".repeat(FIELD_LIMIT);
        assert_eq!(presence_line(&exact, "x"), exact);
        assert_eq!(presence_line("  ", "Unknown title"), "Unknown title");
        assert_eq!(presence_line("A", "x"), "A\u{2800}");
    }

    #[test]
    fn a_playing_song_has_cover_album_times_and_a_button() {
        let activity = build_activity(&track(), VideoState::Playing, 12, 1_700_000_000_000);
        assert_eq!(
            serde_json::to_string(&activity).unwrap(),
            concat!(
                r#"{"type":2,"status_display_type":1,"details":"Title","state":"Author","#,
                r#""assets":{"large_image":"https://img/big.jpg","large_text":"Album Name"},"#,
                r#""timestamps":{"start":1699999988000,"end":1700000188000},"#,
                r#""buttons":[{"label":"Listen on YouTube Music","#,
                r#""url":"https://music.youtube.com/watch?v=vid123"}]}"#
            )
        );
    }

    #[test]
    fn a_paused_song_has_no_times_and_says_so() {
        let activity = build_activity(&track(), VideoState::Paused, 12, 0);
        assert_eq!(activity.timestamps, ActivityTimestamps::default());
        assert_eq!(activity.assets.large_text.as_deref(), Some("Paused"));
    }

    #[test]
    fn a_missing_or_overlong_cover_uses_the_logo() {
        let mut long = track();
        long.thumbnails[0].url = format!("https://img/{}", "x".repeat(300));
        for track in [long, Track::placeholder("id")] {
            let activity = build_activity(&track, VideoState::Playing, 0, 0);
            assert_eq!(activity.assets.large_image, FALLBACK_IMAGE_ASSET);
        }
    }
}
