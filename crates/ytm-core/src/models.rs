use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Wire-encodes an enum as its numeric discriminant.
///
/// The companion API, the framed IPC socket and every native companion client use
/// these integers, so they are part of the public contract and must never change.
macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident { $( $(#[$vmeta:meta])* $variant:ident = $value:expr ),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[repr(i8)]
        pub enum $name {
            $( $(#[$vmeta])* $variant = $value ),+
        }

        impl $name {
            /// The integer this variant is encoded as on the wire.
            pub const fn as_i8(self) -> i8 {
                self as i8
            }

            /// Decodes a wire integer. Unknown values become `Unknown`, which is
            /// exactly what the original's loose JSON parsing effectively did.
            pub const fn from_i8(value: i8) -> Self {
                match value {
                    $( $value => Self::$variant, )+
                    _ => Self::Unknown,
                }
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::Unknown
            }
        }

        impl From<i8> for $name {
            fn from(value: i8) -> Self {
                Self::from_i8(value)
            }
        }

        impl From<$name> for i8 {
            fn from(value: $name) -> Self {
                value.as_i8()
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_i8(self.as_i8())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = i8::deserialize(deserializer)?;
                Ok(Self::from_i8(raw))
            }
        }
    };
}

wire_enum! {
    /// Playback state of the current track.
    ///
    /// Wire values are fixed by the companion API (spec §13.4): `-1` unknown,
    /// `0` paused, `1` playing, `2` buffering. The original also understood YouTube
    /// Music's own codes (`-1` unstarted, `0` ended, `1` playing, `2` paused,
    /// `3` buffering, `5` cued); use [`VideoState::from_ytm_player_state`] for those.
    pub enum VideoState {
        /// Nothing known yet (no track loaded or the hook has not run).
        Unknown = -1,
        /// Loaded but not playing.
        Paused = 0,
        /// Playing.
        Playing = 1,
        /// Waiting for data.
        Buffering = 2,
    }
}

impl VideoState {
    /// Maps YouTube Music's `playerApi.getPlayerState()` codes onto [`VideoState`].
    ///
    /// YTM: `-1` unstarted, `0` ended, `1` playing, `2` paused, `3` buffering,
    /// `5` cued. `ended`/`cued` are both reported as [`VideoState::Paused`] because
    /// the companion API has no distinct value for them (the original collapsed
    /// them the same way when building its state object).
    pub const fn from_ytm_player_state(code: i32) -> Self {
        match code {
            1 => Self::Playing,
            2 | 0 | 5 => Self::Paused,
            3 => Self::Buffering,
            _ => Self::Unknown,
        }
    }

    /// `true` while audio is actually coming out of the device.
    pub const fn is_playing(self) -> bool {
        matches!(self, Self::Playing)
    }

    /// The string used by OS media integrations (`SMTC`/`MPRIS`/macOS Now Playing).
    ///
    /// Buffering deliberately reports `paused`, matching the original (spec §19).
    pub const fn media_playback_status(self) -> &'static str {
        match self {
            Self::Playing => "playing",
            Self::Paused | Self::Buffering => "paused",
            Self::Unknown => "stopped",
        }
    }
}

wire_enum! {
    /// Queue repeat mode. Wire values follow the companion API (spec §13.4).
    pub enum RepeatMode {
        /// Nothing known yet.
        Unknown = -1,
        /// Repeat off.
        None = 0,
        /// Repeat the whole queue.
        All = 1,
        /// Repeat the current track.
        One = 2,
    }
}

impl RepeatMode {
    /// `NONE → ALL → ONE → NONE`, the behaviour of the original `cycleRepeatMode`
    /// command. `Unknown` cycles to [`RepeatMode::None`] so a fresh front end can
    /// recover from a missing value.
    pub const fn cycle(self) -> Self {
        match self {
            Self::None | Self::Unknown => Self::All,
            Self::All => Self::One,
            Self::One => Self::None,
        }
    }

    /// The `"NONE" | "ALL" | "ONE"` string the page script's `repeatMode` command
    /// accepts.
    pub const fn as_remote_arg(self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::One => "ONE",
            Self::None | Self::Unknown => "NONE",
        }
    }

    /// The string used by OS media integrations. `Unknown` behaves like `None`.
    pub const fn media_loop_status(self) -> &'static str {
        match self {
            Self::All => "playlist",
            Self::One => "track",
            Self::None | Self::Unknown => "none",
        }
    }
}

wire_enum! {
    /// Like/dislike state of the current track. Wire values per spec §13.4.
    pub enum LikeStatus {
        /// Nothing known yet.
        Unknown = -1,
        /// Disliked.
        Dislike = 0,
        /// Neither liked nor disliked (YTM calls this `INDIFFERENT`).
        Indifferent = 1,
        /// Liked.
        Like = 2,
    }
}

impl LikeStatus {
    /// Parses YouTube Music's own strings (`LIKE`, `DISLIKE`, `INDIFFERENT`).
    ///
    /// Anything else becomes [`LikeStatus::Unknown`]; the original treated a
    /// failed read the same way (it returned `null`, which callers coerced to
    /// `"UNKNOWN"`).
    pub fn from_ytm_str(value: &str) -> Self {
        match value.trim().to_ascii_uppercase().as_str() {
            "LIKE" => Self::Like,
            "DISLIKE" => Self::Dislike,
            "INDIFFERENT" => Self::Indifferent,
            _ => Self::Unknown,
        }
    }

    /// `true` when the track is liked.
    pub const fn is_liked(self) -> bool {
        matches!(self, Self::Like)
    }
}

wire_enum! {
    /// What kind of video the current track is. Wire values per spec §13.4.
    pub enum VideoType {
        /// Nothing known yet.
        Unknown = -1,
        /// Audio-only track.
        MusicAudio = 0,
        /// Music video.
        MusicVideo = 1,
        /// User-uploaded track.
        MusicUploaded = 2,
        /// Podcast episode.
        PodcastEpisode = 3,
    }
}

/// Maps YouTube Music's `musicVideoType` value to the wire [`VideoType`] (F417).
///
/// `OMV` and `UGC` are both music videos; `PRIVATELY_OWNED_TRACK` is a user-uploaded
/// track (`MusicUploaded`). Both the short (`UGC`) and long
/// (`MUSIC_VIDEO_TYPE_UGC`) spellings are accepted, case-insensitively.
pub fn music_video_type(raw: &str) -> VideoType {
    match raw.trim().to_ascii_uppercase().as_str() {
        "ATV" | "MUSIC_VIDEO_TYPE_ATV" => VideoType::MusicAudio,
        "OMV" | "MUSIC_VIDEO_TYPE_OMV" | "UGC" | "MUSIC_VIDEO_TYPE_UGC" => VideoType::MusicVideo,
        "PRIVATELY_OWNED_TRACK" | "MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK" => {
            VideoType::MusicUploaded
        }
        "PODCAST_EPISODE" | "MUSIC_VIDEO_TYPE_PODCAST_EPISODE" => VideoType::PodcastEpisode,
        _ => VideoType::Unknown,
    }
}

/// Owned, UI-neutral rectangle used for window bounds persistence.
///
/// Mirrors the original `{x, y, width, height}` object stored in `state.*Bounds`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    /// Left edge in physical pixels.
    pub x: i32,
    /// Top edge in physical pixels.
    pub y: i32,
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
}

/// One image variant of a thumbnail set, as YouTube Music reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumbnail {
    /// Absolute URL of the image.
    pub url: String,
    /// Pixel width, `0` when unknown.
    pub width: u32,
    /// Pixel height, `0` when unknown.
    pub height: u32,
}

impl Thumbnail {
    /// Builds a thumbnail with the given URL and no known dimensions.
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), width: 0, height: 0 }
    }

    /// The best (largest area) URL in a thumbnail set, if any.
    ///
    /// Used by the OS media integrations, which want "the highest-res url"
    /// (spec §19), and by Discord presence.
    pub fn best_url(thumbnails: &[Thumbnail]) -> Option<&str> {
        thumbnails
            .iter()
            .max_by_key(|t| u64::from(t.width) * u64::from(t.height))
            .map(|t| t.url.as_str())
    }
}

/// Album reference for the current track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Album {
    /// YouTube Music browse id of the album.
    pub id: String,
    /// Human-readable album name.
    pub text: String,
}

/// The currently loaded track.
///
/// Field names mirror the companion API's `video` object (spec §13.4) because
/// external clients depend on them; keep them verbatim when serialising.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    /// Video id (`watch?v=` parameter value).
    pub id: String,
    /// Track title.
    pub title: String,
    /// Artist / channel display name.
    pub author: String,
    /// Channel id of the artist.
    pub channel_id: String,
    /// Album the track belongs to, when known.
    pub album: Option<Album>,
    /// Convenience mirror of `album.id` for clients that only want the id.
    pub album_id: Option<String>,
    /// Current like status.
    pub like_status: LikeStatus,
    /// Available thumbnail sizes.
    pub thumbnails: Vec<Thumbnail>,
    /// Track length in seconds (`0` for live streams).
    pub duration_seconds: u32,
    /// `true` for live streams.
    pub is_live: bool,
    /// What kind of video this is.
    pub video_type: VideoType,
    /// Whether the metadata came from the queue item rather than the bare player
    /// response. The OS integrations and Discord only push rich presence when this
    /// is `true` (spec §19, §14.2).
    pub metadata_filled: bool,
    /// Set for a known podcast episode: the show's name, empty when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub podcast: Option<String>,
}

impl Track {
    /// A placeholder track with the given id and no other metadata.
    pub fn placeholder(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: String::new(),
            author: String::new(),
            channel_id: String::new(),
            album: None,
            album_id: None,
            like_status: LikeStatus::Unknown,
            thumbnails: Vec::new(),
            duration_seconds: 0,
            is_live: false,
            video_type: VideoType::Unknown,
            metadata_filled: false,
            podcast: None,
        }
    }

    /// The highest-resolution thumbnail URL, if any.
    pub fn best_thumbnail(&self) -> Option<&str> {
        Thumbnail::best_url(&self.thumbnails)
    }
}

/// One entry of the playback queue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    /// Video id of the item.
    pub video_id: String,
    /// Title of the item.
    pub title: String,
    /// Artist of the item.
    pub author: String,
    /// Length in seconds.
    pub duration: u32,
    /// Whether YouTube Music marks this item as the selected one.
    pub selected: bool,
    /// Thumbnail set for the item.
    pub thumbnails: Vec<Thumbnail>,
    /// "Counterparts" (alternate versions) YTM attaches to an item, when present.
    pub counterparts: Option<Vec<QueueItem>>,
    /// Set for a known podcast episode: the show's name, empty when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub podcast: Option<String>,
}

impl QueueItem {
    /// A minimal queue item.
    pub fn new(video_id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            video_id: video_id.into(),
            title: title.into(),
            author: String::new(),
            duration: 0,
            selected: false,
            thumbnails: Vec::new(),
            counterparts: None,
            podcast: None,
        }
    }
}

/// The playback queue.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Queue {
    /// Explicitly queued items.
    pub items: Vec<QueueItem>,
    /// Auto-generated "up next" items (the automix / radio tail).
    pub automix_items: Vec<QueueItem>,
    /// Index of the playing item within `items`.
    pub selected_item_index: usize,
    /// Whether autoplay of the automix is on.
    pub autoplay: bool,
    /// Whether the automix is still being generated.
    pub is_generating: bool,
    /// Whether the queue is infinite (radio).
    pub is_infinite: bool,
    /// Whether shuffle is on.
    pub shuffle_enabled: bool,
    /// Repeat mode.
    pub repeat_mode: RepeatMode,
}

impl Queue {
    /// Total number of playable entries (explicit + automix).
    pub fn len(&self) -> usize {
        self.items.len() + self.automix_items.len()
    }

    /// `true` when there is nothing queued.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Resolves a command index.
    ///
    /// Indices at or beyond `items.len()` address the automix tail, which is what
    /// the original's `playQueueIndex` did by subtracting `items.length`. Returns
    /// `None` when the index is out of range for both lists, replacing the
    /// original's silent `undefined` dereference.
    pub fn item_at(&self, index: usize) -> Option<&QueueItem> {
        if index < self.items.len() {
            self.items.get(index)
        } else {
            self.automix_items.get(index - self.items.len())
        }
    }

    /// Maximum index accepted by [`Queue::item_at`]; `None` for an empty queue.
    pub fn last_index(&self) -> Option<usize> {
        self.len().checked_sub(1)
    }
}

/// The buffered time range of the current stream, in seconds.
///
/// The player host reports the furthest buffered point; the UI clamps far seeks to
/// it instead of lying about the target position.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BufferedRange {
    /// Start of the buffered range in seconds.
    pub start: f64,
    /// End of the furthest buffered range in seconds.
    pub end: f64,
}

impl BufferedRange {
    /// Builds a buffered range.
    pub const fn new(start: f64, end: f64) -> Self {
        Self { start, end }
    }

    /// Whether `position` lies inside the buffered range.
    pub fn contains(&self, position: f64) -> bool {
        position >= self.start && position <= self.end
    }
}

/// Everything the app knows about the player.
///
/// This is the value broadcast on `playerStateStore:stateChanged`, returned by
/// `playerStateStore:getState`, transformed into the companion API's `/state`
/// document and fed to every OS integration. It is cheap to clone when the track
/// and queue are `Arc`-shared by the caller; correctness never depends on that.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerState {
    /// Playback state of the current track.
    pub track_state: VideoState,
    /// Position within the current track, in seconds (fractional).
    pub video_progress: f64,
    /// Output volume, 0–100.
    pub volume: u8,
    /// Whether output is muted.
    pub muted: bool,
    /// Whether an advert is currently playing.
    pub ad_playing: bool,
    /// The current queue, `None` before the first hook report.
    pub queue: Option<Queue>,
    /// The current track, `None` when nothing is loaded.
    pub track: Option<Track>,
    /// The known source playback was started from, when there is one.
    ///
    /// For a generated radio queue this is the queue's id; after queuing an album or
    /// playlist it is that item's id; a single track added with Play Next leaves it
    /// `None`. It does not reliably mean the current video belongs to that playlist.
    pub playlist_id: Option<String>,
    /// Buffered range of the current stream, when known.
    #[serde(default)]
    pub buffered_range: Option<BufferedRange>,
    /// A song that should play is waiting for data; `track_state` is then
    /// `Buffering`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stalled: bool,
}

impl PlayerState {
    /// `true` when a track is loaded.
    pub fn has_track(&self) -> bool {
        self.track.is_some()
    }

    /// End of the buffered range, when known.
    pub fn buffered_end(&self) -> Option<f64> {
        self.buffered_range.map(|range| range.end)
    }

    /// Clamps a seek target to the buffered range when one is known.
    ///
    /// Negative/non-finite values are returned unchanged so the caller can reject
    /// them; a target beyond the buffered end is clamped to `end`.
    pub fn clamp_seek(&self, target: f64) -> f64 {
        if !target.is_finite() || target < 0.0 {
            return target;
        }
        match self.buffered_range {
            Some(range) if range.end > range.start => target.min(range.end),
            _ => target,
        }
    }

    /// Volume as a `0.0..=1.0` fraction, for OS integrations that expect that.
    pub fn volume_ratio(&self) -> f64 {
        f64::from(self.volume) / 100.0
    }

    /// Progress clamped to `0.0..=duration`, mirroring the original's timeline push
    /// (spec §19). Returns `0.0` when nothing is loaded or the duration is zero.
    pub fn clamped_progress(&self) -> f64 {
        match &self.track {
            Some(track) if track.duration_seconds > 0 => {
                self.video_progress.clamp(0.0, f64::from(track.duration_seconds))
            }
            _ => 0.0,
        }
    }

    /// Fraction of the track played, `0.0..=1.0`, for taskbar progress.
    pub fn progress_fraction(&self) -> f64 {
        match &self.track {
            Some(track) if track.duration_seconds > 0 => {
                (self.video_progress / f64::from(track.duration_seconds)).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_values_are_pinned() {
        assert_eq!(VideoState::Unknown.as_i8(), -1);
        assert_eq!(VideoState::Paused.as_i8(), 0);
        assert_eq!(VideoState::Playing.as_i8(), 1);
        assert_eq!(VideoState::Buffering.as_i8(), 2);

        assert_eq!(RepeatMode::Unknown.as_i8(), -1);
        assert_eq!(RepeatMode::None.as_i8(), 0);
        assert_eq!(RepeatMode::All.as_i8(), 1);
        assert_eq!(RepeatMode::One.as_i8(), 2);

        assert_eq!(LikeStatus::Unknown.as_i8(), -1);
        assert_eq!(LikeStatus::Dislike.as_i8(), 0);
        assert_eq!(LikeStatus::Indifferent.as_i8(), 1);
        assert_eq!(LikeStatus::Like.as_i8(), 2);

        assert_eq!(VideoType::Unknown.as_i8(), -1);
        assert_eq!(VideoType::MusicAudio.as_i8(), 0);
        assert_eq!(VideoType::MusicVideo.as_i8(), 1);
        assert_eq!(VideoType::MusicUploaded.as_i8(), 2);
        assert_eq!(VideoType::PodcastEpisode.as_i8(), 3);
    }

    #[test]
    fn unknown_wire_values_degrade_instead_of_failing() {
        assert_eq!(VideoState::from_i8(42), VideoState::Unknown);
        assert_eq!(RepeatMode::from_i8(-7), RepeatMode::Unknown);
        assert_eq!(LikeStatus::from_i8(9), LikeStatus::Unknown);
        assert_eq!(VideoType::from_i8(4), VideoType::Unknown);
    }

    #[test]
    fn enums_serialize_as_numbers() {
        let mut map = serde_json::Map::new();
        map.insert("track".into(), serde_json::to_value(VideoState::Playing).unwrap());
        assert_eq!(serde_json::Value::Object(map)["track"], serde_json::json!(1));
        let back: VideoState = serde_json::from_value(serde_json::json!(2)).unwrap();
        assert_eq!(back, VideoState::Buffering);
    }

    #[test]
    fn ytm_player_state_mapping() {
        // -1 unstarted, 0 ended, 1 playing, 2 paused, 3 buffering, 5 cued
        assert_eq!(VideoState::from_ytm_player_state(-1), VideoState::Unknown);
        assert_eq!(VideoState::from_ytm_player_state(0), VideoState::Paused);
        assert_eq!(VideoState::from_ytm_player_state(1), VideoState::Playing);
        assert_eq!(VideoState::from_ytm_player_state(2), VideoState::Paused);
        assert_eq!(VideoState::from_ytm_player_state(3), VideoState::Buffering);
        assert_eq!(VideoState::from_ytm_player_state(5), VideoState::Paused);
        assert_eq!(VideoState::from_ytm_player_state(99), VideoState::Unknown);
    }

    #[test]
    fn repeat_cycles_and_maps_to_remote_args() {
        assert_eq!(RepeatMode::None.cycle(), RepeatMode::All);
        assert_eq!(RepeatMode::All.cycle(), RepeatMode::One);
        assert_eq!(RepeatMode::One.cycle(), RepeatMode::None);
        assert_eq!(RepeatMode::Unknown.cycle(), RepeatMode::All);

        assert_eq!(RepeatMode::None.as_remote_arg(), "NONE");
        assert_eq!(RepeatMode::All.as_remote_arg(), "ALL");
        assert_eq!(RepeatMode::One.as_remote_arg(), "ONE");
        assert_eq!(RepeatMode::Unknown.as_remote_arg(), "NONE");

        assert_eq!(RepeatMode::Unknown.media_loop_status(), "none");
        assert_eq!(RepeatMode::All.media_loop_status(), "playlist");
        assert_eq!(RepeatMode::One.media_loop_status(), "track");
    }

    #[test]
    fn media_status_strings() {
        assert_eq!(VideoState::Playing.media_playback_status(), "playing");
        assert_eq!(VideoState::Paused.media_playback_status(), "paused");
        assert_eq!(VideoState::Buffering.media_playback_status(), "paused");
        assert_eq!(VideoState::Unknown.media_playback_status(), "stopped");
    }

    fn sample_track() -> Track {
        let mut track = Track::placeholder("abc123");
        track.title = "Title".into();
        track.author = "Artist".into();
        track.duration_seconds = 200;
        track.thumbnails = vec![
            Thumbnail { url: "small".into(), width: 60, height: 60 },
            Thumbnail { url: "big".into(), width: 544, height: 544 },
            Thumbnail { url: "unknown".into(), width: 0, height: 0 },
        ];
        track
    }

    #[test]
    fn best_thumbnail_picks_largest_area() {
        let track = sample_track();
        assert_eq!(track.best_thumbnail(), Some("big"));
    }

    #[test]
    fn best_thumbnail_handles_empty() {
        assert_eq!(Thumbnail::best_url(&[]), None);
    }

    #[test]
    fn queue_index_resolves_into_automix() {
        let queue = Queue {
            items: vec![QueueItem::new("a", "A"), QueueItem::new("b", "B")],
            automix_items: vec![QueueItem::new("c", "C")],
            ..Queue::default()
        };
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.last_index(), Some(2));
        assert_eq!(queue.item_at(0).map(|i| i.video_id.as_str()), Some("a"));
        assert_eq!(queue.item_at(2).map(|i| i.video_id.as_str()), Some("c"));
        assert_eq!(queue.item_at(3), None);
        assert!(!queue.is_empty());
        assert!(Queue::default().is_empty());
        assert_eq!(Queue::default().last_index(), None);
    }

    #[test]
    fn player_state_progress_helpers() {
        let mut state = PlayerState::default();
        assert_eq!(state.clamped_progress(), 0.0);
        assert_eq!(state.progress_fraction(), 0.0);
        assert!(!state.has_track());

        state.track = Some(sample_track());
        state.video_progress = 250.0;
        state.volume = 40;
        assert!(state.has_track());
        assert_eq!(state.clamped_progress(), 200.0);
        assert_eq!(state.progress_fraction(), 1.0);
        assert!((state.volume_ratio() - 0.4).abs() < f64::EPSILON);

        state.video_progress = -5.0;
        assert_eq!(state.clamped_progress(), 0.0);
        state.video_progress = 50.0;
        assert_eq!(state.progress_fraction(), 0.25);
    }

    #[test]
    fn track_serialises_with_camel_case_wire_names() {
        let json = serde_json::to_value(sample_track()).unwrap();
        assert_eq!(json["likeStatus"], serde_json::json!(-1));
        assert_eq!(json["durationSeconds"], serde_json::json!(200));
        assert_eq!(json["metadataFilled"], serde_json::json!(false));
        assert_eq!(json["videoType"], serde_json::json!(-1));
        assert_eq!(json["album"], serde_json::Value::Null);
    }

    #[test]
    fn player_state_round_trips_through_json() {
        let state = PlayerState {
            track: Some(sample_track()),
            queue: Some(Queue { items: vec![QueueItem::new("a", "A")], ..Queue::default() }),
            playlist_id: Some("PL1".into()),
            ..PlayerState::default()
        };
        let json = serde_json::to_string(&state).unwrap();
        let back: PlayerState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
    }

    #[test]
    fn like_status_strings() {
        assert_eq!(LikeStatus::from_ytm_str("LIKE"), LikeStatus::Like);
        assert_eq!(LikeStatus::from_ytm_str(" dislike "), LikeStatus::Dislike);
        assert_eq!(LikeStatus::from_ytm_str("INDIFFERENT"), LikeStatus::Indifferent);
        assert_eq!(LikeStatus::from_ytm_str("nonsense"), LikeStatus::Unknown);
        assert!(LikeStatus::Like.is_liked());
        assert!(!LikeStatus::Indifferent.is_liked());
    }
}
