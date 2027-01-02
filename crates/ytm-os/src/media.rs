//! Now-playing metadata and transport controls (spec §19, F316–F319).
//!
//! Three OS services, one contract:
//!
//! | Platform | Service | Backend |
//! | --- | --- | --- |
//! | Linux | `org.mpris.MediaPlayer2` on the session bus | [`crate::linux::mpris`] |
//! | Windows | System Media Transport Controls | [`crate::windows_impl::smtc`] |
//! | macOS | MediaPlayer framework (Now Playing + remote commands) | [`crate::macos::now_playing`] |
//!
//! Everything in this module is the *platform-neutral* half: the snapshot that is pushed,
//! and the translation of an OS control back into a [`MediaControl`] that the front end
//! turns into a [`Command`]. That translation is the part the original got subtly wrong in
//! three places, all reproduced on purpose and each with a test:
//!
//! * `Buffering` reports `paused`, not `buffering` (§19);
//! * a *relative* seek that lands past the end of the track becomes `next`, not a seek to
//!   the end;
//! * a seek before the start clamps to `0`, and a seek without a loaded video is dropped.

use ytm_core::{Command, CoreError, PlayerState, RepeatMode, Track, VideoState};

use crate::RequestSink;

/// The identity the OS sees: the MPRIS bus name and the readable identity.
pub const MPRIS_SERVICE_NAME: &str = ytm_core::identity::MPRIS_SERVICE_NAME;
/// The MPRIS object path (fixed by the spec: one instance, one player).
pub const MPRIS_OBJECT_PATH: &str = ytm_core::identity::MPRIS_OBJECT_PATH;
/// Human-readable name shown by `playerctl`, shells and Bluetooth UIs.
pub const IDENTITY: &str = ytm_core::identity::DISPLAY_NAME;

/// Everything the OS media service needs to know, computed from a [`PlayerState`].
///
/// `None` means "that field is unknown"; the backends omit unknown fields rather than
/// clearing them, which is what keeps the OS from flashing an empty title between tracks.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaSnapshot {
    /// `false` when nothing is loaded: the service should report `stopped`.
    pub has_track: bool,
    /// Track title.
    pub title: Option<String>,
    /// Artist, as a single-element list (§19 pushes `artist: [author]`).
    pub artists: Vec<String>,
    /// Track id (`videoDetails.id`).
    pub track_id: Option<String>,
    /// `"playing"`, `"paused"` or `"stopped"` ([`VideoState::media_playback_status`]).
    pub playback_status: &'static str,
    /// Stalled: Windows shows it as `Changing`, the others as `paused`.
    pub waiting: bool,
    /// Highest-resolution artwork URL.
    pub artwork_url: Option<String>,
    /// Album name, only when the track has one (§19: "only when non-null").
    pub album: Option<String>,
    /// Track length in seconds.
    pub duration_seconds: u32,
    /// Position in seconds, clamped to `0..=duration` (§19).
    pub position_seconds: f64,
    /// Volume as a `0.0..=1.0` fraction; MPRIS and Now Playing both want that, SMTC
    /// wants it unchanged as well (the original's ×100 was a *Linux* quirk of `xosms`,
    /// which we do not inherit — see D-021).
    pub volume_ratio: f64,
    /// Whether shuffle is on; `None` when no queue is known.
    pub shuffle: Option<bool>,
    /// The loop status string (`"none"`, `"playlist"`, `"track"`).
    pub loop_status: Option<&'static str>,
}

impl MediaSnapshot {
    /// Computes the snapshot for a player state.
    pub fn from_player_state(state: &PlayerState) -> Self {
        let Some(track) = state.track.as_ref() else {
            return Self {
                has_track: false,
                title: None,
                artists: Vec::new(),
                track_id: None,
                playback_status: VideoState::Unknown.media_playback_status(),
                waiting: false,
                artwork_url: None,
                album: None,
                duration_seconds: 0,
                position_seconds: 0.0,
                volume_ratio: state.volume_ratio(),
                shuffle: state.queue.as_ref().map(|queue| queue.shuffle_enabled),
                loop_status: state
                    .queue
                    .as_ref()
                    .map(|queue| queue.repeat_mode.media_loop_status()),
            };
        };
        Self {
            has_track: true,
            title: Some(track.title.clone()),
            artists: if track.author.is_empty() { Vec::new() } else { vec![track.author.clone()] },
            track_id: Some(track.id.clone()),
            playback_status: state.track_state.media_playback_status(),
            waiting: state.stalled,
            artwork_url: track.best_thumbnail().map(str::to_string),
            album: track.album.as_ref().map(|album| album.text.clone()),
            duration_seconds: track.duration_seconds,
            position_seconds: state.clamped_progress(),
            volume_ratio: state.volume_ratio(),
            shuffle: state.queue.as_ref().map(|queue| queue.shuffle_enabled),
            loop_status: state.queue.as_ref().map(|queue| queue.repeat_mode.media_loop_status()),
        }
    }

    /// Whether the metadata is worth pushing at all.
    ///
    /// The original only pushed when `videoDetails` *and* `hasFullMetadata` were set
    /// (§19), so a bare id from the hook did not put an empty row in the OS. `stopped`
    /// is still pushed for "no video" through [`MediaSnapshot::is_stopped`].
    pub fn is_pushable(track: Option<&Track>) -> bool {
        track.is_some_and(|track| track.metadata_filled && !track.title.is_empty())
    }

    /// Whether the OS should show this player as stopped.
    pub const fn is_stopped(&self) -> bool {
        !self.has_track
    }

    /// MPRIS `Metadata` pairs, in the order `playerctl` prints them.
    pub fn mpris_metadata(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        if let Some(id) = &self.track_id {
            pairs.push(("mpris:trackid", format!("/app/vyro/track/{id}")));
        }
        if let Some(title) = &self.title {
            pairs.push(("xesam:title", title.clone()));
        }
        if !self.artists.is_empty() {
            pairs.push(("xesam:artist", self.artists.join(", ")));
        }
        if let Some(album) = &self.album {
            pairs.push(("xesam:album", album.clone()));
        }
        if let Some(url) = &self.artwork_url {
            pairs.push(("mpris:artUrl", url.clone()));
        }
        if self.duration_seconds > 0 {
            pairs
                .push(("mpris:length", (u64::from(self.duration_seconds) * 1_000_000).to_string()));
        }
        pairs
    }

    /// Whether a push would change anything the OS shows.
    ///
    /// The original did per-field dirty checks and one `update()`; comparing the whole
    /// snapshot is the same thing with fewer places to forget a field.
    pub fn differs_from(&self, previous: &Self) -> bool {
        self != previous
    }
}

/// A transport control pressed on the OS media surface.
///
/// Deliberately *not* [`Command`]: `Stop` and `SeekBy` have no one-to-one command, and the
/// mapping needs the current position (see [`MediaControl::to_commands`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaControl {
    /// Play/pause toggle.
    PlayPause,
    /// Explicit play.
    Play,
    /// Explicit pause.
    Pause,
    /// Stop. The original sent `pause` (§19).
    Stop,
    /// Next track.
    Next,
    /// Previous track.
    Previous,
    /// Absolute seek to a position in seconds.
    SeekTo(f64),
    /// Relative seek in seconds (MPRIS `Seek`, Now Playing change playback position).
    SeekBy(f64),
    /// Set volume, `0.0..=1.0`.
    SetVolume(f64),
    /// The loop mode was changed on the OS side.
    SetLoop(RepeatMode),
    /// Shuffle was toggled on the OS side.
    ToggleShuffle,
    /// Shuffle was explicitly enabled/disabled on the OS side (SMTC).
    SetShuffle(bool),
}

/// What a [`MediaControl`] turns into, plus whether it was usable at all.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaOutcome {
    /// Send this command.
    Command(Command),
    /// Send several, in order (a relative seek past the end becomes `next`).
    Commands(Vec<Command>),
    /// Nothing to do: no video, or the argument was out of range.
    Ignored(&'static str),
}

impl MediaControl {
    /// Translates a control into player commands, given the current state.
    ///
    /// This is the whole callback surface of the original's `MediaPlayer`, and every
    /// branch is pinned by a test:
    ///
    /// * `playpause` → `playPause`, `play` → `play`, `pause` → `pause`, `stop` → `pause`,
    ///   `next` → `next`, `previous` → `previous`;
    /// * absolute seek: only with a video and `0 <= position <= duration`;
    /// * relative seek: `newProgress = videoProgress + seek`, clamped at `0`; past the
    ///   duration it becomes `next` ("behaviour aligns with MPRIS documentation").
    pub fn to_commands(self, state: &PlayerState) -> MediaOutcome {
        let track = state.track.as_ref();
        match self {
            MediaControl::PlayPause => MediaOutcome::Command(Command::PlayPause),
            // A stalled song is not shown as playing, so a play/pause key, headset
            // or flyout may send Play; it pauses, as on a playing song. Once
            // paused it is no longer stalled, and the next Play resumes.
            MediaControl::Play if state.stalled => MediaOutcome::Command(Command::Pause),
            MediaControl::Play => MediaOutcome::Command(Command::Play),
            MediaControl::Pause | MediaControl::Stop => MediaOutcome::Command(Command::Pause),
            MediaControl::Next => MediaOutcome::Command(Command::Next),
            MediaControl::Previous => MediaOutcome::Command(Command::Previous),
            MediaControl::ToggleShuffle => MediaOutcome::Command(Command::Shuffle),
            MediaControl::SetShuffle(enabled) => {
                let current = state.queue.as_ref().is_some_and(|queue| queue.shuffle_enabled);
                if current == enabled {
                    MediaOutcome::Ignored("shuffle already matches the requested state")
                } else {
                    MediaOutcome::Command(Command::Shuffle)
                }
            }
            MediaControl::SetLoop(mode) => MediaOutcome::Command(Command::RepeatMode(mode)),
            MediaControl::SeekTo(position) => {
                let Some(track) = track else {
                    return MediaOutcome::Ignored("no track loaded");
                };
                if !position.is_finite() || position < 0.0 {
                    return MediaOutcome::Ignored("seek position out of range");
                }
                if position > f64::from(track.duration_seconds) {
                    return MediaOutcome::Ignored("seek past the end of the track");
                }
                MediaOutcome::Command(Command::SeekTo(position))
            }
            MediaControl::SeekBy(delta) => {
                let Some(track) = track else {
                    return MediaOutcome::Ignored("no track loaded");
                };
                if !delta.is_finite() {
                    return MediaOutcome::Ignored("seek delta is not a number");
                }
                let target = (state.video_progress + delta).max(0.0);
                if target > f64::from(track.duration_seconds) {
                    MediaOutcome::Command(Command::Next)
                } else {
                    MediaOutcome::Command(Command::SeekTo(target))
                }
            }
            MediaControl::SetVolume(ratio) => {
                if !ratio.is_finite() || ratio < 0.0 {
                    return MediaOutcome::Ignored("volume out of range");
                }
                // MPRIS allows exactly 1.0 as "no amplification"; anything above is not
                // something the player can honour.
                let clamped = ratio.min(1.0);
                let percent = (clamped * 100.0).round() as u8;
                MediaOutcome::Command(Command::SetVolume(percent))
            }
        }
    }

    /// The control equivalent to a one-shot command, if there is one.
    ///
    /// Used by the tray and taskbar buttons, which produce commands but report through the
    /// same [`OsRequest::Media`] channel as an OS media key. Only the six transport
    /// commands have a control; the rest return `None`, because there is no media key for
    /// "like this track" and pretending there is would surprise a caller.
    pub fn from_command(command: &Command) -> Option<Self> {
        Some(match command {
            Command::PlayPause => MediaControl::PlayPause,
            Command::Play => MediaControl::Play,
            Command::Pause => MediaControl::Pause,
            Command::Next => MediaControl::Next,
            Command::Previous => MediaControl::Previous,
            Command::Shuffle => MediaControl::ToggleShuffle,
            _ => return None,
        })
    }

    /// The single command for a control, when there is exactly one.
    pub fn to_command(self, state: &PlayerState) -> Option<Command> {
        match self.to_commands(state) {
            MediaOutcome::Command(command) => Some(command),
            MediaOutcome::Commands(commands) => commands.into_iter().next(),
            MediaOutcome::Ignored(_) => None,
        }
    }
}

/// The MPRIS `LoopStatus` string → [`RepeatMode`], for a loop change reported by the OS.
pub fn repeat_mode_from_mpris(loop_status: &str) -> RepeatMode {
    match loop_status {
        "playlist" => RepeatMode::All,
        "track" => RepeatMode::One,
        _ => RepeatMode::None,
    }
}

/// Whether the media service is installed right now, so `install` stays idempotent.
static MEDIA_INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Creates the platform media service, publishing `snapshot` as its initial state.
///
/// Takes the whole configuration rather than a window handle because Windows' SMTC is
/// per-window; Linux and macOS ignore the extra field.
pub(crate) fn install(
    snapshot: &MediaSnapshot,
    window: Option<crate::NativeWindow>,
    sink: &RequestSink,
) -> Result<(), CoreError> {
    #[cfg(not(target_os = "windows"))]
    let _ = window;
    use std::sync::atomic::Ordering;
    if crate::switches::get().no_media_controls {
        return Ok(());
    }
    if MEDIA_INSTALLED.load(Ordering::Acquire) {
        #[cfg(target_os = "windows")]
        {
            // Re-bind if the main window handle changed; same-handle calls are a no-op.
            crate::windows_impl::smtc::install_for_window(snapshot, sink, window)?;
        }
        return update(snapshot);
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::mpris::install(snapshot, sink)?;
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::smtc::install_for_window(snapshot, sink, window)?;
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::now_playing::install(snapshot, sink)?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (snapshot, window, sink);
        return Err(CoreError::Unavailable("media service"));
    }
    MEDIA_INSTALLED.store(true, Ordering::Release);
    Ok(())
}

/// What the Windows media controls still need to be told.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MediaChanges {
    /// Title, artist, album or artwork (the artwork is fetched by Windows).
    pub metadata: bool,
    /// Playing, paused, repeat or shuffle.
    pub status: bool,
    /// Position and length.
    pub timeline: bool,
}

/// Longest the timeline goes without a refresh while it runs as expected.
const TIMELINE_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Compares `next` with what was last written, `age` ago.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn media_changes(
    written: Option<&MediaSnapshot>,
    age: std::time::Duration,
    next: &MediaSnapshot,
) -> MediaChanges {
    let Some(was) = written else {
        return MediaChanges { metadata: true, status: true, timeline: true };
    };
    let metadata = was.track_id != next.track_id
        || was.title != next.title
        || was.artists != next.artists
        || was.album != next.album
        || was.artwork_url != next.artwork_url;
    let status = was.playback_status != next.playback_status
        || was.waiting != next.waiting
        || was.shuffle != next.shuffle
        || was.loop_status != next.loop_status;
    let elapsed = if was.playback_status == "playing" { age.as_secs_f64() } else { 0.0 };
    let jumped = (next.position_seconds - was.position_seconds - elapsed).abs() > 2.0;
    let timeline = metadata
        || status
        || jumped
        || was.duration_seconds != next.duration_seconds
        || (age >= TIMELINE_EVERY && was.position_seconds != next.position_seconds);
    MediaChanges { metadata, status, timeline }
}

/// Pushes a new snapshot. A no-op when the service is not installed.
pub(crate) fn update(snapshot: &MediaSnapshot) -> Result<(), CoreError> {
    use std::sync::atomic::Ordering;
    if !MEDIA_INSTALLED.load(Ordering::Acquire) {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::mpris::update(snapshot)?;
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::smtc::update(snapshot)?;
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::now_playing::update(snapshot)?;
    }
    Ok(())
}

/// Removes the platform media service. Idempotent.
pub(crate) fn uninstall() -> Result<(), CoreError> {
    use std::sync::atomic::Ordering;
    if !MEDIA_INSTALLED.swap(false, Ordering::AcqRel) {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::mpris::uninstall();
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::smtc::uninstall();
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::now_playing::uninstall();
    }
    Ok(())
}

/// Whether the media service is installed. Exposed for the platform tests.
pub fn is_installed() -> bool {
    MEDIA_INSTALLED.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(test)]
mod stall_tests {
    use super::*;
    use ytm_core::{Track, VideoState};

    #[test]
    fn during_a_stall_either_button_pauses_and_the_next_play_resumes() {
        let mut state = PlayerState {
            track_state: VideoState::Buffering,
            stalled: true,
            ..PlayerState::default()
        };
        for press in [MediaControl::Play, MediaControl::Pause] {
            assert_eq!(press.to_commands(&state), MediaOutcome::Command(Command::Pause));
        }
        assert_eq!(
            MediaControl::PlayPause.to_commands(&state),
            MediaOutcome::Command(Command::PlayPause)
        );
        (state.track_state, state.stalled) = (VideoState::Paused, false);
        assert_eq!(MediaControl::Play.to_commands(&state), MediaOutcome::Command(Command::Play));
    }

    #[test]
    fn only_a_stall_is_waiting_and_it_is_written_to_the_controls() {
        let loading = PlayerState { track_state: VideoState::Buffering, ..PlayerState::default() };
        let mut track = Track::placeholder("vid1");
        track.title = "Song".into();
        let loading = PlayerState { track: Some(track), ..loading };
        let before = MediaSnapshot::from_player_state(&loading);
        let after =
            MediaSnapshot::from_player_state(&PlayerState { stalled: true, ..loading.clone() });
        assert!(!before.waiting && after.waiting);
        assert!(media_changes(Some(&before), std::time::Duration::ZERO, &after).status);
        assert!(!media_changes(Some(&after), std::time::Duration::ZERO, &after).status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::{Album, Thumbnail};

    fn playing_state() -> PlayerState {
        let mut track = Track::placeholder("vid1");
        track.title = "Song".into();
        track.author = "Artist".into();
        track.duration_seconds = 200;
        track.metadata_filled = true;
        track.album = Some(Album { id: "MPRE1".into(), text: "The Album".into() });
        track.thumbnails = vec![
            Thumbnail { url: "small.jpg".into(), width: 120, height: 120 },
            Thumbnail { url: "big.jpg".into(), width: 544, height: 544 },
        ];
        PlayerState {
            track_state: VideoState::Playing,
            video_progress: 42.5,
            volume: 55,
            track: Some(track),
            queue: Some(ytm_core::Queue {
                shuffle_enabled: true,
                repeat_mode: RepeatMode::One,
                ..ytm_core::Queue::default()
            }),
            ..PlayerState::default()
        }
    }

    #[test]
    fn snapshot_carries_every_field_the_spec_lists() {
        let snapshot = MediaSnapshot::from_player_state(&playing_state());
        assert!(snapshot.has_track);
        assert_eq!(snapshot.title.as_deref(), Some("Song"));
        assert_eq!(snapshot.artists, vec!["Artist".to_string()]);
        assert_eq!(snapshot.track_id.as_deref(), Some("vid1"));
        assert_eq!(snapshot.playback_status, "playing");
        assert_eq!(snapshot.artwork_url.as_deref(), Some("big.jpg"));
        assert_eq!(snapshot.album.as_deref(), Some("The Album"));
        assert_eq!(snapshot.duration_seconds, 200);
        assert_eq!(snapshot.position_seconds, 42.5);
        assert!((snapshot.volume_ratio - 0.55).abs() < 1e-9);
        assert_eq!(snapshot.shuffle, Some(true));
        assert_eq!(snapshot.loop_status, Some("track"));
    }

    #[test]
    fn buffering_reports_paused_and_unknown_reports_stopped() {
        let mut state = playing_state();
        state.track_state = VideoState::Buffering;
        assert_eq!(MediaSnapshot::from_player_state(&state).playback_status, "paused");
        state.track_state = VideoState::Paused;
        assert_eq!(MediaSnapshot::from_player_state(&state).playback_status, "paused");
        state.track_state = VideoState::Unknown;
        assert_eq!(MediaSnapshot::from_player_state(&state).playback_status, "stopped");
    }

    #[test]
    fn no_track_means_stopped_and_no_metadata() {
        let snapshot =
            MediaSnapshot::from_player_state(&PlayerState { volume: 10, ..PlayerState::default() });
        assert!(snapshot.is_stopped());
        assert!(!snapshot.has_track);
        assert_eq!(snapshot.playback_status, "stopped");
        assert!(snapshot.mpris_metadata().is_empty());
        assert_eq!(snapshot.artists, Vec::<String>::new());
        assert_eq!(snapshot.shuffle, None);
        assert_eq!(snapshot.loop_status, None);
    }

    #[test]
    fn an_empty_author_is_omitted_rather_than_pushed_as_blank() {
        let mut state = playing_state();
        state.track.as_mut().unwrap().author.clear();
        let snapshot = MediaSnapshot::from_player_state(&state);
        assert!(snapshot.artists.is_empty());
        assert!(!snapshot.mpris_metadata().iter().any(|(key, _)| *key == "xesam:artist"));
    }

    #[test]
    fn album_is_omitted_when_the_track_has_none() {
        let mut state = playing_state();
        state.track.as_mut().unwrap().album = None;
        let snapshot = MediaSnapshot::from_player_state(&state);
        assert_eq!(snapshot.album, None);
        assert!(!snapshot.mpris_metadata().iter().any(|(key, _)| *key == "xesam:album"));
    }

    #[test]
    fn mpris_metadata_is_the_dbus_dictionary_playerctl_shows() {
        let pairs = MediaSnapshot::from_player_state(&playing_state()).mpris_metadata();
        let keys: Vec<&str> = pairs.iter().map(|(key, _)| *key).collect();
        assert_eq!(
            keys,
            vec![
                "mpris:trackid",
                "xesam:title",
                "xesam:artist",
                "xesam:album",
                "mpris:artUrl",
                "mpris:length",
            ]
        );
        let length = pairs.iter().find(|(key, _)| *key == "mpris:length").unwrap();
        assert_eq!(length.1, "200000000");
    }

    #[test]
    fn pushing_the_same_state_twice_is_not_a_change() {
        let state = playing_state();
        let first = MediaSnapshot::from_player_state(&state);
        let second = MediaSnapshot::from_player_state(&state);
        assert!(!first.differs_from(&second));
        let mut moved = state.clone();
        moved.video_progress = 43.0;
        assert!(first.differs_from(&MediaSnapshot::from_player_state(&moved)));
    }

    #[test]
    fn only_full_metadata_is_pushable() {
        let state = playing_state();
        let track = state.track.as_ref().unwrap();
        assert!(MediaSnapshot::is_pushable(Some(track)));
        let mut bare = track.clone();
        bare.metadata_filled = false;
        assert!(!MediaSnapshot::is_pushable(Some(&bare)));
        let mut untitled = track.clone();
        untitled.title.clear();
        assert!(!MediaSnapshot::is_pushable(Some(&untitled)));
        assert!(!MediaSnapshot::is_pushable(None));
    }

    #[test]
    fn buttons_map_to_the_originals_commands() {
        let state = playing_state();
        let cases = [
            (MediaControl::PlayPause, Command::PlayPause),
            (MediaControl::Play, Command::Play),
            (MediaControl::Pause, Command::Pause),
            (MediaControl::Stop, Command::Pause),
            (MediaControl::Next, Command::Next),
            (MediaControl::Previous, Command::Previous),
            (MediaControl::ToggleShuffle, Command::Shuffle),
        ];
        for (control, command) in cases {
            assert_eq!(control.to_command(&state), Some(command), "{control:?}");
        }
        assert_eq!(
            MediaControl::SetLoop(RepeatMode::All).to_command(&state),
            Some(Command::RepeatMode(RepeatMode::All))
        );
        let mut shuffled = playing_state();
        shuffled.queue.as_mut().unwrap().shuffle_enabled = false;
        assert_eq!(MediaControl::SetShuffle(true).to_command(&shuffled), Some(Command::Shuffle));
        assert_eq!(MediaControl::SetShuffle(false).to_command(&shuffled), None);
        shuffled.queue.as_mut().unwrap().shuffle_enabled = true;
        assert_eq!(MediaControl::SetShuffle(false).to_command(&shuffled), Some(Command::Shuffle));
        assert_eq!(MediaControl::SetShuffle(true).to_command(&shuffled), None);
    }

    #[test]
    fn absolute_seek_is_bounded_by_the_duration() {
        let state = playing_state();
        assert_eq!(MediaControl::SeekTo(10.0).to_command(&state), Some(Command::SeekTo(10.0)));
        assert_eq!(MediaControl::SeekTo(200.0).to_command(&state), Some(Command::SeekTo(200.0)));
        assert_eq!(MediaControl::SeekTo(200.5).to_command(&state), None);
        assert_eq!(MediaControl::SeekTo(-1.0).to_command(&state), None);
        assert_eq!(MediaControl::SeekTo(f64::NAN).to_command(&state), None);
    }

    #[test]
    fn absolute_seek_without_a_video_is_dropped() {
        let state = PlayerState::default();
        assert_eq!(MediaControl::SeekTo(10.0).to_command(&state), None);
    }

    #[test]
    fn relative_seek_clamps_at_zero_and_skips_past_the_end() {
        let mut state = playing_state();
        state.video_progress = 5.0;
        assert_eq!(MediaControl::SeekBy(-30.0).to_command(&state), Some(Command::SeekTo(0.0)));
        state.video_progress = 100.0;
        assert_eq!(MediaControl::SeekBy(10.0).to_command(&state), Some(Command::SeekTo(110.0)));
        // Past the end: next, not a seek to the duration (MPRIS documentation behaviour).
        assert_eq!(MediaControl::SeekBy(500.0).to_command(&state), Some(Command::Next));
        assert_eq!(MediaControl::SeekBy(f64::INFINITY).to_command(&state), None);
    }

    #[test]
    fn volume_ratio_becomes_a_percentage() {
        let state = playing_state();
        assert_eq!(MediaControl::SetVolume(0.5).to_command(&state), Some(Command::SetVolume(50)));
        assert_eq!(MediaControl::SetVolume(1.0).to_command(&state), Some(Command::SetVolume(100)));
        // MPRIS allows > 1.0 ("amplification"); clamp instead of rejecting.
        assert_eq!(MediaControl::SetVolume(4.0).to_command(&state), Some(Command::SetVolume(100)));
        assert_eq!(MediaControl::SetVolume(-0.1).to_command(&state), None);
        assert_eq!(MediaControl::SetVolume(f64::NAN).to_command(&state), None);
    }

    #[test]
    fn loop_strings_round_trip() {
        assert_eq!(repeat_mode_from_mpris("none"), RepeatMode::None);
        assert_eq!(repeat_mode_from_mpris("playlist"), RepeatMode::All);
        assert_eq!(repeat_mode_from_mpris("track"), RepeatMode::One);
        assert_eq!(repeat_mode_from_mpris("nonsense"), RepeatMode::None);
        for mode in [RepeatMode::None, RepeatMode::All, RepeatMode::One] {
            assert_eq!(repeat_mode_from_mpris(mode.media_loop_status()), mode);
        }
    }

    #[test]
    fn ignored_controls_say_why() {
        let state = PlayerState::default();
        assert_eq!(
            MediaControl::SeekTo(1.0).to_commands(&state),
            MediaOutcome::Ignored("no track loaded")
        );
        let mut state = playing_state();
        state.video_progress = 10.0;
        assert_eq!(
            MediaControl::SeekBy(1000.0).to_commands(&state),
            MediaOutcome::Command(Command::Next)
        );
    }

    #[test]
    fn identity_strings_are_pinned() {
        assert_eq!(MPRIS_SERVICE_NAME, "org.mpris.MediaPlayer2.vyro");
        assert_eq!(MPRIS_OBJECT_PATH, "/org/mpris/MediaPlayer2");
        assert_eq!(IDENTITY, "Vyro");
    }
}

#[cfg(test)]
mod change_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_minute_of_playing_writes_the_timeline_rarely_and_the_title_once() {
        let state = ytm_core::PlayerState::default();
        let mut snapshot = MediaSnapshot::from_player_state(&state);
        snapshot.playback_status = "playing";
        let mut written: Option<(MediaSnapshot, u64)> = None;
        let (mut metadata, mut timeline) = (0, 0);
        // Two publishes a second.
        for tick in 0..120u64 {
            snapshot.position_seconds = tick as f64 / 2.0;
            let age = written
                .as_ref()
                .map_or(Duration::ZERO, |(_, at)| Duration::from_millis((tick - at) * 500));
            let changes = media_changes(written.as_ref().map(|(was, _)| was), age, &snapshot);
            metadata += usize::from(changes.metadata);
            timeline += usize::from(changes.timeline);
            if changes.timeline {
                written = Some((snapshot.clone(), tick));
            }
        }
        assert_eq!(metadata, 1);
        assert!(timeline <= 13, "{timeline}");
        // A seek is written at once.
        snapshot.position_seconds = 200.0;
        let was = written.as_ref().map(|(was, _)| was);
        assert!(media_changes(was, Duration::from_millis(500), &snapshot).timeline);
    }
}
