//! MPRIS on the session bus (spec §19, F316–F319).
//!
//! Exports `org.mpris.MediaPlayer2.vyro` at `/org/mpris/MediaPlayer2` with the two
//! interfaces every MPRIS client (`playerctl`, GNOME's media widget, KDE's media applet,
//! Bluetooth headsets) expects:
//!
//! * `org.mpris.MediaPlayer2` — identity and capabilities. `CanQuit` and `CanRaise` are
//!   `false`, because this crate does not own the windows and must not pretend it can
//!   raise or quit them behind the front end's back.
//! * `org.mpris.MediaPlayer2.Player` — playback status, loop/shuffle, metadata, volume,
//!   position and the transport methods.
//!
//! Every method that changes something becomes an [`crate::OsRequest::Media`] for the front
//! end to execute; nothing here calls the player directly. Property changes are announced
//! with `org.freedesktop.DBus.Properties.PropertiesChanged` so a widget updates without
//! polling.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ytm_core::CoreError;
use zbus::blocking::Connection;
use zbus::fdo::RequestNameFlags;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use crate::linux::{dbus_error, session_bus};
use crate::media::{
    IDENTITY, MPRIS_OBJECT_PATH, MPRIS_SERVICE_NAME, MediaControl, MediaSnapshot,
    repeat_mode_from_mpris,
};
use crate::{OsRequest, RequestSink};

/// The player interface name.
pub const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

/// The shared state both interfaces read.
#[derive(Debug)]
struct Shared {
    snapshot: Mutex<MediaSnapshot>,
    sink: RequestSink,
}

impl Shared {
    fn snapshot(&self) -> MediaSnapshot {
        self.snapshot.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn request(&self, control: MediaControl) {
        self.sink.push(OsRequest::Media(control));
    }
}

/// `org.mpris.MediaPlayer2` — identity and capabilities.
struct Root;

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    /// The application's identity.
    #[zbus(property)]
    fn identity(&self) -> String {
        IDENTITY.to_string()
    }

    /// The desktop entry name; the same string as the executable.
    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        crate::single_instance::APP_ID.to_string()
    }

    /// `false`: the front end owns quitting.
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    /// `false`: the front end owns window raising.
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    /// No track list is exposed.
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    /// Supported URI schemes: none (the player only plays YouTube Music).
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    /// Supported MIME types: none.
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }

    /// Raising is not supported; the call is accepted and ignored, as MPRIS allows.
    fn raise(&self) {}

    /// Quitting is not supported; MPRIS says the method must still exist.
    fn quit(&self) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported("CanQuit is false".into()))
    }
}

/// `org.mpris.MediaPlayer2.Player` — the interesting half.
struct Player {
    shared: Arc<Shared>,
}

/// `PlaybackStatus`: `Playing`, `Paused` or `Stopped` (MPRIS capitalisation).
fn mpris_playback_status(status: &str) -> &'static str {
    match status {
        "playing" => "Playing",
        "paused" => "Paused",
        _ => "Stopped",
    }
}

/// `LoopStatus`: `None`, `Playlist` or `Track`.
fn mpris_loop_status(loop_status: Option<&str>) -> &'static str {
    match loop_status {
        Some("playlist") => "Playlist",
        Some("track") => "Track",
        _ => "None",
    }
}

/// MPRIS `Metadata` as `a{sv}`.
fn mpris_metadata(snapshot: &MediaSnapshot) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();
    let mut insert = |key: &str, value: Value<'static>| {
        if let Ok(owned) = OwnedValue::try_from(value) {
            map.insert(key.to_string(), owned);
        }
    };
    if let Some(id) = &snapshot.track_id {
        // MPRIS requires an object path; ids are usually `[A-Za-z0-9_-]`, but a hostile one
        // is sanitised so a weird id cannot make the whole Metadata dictionary vanish.
        if let Ok(path) = ObjectPath::try_from(track_path(id)) {
            insert("mpris:trackid", Value::from(path));
        }
    }
    if let Some(title) = &snapshot.title {
        insert("xesam:title", Value::from(title.clone()));
    }
    if !snapshot.artists.is_empty() {
        insert("xesam:artist", Value::from(snapshot.artists.clone()));
    }
    if let Some(album) = &snapshot.album {
        insert("xesam:album", Value::from(album.clone()));
    }
    if let Some(url) = &snapshot.artwork_url {
        insert("mpris:artUrl", Value::from(url.clone()));
    }
    if snapshot.duration_seconds > 0 {
        insert("mpris:length", Value::from(i64::from(snapshot.duration_seconds) * 1_000_000));
    }
    map
}

/// The MPRIS track id object path for a video id.
fn track_path(id: &str) -> String {
    let mut safe = String::with_capacity(id.len());
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            safe.push(ch);
        } else {
            safe.push('_');
        }
    }
    if safe.is_empty() {
        safe.push_str("none");
    }
    format!("/app/vyro/track/{safe}")
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    /// `Playing`, `Paused` or `Stopped`.
    #[zbus(property)]
    fn playback_status(&self) -> String {
        mpris_playback_status(self.shared.snapshot().playback_status).to_string()
    }

    /// The loop mode; setting it sends `repeatMode`.
    #[zbus(property)]
    fn loop_status(&self) -> String {
        mpris_loop_status(self.shared.snapshot().loop_status).to_string()
    }

    #[zbus(property)]
    fn set_loop_status(&self, loop_status: String) {
        self.shared.request(MediaControl::SetLoop(repeat_mode_from_mpris(
            loop_status.to_ascii_lowercase().as_str(),
        )));
    }

    /// Playback rate; always 1.0 (the player has no speed control).
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    /// Shuffle; setting it toggles shuffle, exactly like the original's `shuffle` command.
    #[zbus(property)]
    fn shuffle(&self) -> bool {
        self.shared.snapshot().shuffle.unwrap_or(false)
    }

    #[zbus(property)]
    fn set_shuffle(&self, shuffle: bool) {
        let current = self.shared.snapshot().shuffle.unwrap_or(false);
        if current != shuffle {
            self.shared.request(MediaControl::ToggleShuffle);
        }
    }

    /// The metadata dictionary.
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        mpris_metadata(&self.shared.snapshot())
    }

    /// Volume as `0.0..=1.0` (the original's `xosms` divided by 100 on Linux).
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.shared.snapshot().volume_ratio
    }

    #[zbus(property)]
    fn set_volume(&self, volume: f64) {
        self.shared.request(MediaControl::SetVolume(volume));
    }

    /// Position in microseconds; MPRIS defines it as read-only on the bus.
    #[zbus(property)]
    fn position(&self) -> i64 {
        let snapshot = self.shared.snapshot();
        (snapshot.position_seconds.max(0.0) * 1_000_000.0).round() as i64
    }

    /// `1.0`.
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    /// `1.0`.
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    /// All buttons exist, as in the original (`nextButtonEnabled = true`, …).
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    /// See [`Player::can_go_next`].
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }

    /// See [`Player::can_go_next`].
    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    /// See [`Player::can_go_next`].
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    /// See [`Player::can_go_next`].
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }

    /// Always true: the front end is the one that acts on the commands.
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }

    /// Next track.
    fn next(&self) {
        self.shared.request(MediaControl::Next);
    }

    /// Previous track.
    fn previous(&self) {
        self.shared.request(MediaControl::Previous);
    }

    /// Pause.
    fn pause(&self) {
        self.shared.request(MediaControl::Pause);
    }

    /// Play/pause toggle.
    fn play_pause(&self) {
        self.shared.request(MediaControl::PlayPause);
    }

    /// Stop. The original sent `pause` (§19), not a stop command.
    fn stop(&self) {
        self.shared.request(MediaControl::Stop);
    }

    /// Play.
    fn play(&self) {
        self.shared.request(MediaControl::Play);
    }

    /// Relative seek in microseconds (MPRIS `Seek`); negative goes backwards.
    fn seek(&self, offset: i64) {
        self.shared.request(MediaControl::SeekBy(offset as f64 / 1_000_000.0));
    }

    /// Absolute seek in microseconds (MPRIS `SetPosition`). The track id argument is
    /// ignored, as most players do: the only track we have is the current one.
    fn set_position(&self, _track_id: ObjectPath<'_>, position: i64) {
        self.shared.request(MediaControl::SeekTo(position as f64 / 1_000_000.0));
    }

    /// Opening a URI is not supported: the player only plays YouTube Music.
    fn open_uri(&self, _uri: String) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported("OpenUri is not supported".into()))
    }
}

/// The running MPRIS server.
struct Server {
    connection: Connection,
    shared: Arc<Shared>,
}

static SERVER: Mutex<Option<Server>> = Mutex::new(None);

fn lock_server() -> MutexGuard<'static, Option<Server>> {
    SERVER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Exports the interfaces and claims the bus name.
pub(crate) fn install(snapshot: &MediaSnapshot, sink: &RequestSink) -> Result<(), CoreError> {
    let mut guard = lock_server();
    if guard.is_some() {
        return Ok(());
    }
    let connection = session_bus()?;
    let shared = Arc::new(Shared { snapshot: Mutex::new(snapshot.clone()), sink: sink.clone() });
    connection
        .object_server()
        .at(MPRIS_OBJECT_PATH, Root)
        .map_err(|error| dbus_error("MPRIS root interface", error))?;
    connection
        .object_server()
        .at(MPRIS_OBJECT_PATH, Player { shared: Arc::clone(&shared) })
        .map_err(|error| dbus_error("MPRIS player interface", error))?;
    let reply = connection
        .request_name_with_flags(MPRIS_SERVICE_NAME, RequestNameFlags::ReplaceExisting.into())
        .map_err(|error| dbus_error("MPRIS bus name", error))?;
    use zbus::fdo::RequestNameReply;
    if matches!(reply, RequestNameReply::InQueue | RequestNameReply::Exists) {
        return Err(CoreError::Integration(format!(
            "MPRIS bus name {MPRIS_SERVICE_NAME} is already owned ({reply})"
        )));
    }
    *guard = Some(Server { connection, shared });
    Ok(())
}

/// Pushes a new snapshot and emits `PropertiesChanged` for what changed.
pub(crate) fn update(snapshot: &MediaSnapshot) -> Result<(), CoreError> {
    let guard = lock_server();
    let Some(server) = guard.as_ref() else {
        return Ok(());
    };
    let previous = {
        let mut stored = server.shared.snapshot.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut *stored, snapshot.clone())
    };
    if !previous.differs_from(snapshot) {
        return Ok(());
    }
    let mut changed: HashMap<String, Value<'static>> = HashMap::new();
    if previous.playback_status != snapshot.playback_status {
        changed.insert(
            "PlaybackStatus".into(),
            Value::from(mpris_playback_status(snapshot.playback_status)),
        );
    }
    if previous.loop_status != snapshot.loop_status {
        changed.insert("LoopStatus".into(), Value::from(mpris_loop_status(snapshot.loop_status)));
    }
    if previous.shuffle != snapshot.shuffle {
        changed.insert("Shuffle".into(), Value::from(snapshot.shuffle.unwrap_or(false)));
    }
    if previous.volume_ratio != snapshot.volume_ratio {
        changed.insert("Volume".into(), Value::from(snapshot.volume_ratio));
    }
    let metadata_changed = previous.title != snapshot.title
        || previous.artists != snapshot.artists
        || previous.track_id != snapshot.track_id
        || previous.artwork_url != snapshot.artwork_url
        || previous.album != snapshot.album
        || previous.duration_seconds != snapshot.duration_seconds;
    if metadata_changed {
        let metadata: HashMap<String, OwnedValue> = mpris_metadata(snapshot);
        changed.insert("Metadata".into(), Value::from(metadata));
    }
    if changed.is_empty() {
        return Ok(());
    }
    server
        .connection
        .emit_signal(
            None::<&str>,
            MPRIS_OBJECT_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(PLAYER_INTERFACE, changed, Vec::<String>::new()),
        )
        .map_err(|error| dbus_error("MPRIS PropertiesChanged", error))
}

/// Releases the bus name and drops the interfaces. Idempotent.
pub(crate) fn uninstall() {
    if let Some(server) = lock_server().take() {
        let _ = server.connection.release_name(MPRIS_SERVICE_NAME);
    }
}

/// Silence the unused-import warning for `SignalEmitter` on the blocking interface path.
#[allow(dead_code)]
type Emitter = SignalEmitter<'static>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_status_uses_the_mpris_capitalisation() {
        assert_eq!(mpris_playback_status("playing"), "Playing");
        assert_eq!(mpris_playback_status("paused"), "Paused");
        assert_eq!(mpris_playback_status("stopped"), "Stopped");
        assert_eq!(mpris_playback_status("anything else"), "Stopped");
    }

    #[test]
    fn loop_status_uses_the_mpris_strings() {
        assert_eq!(mpris_loop_status(Some("none")), "None");
        assert_eq!(mpris_loop_status(Some("playlist")), "Playlist");
        assert_eq!(mpris_loop_status(Some("track")), "Track");
        assert_eq!(mpris_loop_status(None), "None");
        for mode in
            [ytm_core::RepeatMode::None, ytm_core::RepeatMode::All, ytm_core::RepeatMode::One]
        {
            let expected = match mode {
                ytm_core::RepeatMode::All => "Playlist",
                ytm_core::RepeatMode::One => "Track",
                _ => "None",
            };
            assert_eq!(mpris_loop_status(Some(mode.media_loop_status())), expected);
        }
    }

    #[test]
    fn track_paths_are_object_paths_even_for_hostile_ids() {
        assert_eq!(track_path("abc123"), "/app/vyro/track/abc123");
        assert_eq!(track_path("a/b"), "/app/vyro/track/a_b");
        assert_eq!(track_path("has space"), "/app/vyro/track/has_space");
        assert_eq!(track_path(""), "/app/vyro/track/none");
        for id in ["a/b", "", "\u{1F600}", "a.b"] {
            let path = track_path(id);
            assert!(path.starts_with('/'), "{path}");
            assert!(
                path.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '/' || ch == '_'),
                "{path}"
            );
        }
    }

    #[test]
    fn metadata_dictionary_is_typed_for_mpris_clients() {
        let snapshot = sample_snapshot();
        let metadata = mpris_metadata(&snapshot);
        assert!(metadata.contains_key("mpris:trackid"));
        assert!(metadata.contains_key("xesam:title"));
        assert!(metadata.contains_key("xesam:artist"));
        assert!(metadata.contains_key("xesam:album"));
        assert!(metadata.contains_key("mpris:artUrl"));
        assert!(metadata.contains_key("mpris:length"));
        // Each value has the D-Bus type the MPRIS spec names for that key.
        assert_eq!(metadata["mpris:length"].value_signature().to_string(), "x");
        assert_eq!(metadata["xesam:title"].value_signature().to_string(), "s");
        assert_eq!(metadata["xesam:artist"].value_signature().to_string(), "as");
        assert_eq!(metadata["mpris:trackid"].value_signature().to_string(), "o");
        assert_eq!(metadata["mpris:artUrl"].value_signature().to_string(), "s");
    }

    #[test]
    fn stopped_metadata_is_empty() {
        let snapshot = MediaSnapshot::from_player_state(&ytm_core::PlayerState::default());
        assert!(mpris_metadata(&snapshot).is_empty());
    }

    fn sample_snapshot() -> MediaSnapshot {
        let mut track = ytm_core::Track::placeholder("vid1");
        track.title = "Song".into();
        track.author = "Artist".into();
        track.duration_seconds = 200;
        track.metadata_filled = true;
        track.album = Some(ytm_core::Album { id: "MPRE1".into(), text: "The Album".into() });
        track.thumbnails = vec![ytm_core::Thumbnail::new("https://img/big.jpg")];
        MediaSnapshot::from_player_state(&ytm_core::PlayerState {
            track_state: ytm_core::VideoState::Playing,
            video_progress: 10.0,
            volume: 40,
            track: Some(track),
            ..ytm_core::PlayerState::default()
        })
    }
}
