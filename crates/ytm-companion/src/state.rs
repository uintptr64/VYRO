//! The companion API's `transformPlayerState` (v1), spec §13.4.
//!
//! Both `GET /api/v1/state` and the `state-update` Socket.IO event (and the IPC
//! `EVENT` frame) carry this document. The JSON key order, the numeric enum values
//! and the `null`/absent rules are a compatibility surface; the tests compare the
//! serialized bytes against a golden file built from the specification.
//!
//! # API consumers: what `playlistId` means
//!
//! Do not assume that `playlistId` identifies a playlist that contains the
//! current track.
//!
//! * A track playing from a generated radio queue carries that queue's id.
//!   YouTube Music does not store these queues on its backend, so the id is not
//!   a real playlist id.
//! * When playback reaches songs that were added by queuing an album or a
//!   playlist, the id belongs to that album or playlist.
//! * A single song added with Play Next has a null `playlistId` when the queue
//!   reaches it. This does not apply when a whole album or playlist was added
//!   with Play Next.
//!
//! In short, this field records a known source that playback started from, and
//! it does not prove that the current video is part of that playlist.
//!
//! # Deviations forced by the typed contract
//!
//! * `video.album` carries the album's display text when one is present and `null`
//!   otherwise; `albumId` uses [`ytm_core::Track::album_id`], falling back to the album
//!   object's id when only the object was filled in.
//! * `queue.items[].duration` is the formatted length text (`"3:45"`, `"1:00:00"`)
//!   because the original carried YouTube Music's raw `lengthText` string. The
//!   core model normalises it to whole seconds, and `0` renders as `"0:00"`.
//! * `videoProgress` is printed with JavaScript number formatting so `0.0` becomes
//!   `0`, not `0.0`.
//! * the original's queue arrays could contain `null` entries when a renderer failed
//!   to parse; [`ytm_core::Queue`] has no null item, so every entry is an object.

use serde::Serializer;
use serde::{Deserialize, Serialize};
use ytm_core::{
    LikeStatus, PlayerState, Queue, QueueItem, RepeatMode, Thumbnail, Track, VideoState, VideoType,
};

/// The state document sent by `GET /api/v1/state`, `state-update` and IPC `EVENT`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireState {
    /// Player fields (`trackState`, `videoProgress`, `volume`, `muted`, `adPlaying`, `queue`).
    pub player: WirePlayer,
    /// The loaded track, or `null` when nothing is loaded.
    pub video: Option<WireVideo>,
    /// See the module documentation: a generated radio queue id, an album or playlist
    /// id, or `null` for a single track added with Play Next. Do not treat it as proof
    /// that the video belongs to that playlist.
    pub playlist_id: Option<String>,
}

/// The `player` object of the state document.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePlayer {
    /// Playback state (`-1` unknown, `0` paused, `1` playing, `2` buffering).
    pub track_state: VideoState,
    /// Position within the track in seconds.
    #[serde(serialize_with = "serialize_js_number")]
    pub video_progress: f64,
    /// Output volume, 0–100.
    pub volume: u8,
    /// Whether output is muted.
    pub muted: bool,
    /// Whether an advert is playing.
    pub ad_playing: bool,
    /// The playback queue, or `null` when unknown.
    pub queue: Option<WireQueue>,
}

/// The `queue` object of the state document.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireQueue {
    /// Autoplay of the automix tail.
    pub autoplay: bool,
    /// Explicitly queued items.
    pub items: Vec<WireQueueItem>,
    /// Auto-generated "up next" items.
    pub automix_items: Vec<WireQueueItem>,
    /// Whether the automix is still being generated.
    pub is_generating: bool,
    /// Whether the queue is infinite.
    pub is_infinite: bool,
    /// Repeat mode (`-1` unknown, `0` none, `1` all, `2` one).
    pub repeat_mode: RepeatMode,
    /// Index of the playing item in `items`.
    pub selected_item_index: usize,
    /// Whether shuffle is on.
    pub shuffle_enabled: bool,
}

/// One entry of the queue (`PlayerQueueItem`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireQueueItem {
    /// Thumbnails (key order `url`, `width`, `height`).
    pub thumbnails: Vec<WireThumbnail>,
    /// Title.
    pub title: String,
    /// Artist.
    pub author: String,
    /// Length text, e.g. `"3:45"`.
    pub duration: String,
    /// Whether YouTube Music marks this entry as selected.
    pub selected: bool,
    /// Video id.
    pub video_id: String,
    /// Alternate versions, or `null` when none were reported.
    pub counterparts: Option<Vec<WireQueueItem>>,
}

/// One thumbnail (`url`, `width`, `height`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireThumbnail {
    /// Image URL.
    pub url: String,
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
}

/// The `video` object of the state document, or `null` when nothing is loaded.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireVideo {
    /// Artist / channel display name.
    pub author: String,
    /// Channel id.
    pub channel_id: String,
    /// Track title.
    pub title: String,
    /// Album name, or `null`.
    pub album: Option<String>,
    /// Album browse id, or `null`.
    pub album_id: Option<String>,
    /// Like status (`-1` unknown, `0` dislike, `1` indifferent, `2` like).
    pub like_status: LikeStatus,
    /// Thumbnails.
    pub thumbnails: Vec<WireThumbnail>,
    /// Track length in seconds.
    pub duration_seconds: u32,
    /// Video id.
    pub id: String,
    /// Whether this is a live stream.
    pub is_live: bool,
    /// Video kind (`-1` unknown, `0` music audio, `1` music video, `2` upload, `3` podcast).
    pub video_type: VideoType,
    /// Whether the track's metadata has finished loading.
    ///
    /// YouTube Music can report a song before all of its fields are available; the
    /// rest arrives in a later response. This is `false` during that gap (when the
    /// player bar has no song details yet) and `true` once the metadata is complete.
    pub metadata_filled: bool,
}

fn serialize_js_number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        serializer.serialize_i64(*value as i64)
    } else if value.is_finite() {
        serializer.serialize_f64(*value)
    } else {
        serializer.serialize_f64(0.0)
    }
}

/// Transforms the core player state into the companion API v1 document (spec §13.4).
pub fn transform_player_state(state: &PlayerState) -> WireState {
    WireState {
        player: WirePlayer {
            track_state: state.track_state,
            video_progress: if state.video_progress.is_finite() {
                state.video_progress
            } else {
                0.0
            },
            volume: state.volume,
            muted: state.muted,
            ad_playing: state.ad_playing,
            queue: state.queue.as_ref().map(transform_queue),
        },
        video: state.track.as_ref().map(transform_video),
        playlist_id: state.playlist_id.clone(),
    }
}

fn transform_queue(queue: &Queue) -> WireQueue {
    WireQueue {
        autoplay: queue.autoplay,
        items: queue.items.iter().map(transform_queue_item).collect(),
        automix_items: queue.automix_items.iter().map(transform_queue_item).collect(),
        is_generating: queue.is_generating,
        is_infinite: queue.is_infinite,
        repeat_mode: queue.repeat_mode,
        selected_item_index: queue.selected_item_index,
        shuffle_enabled: queue.shuffle_enabled,
    }
}

fn transform_queue_item(item: &QueueItem) -> WireQueueItem {
    WireQueueItem {
        thumbnails: item.thumbnails.iter().map(transform_thumbnail).collect(),
        title: item.title.clone(),
        author: item.author.clone(),
        duration: format_duration(item.duration),
        selected: item.selected,
        video_id: item.video_id.clone(),
        counterparts: item
            .counterparts
            .as_ref()
            .map(|list| list.iter().map(transform_queue_item).collect()),
    }
}

fn transform_thumbnail(thumbnail: &Thumbnail) -> WireThumbnail {
    WireThumbnail { url: thumbnail.url.clone(), width: thumbnail.width, height: thumbnail.height }
}

fn transform_video(track: &Track) -> WireVideo {
    let album = track.album.as_ref().map(|album| album.text.clone());
    let album_id =
        track.album_id.clone().or_else(|| track.album.as_ref().map(|album| album.id.clone()));
    WireVideo {
        author: track.author.clone(),
        channel_id: track.channel_id.clone(),
        title: track.title.clone(),
        album,
        album_id,
        like_status: track.like_status,
        thumbnails: track.thumbnails.iter().map(transform_thumbnail).collect(),
        duration_seconds: track.duration_seconds,
        id: track.id.clone(),
        is_live: track.is_live,
        video_type: track.video_type,
        metadata_filled: track.metadata_filled,
    }
}

/// Formats whole seconds as YouTube Music's `lengthText`: `m:ss` under an hour and
/// `h:mm:ss` from an hour upwards.
pub fn format_duration(total_seconds: u32) -> String {
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// A playlist entry returned by `GET /api/v1/playlists`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playlist {
    /// Playlist browse id.
    pub id: String,
    /// Playlist title.
    pub title: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_render_like_ytm_length_text() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(5), "0:05");
        assert_eq!(format_duration(225), "3:45");
        assert_eq!(format_duration(3600), "1:00:00");
        assert_eq!(format_duration(3725), "1:02:05");
    }

    #[test]
    fn default_state_has_the_spec_shape() {
        let wire = transform_player_state(&PlayerState::default());
        let json = serde_json::to_value(&wire).unwrap();
        assert_eq!(json["player"]["trackState"], -1);
        assert_eq!(json["player"]["videoProgress"], 0);
        assert_eq!(json["player"]["volume"], 0);
        assert_eq!(json["player"]["muted"], false);
        assert_eq!(json["player"]["adPlaying"], false);
        assert_eq!(json["player"]["queue"], serde_json::Value::Null);
        assert_eq!(json["video"], serde_json::Value::Null);
        assert_eq!(json["playlistId"], serde_json::Value::Null);
    }
}
