//! System Media Transport Controls (spec §19, F316–F319).
//!
//! The Windows half of the enhanced media service. `SystemMediaTransportControls::GetForWindow`
//! binds a transport-control object to a window, exactly as `xosms` did for Electron. The
//! object is then driven from the front end's state pushes:
//!
//! * `PlaybackStatus` from `VideoState::media_playback_status` (Buffering → Paused, as the
//!   original deliberately did);
//! * title / artist / album in the `MusicProperties` of a `MediaPlaybackItem` built from a
//!   `MediaSource` with the artwork URI as its thumbnail;
//! * a timeline with `end_time`, `position` and `seek_enabled`;
//! * button presses become [`crate::OsRequest::Media`] for the front end to execute.
//!
//! The multithreaded apartment is kept alive by [`crate::windows_impl::ensure_com`], which
//! is what lets this run on whichever thread the front end calls `enable` from. No lock is
//! held across a WinRT call.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
use windows::Media::{
    AutoRepeatModeChangeRequestedEventArgs, MediaPlaybackAutoRepeatMode, MediaPlaybackStatus,
    MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
    ShuffleEnabledChangeRequestedEventArgs, SystemMediaTransportControls,
    SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
    SystemMediaTransportControlsTimelineProperties,
};
use windows::Storage::Streams::RandomAccessStreamReference;
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
use windows::core::{HSTRING, factory};
use ytm_core::CoreError;
#[cfg(test)]
use ytm_core::VideoState;

use crate::media::{MediaControl, MediaSnapshot};
use crate::windows_impl::window_handle;
use crate::{OsRequest, RequestSink};

/// The running SMTC object.
struct Smtc {
    controls: SystemMediaTransportControls,
    /// The raw HWND the controls are bound to; a different window needs a new object.
    hwnd: isize,
    /// The button event token, so the handler can be removed on uninstall.
    token: i64,
    /// The position-change event token, so the seek handler can be removed on uninstall.
    position_token: i64,
    /// The loop-mode change event token (F318).
    repeat_token: i64,
    /// The shuffle change event token (F318).
    shuffle_token: i64,
    /// What was last written, and when.
    written: Option<(MediaSnapshot, std::time::Instant)>,
}

// SAFETY: `SystemMediaTransportControls` is a WinRT agile object; access is serialised by
// the mutex, and the sink is `Send + Sync`.
unsafe impl Send for Smtc {}

static SMTC: Mutex<Option<Smtc>> = Mutex::new(None);
/// Bumped by uninstall, so that an install still running then does not store its object.
static REMOVED: AtomicU64 = AtomicU64::new(0);

fn lock() -> std::sync::MutexGuard<'static, Option<Smtc>> {
    SMTC.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `MediaPlaybackStatus` from the player state.
fn playback_status(status: &str, waiting: bool) -> MediaPlaybackStatus {
    match status {
        _ if waiting => MediaPlaybackStatus::Changing,
        "playing" => MediaPlaybackStatus::Playing,
        "paused" => MediaPlaybackStatus::Paused,
        _ => MediaPlaybackStatus::Stopped,
    }
}

/// The control a button press means, or `None` for buttons the original ignored.
fn control_for(button: SystemMediaTransportControlsButton) -> Option<MediaControl> {
    Some(match button {
        SystemMediaTransportControlsButton::Play => MediaControl::Play,
        SystemMediaTransportControlsButton::Pause => MediaControl::Pause,
        SystemMediaTransportControlsButton::Stop => MediaControl::Stop,
        SystemMediaTransportControlsButton::Next => MediaControl::Next,
        SystemMediaTransportControlsButton::Previous => MediaControl::Previous,
        _ => return None,
    })
}

/// Installs for an explicit window, used by [`crate::OsLayer`] once it knows the handle.
pub(crate) fn install_for_window(
    snapshot: &MediaSnapshot,
    sink: &RequestSink,
    window: Option<crate::NativeWindow>,
) -> Result<(), CoreError> {
    let hwnd = window_handle(window)?;
    let raw_hwnd = hwnd.0 as isize;
    let removed = REMOVED.load(Ordering::Acquire);
    if lock().as_ref().is_some_and(|existing| existing.hwnd == raw_hwnd) {
        return Ok(());
    }
    crate::windows_impl::ensure_com();
    let interop: ISystemMediaTransportControlsInterop =
        factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()
            .map_err(|error| CoreError::Unavailable(leak_smtc(error)))?;
    // SAFETY: `hwnd` came from the front end and is still alive (it is the window the app
    // shows); the call only returns a WinRT object bound to it.
    let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd) }
        .map_err(|error| CoreError::Backend(format!("SMTC GetForWindow: {error}")))?;
    let _ = controls.SetIsEnabled(true);
    // All five buttons enabled, as the original did with `xosms`.
    let _ = controls.SetIsPlayEnabled(true);
    let _ = controls.SetIsPauseEnabled(true);
    let _ = controls.SetIsStopEnabled(true);
    let _ = controls.SetIsNextEnabled(true);
    let _ = controls.SetIsPreviousEnabled(true);
    let _ = controls.SetIsEnabled(true);

    let sink_for_handler = sink.clone();
    let handler = TypedEventHandler::<
        SystemMediaTransportControls,
        SystemMediaTransportControlsButtonPressedEventArgs,
    >::new(move |_sender, args| {
        let Some(args) = args.as_ref() else {
            return Ok(());
        };
        let Ok(button) = args.Button() else {
            return Ok(());
        };
        if let Some(control) = control_for(button) {
            sink_for_handler.push(OsRequest::Media(control));
        }
        Ok(())
    });
    let token = controls
        .ButtonPressed(&handler)
        .map_err(|error| CoreError::Backend(format!("SMTC ButtonPressed: {error}")))?;
    let sink_for_position = sink.clone();
    let position_handler = TypedEventHandler::<
        SystemMediaTransportControls,
        PlaybackPositionChangeRequestedEventArgs,
    >::new(move |_sender, args| {
        let Some(args) = args.as_ref() else {
            return Ok(());
        };
        let Ok(position) = args.RequestedPlaybackPosition() else {
            return Ok(());
        };
        sink_for_position
            .push(OsRequest::Media(MediaControl::SeekTo(seconds_from_timespan(position))));
        Ok(())
    });
    let position_token = match controls.PlaybackPositionChangeRequested(&position_handler) {
        Ok(token) => token,
        Err(error) => {
            let _ = controls.RemoveButtonPressed(token);
            return Err(CoreError::Backend(format!(
                "SMTC PlaybackPositionChangeRequested: {error}"
            )));
        }
    };
    let sink_for_repeat = sink.clone();
    let repeat_handler = TypedEventHandler::<
        SystemMediaTransportControls,
        AutoRepeatModeChangeRequestedEventArgs,
    >::new(move |_sender, args| {
        let Some(args) = args.as_ref() else {
            return Ok(());
        };
        let Ok(mode) = args.RequestedAutoRepeatMode() else {
            return Ok(());
        };
        let mode = match mode {
            MediaPlaybackAutoRepeatMode::Track => crate::windows_shared::SmtcRepeatMode::Track,
            MediaPlaybackAutoRepeatMode::List => crate::windows_shared::SmtcRepeatMode::List,
            _ => crate::windows_shared::SmtcRepeatMode::None,
        };
        sink_for_repeat.push(OsRequest::Media(crate::windows_shared::smtc_repeat_control(mode)));
        Ok(())
    });
    let repeat_token = match controls.AutoRepeatModeChangeRequested(&repeat_handler) {
        Ok(token) => token,
        Err(error) => {
            let _ = controls.RemoveButtonPressed(token);
            let _ = controls.RemovePlaybackPositionChangeRequested(position_token);
            return Err(CoreError::Backend(format!("SMTC AutoRepeatModeChangeRequested: {error}")));
        }
    };
    let sink_for_shuffle = sink.clone();
    let shuffle_handler = TypedEventHandler::<
        SystemMediaTransportControls,
        ShuffleEnabledChangeRequestedEventArgs,
    >::new(move |_sender, args| {
        let Some(args) = args.as_ref() else {
            return Ok(());
        };
        let Ok(enabled) = args.RequestedShuffleEnabled() else {
            return Ok(());
        };
        sink_for_shuffle
            .push(OsRequest::Media(crate::windows_shared::smtc_shuffle_control(enabled)));
        Ok(())
    });
    let shuffle_token = match controls.ShuffleEnabledChangeRequested(&shuffle_handler) {
        Ok(token) => token,
        Err(error) => {
            let _ = controls.RemoveButtonPressed(token);
            let _ = controls.RemovePlaybackPositionChangeRequested(position_token);
            let _ = controls.RemoveAutoRepeatModeChangeRequested(repeat_token);
            return Err(CoreError::Backend(format!("SMTC ShuffleEnabledChangeRequested: {error}")));
        }
    };
    let all = crate::media::media_changes(None, std::time::Duration::ZERO, snapshot);
    if let Err(error) = apply(&controls, snapshot, all) {
        let _ = controls.RemoveButtonPressed(token);
        let _ = controls.RemovePlaybackPositionChangeRequested(position_token);
        let _ = controls.RemoveAutoRepeatModeChangeRequested(repeat_token);
        let _ = controls.RemoveShuffleEnabledChangeRequested(shuffle_token);
        return Err(error);
    }
    let built = Smtc {
        controls,
        hwnd: raw_hwnd,
        token,
        position_token,
        repeat_token,
        shuffle_token,
        written: Some((snapshot.clone(), std::time::Instant::now())),
    };
    let stale = {
        let mut guard = lock();
        if REMOVED.load(Ordering::Acquire) == removed { guard.replace(built) } else { Some(built) }
    };
    if let Some(stale) = stale {
        // A racing install for this window shares the object: keep it enabled.
        let in_use = lock().as_ref().is_some_and(|current| current.hwnd == stale.hwnd);
        detach(&stale, !in_use);
    }
    Ok(())
}

/// Converts an SMTC `TimeSpan` (100-nanosecond ticks) to seconds.
fn seconds_from_timespan(position: TimeSpan) -> f64 {
    position.Duration as f64 / 10_000_000.0
}

/// A one-line reason for the factory failure, for `Unavailable`.
fn leak_smtc(error: windows::core::Error) -> &'static str {
    let _ = error;
    "System Media Transport Controls (WinRT activation)"
}

/// Pushes a snapshot into the controls.
pub(crate) fn update(snapshot: &MediaSnapshot) -> Result<(), CoreError> {
    // Cloned out so that no lock is held across the WinRT calls.
    let due = lock().as_mut().and_then(|smtc| {
        let age = smtc.written.as_ref().map_or(std::time::Duration::ZERO, |(_, at)| at.elapsed());
        let was = smtc.written.as_ref().map(|(was, _)| was);
        let changes = crate::media::media_changes(was, age, snapshot);
        (changes.status || changes.timeline).then(|| {
            smtc.written = Some((snapshot.clone(), std::time::Instant::now()));
            (smtc.controls.clone(), changes)
        })
    });
    let Some((controls, changes)) = due else {
        return Ok(());
    };
    let started = std::time::Instant::now();
    let result = apply(&controls, snapshot, changes);
    if started.elapsed() > std::time::Duration::from_millis(250) {
        ytm_log::info!("slow os call op=media-controls ms={}", started.elapsed().as_millis());
    }
    result
}

fn apply(
    controls: &SystemMediaTransportControls,
    snapshot: &MediaSnapshot,
    changes: crate::media::MediaChanges,
) -> Result<(), CoreError> {
    controls
        .SetPlaybackStatus(playback_status(snapshot.playback_status, snapshot.waiting))
        .map_err(|error| CoreError::Backend(format!("SMTC playback status: {error}")))?;
    if snapshot.is_stopped() {
        // Nothing loaded: clear stale title/artwork instead of leaving the previous track
        // visible on the lock screen and media flyout.
        if let Ok(updater) = controls.DisplayUpdater() {
            let _ = updater.ClearAll();
            let _ = updater.Update();
        }
        return Ok(());
    }
    if changes.metadata {
        let updater = controls
            .DisplayUpdater()
            .map_err(|error| CoreError::Backend(format!("SMTC DisplayUpdater: {error}")))?;
        updater
            .SetType(MediaPlaybackType::Music)
            .map_err(|error| CoreError::Backend(format!("SMTC type: {error}")))?;
        let properties = updater
            .MusicProperties()
            .map_err(|error| CoreError::Backend(format!("SMTC MusicProperties: {error}")))?;
        if let Some(title) = &snapshot.title {
            let _ = properties.SetTitle(&HSTRING::from(title.as_str()));
        }
        if let Some(artist) = snapshot.artists.first() {
            let _ = properties.SetArtist(&HSTRING::from(artist.as_str()));
        }
        if let Some(album) = &snapshot.album {
            let _ = properties.SetAlbumTitle(&HSTRING::from(album.as_str()));
        }
        if let Some(url) = &snapshot.artwork_url
            && let Ok(uri) = Uri::CreateUri(&HSTRING::from(url.as_str()))
            && let Ok(stream) = RandomAccessStreamReference::CreateFromUri(&uri)
        {
            // A failed thumbnail must not lose the title as well.
            let _ = updater.SetThumbnail(&stream);
        }
        let _ = updater.Update();
    }

    // Timeline: the original pushed `setTimeline(duration, clamp(progress, 0, duration))`.
    let timeline = SystemMediaTransportControlsTimelineProperties::new()
        .map_err(|error| CoreError::Backend(format!("SMTC timeline: {error}")))?;
    let duration = TimeSpan { Duration: i64::from(snapshot.duration_seconds) * 10_000_000 };
    let position =
        TimeSpan { Duration: (snapshot.position_seconds.max(0.0) * 10_000_000.0) as i64 };
    let _ = timeline.SetEndTime(duration);
    let _ = timeline.SetStartTime(TimeSpan { Duration: 0 });
    // SMTC has no separate SetIsSeekEnabled property; a non-empty seekable range
    // (MinSeekTime..MaxSeekTime) is what enables the timeline scrubber and makes
    // PlaybackPositionChangeRequested fire.
    let _ = timeline.SetMinSeekTime(TimeSpan { Duration: 0 });
    let _ = timeline.SetMaxSeekTime(if snapshot.duration_seconds > 0 {
        duration
    } else {
        TimeSpan { Duration: 0 }
    });
    let _ = timeline.SetPosition(position);
    let _ = controls.UpdateTimelineProperties(&timeline);
    let _ = controls.SetShuffleEnabled(snapshot.shuffle.unwrap_or(false));
    let _ = controls.SetAutoRepeatMode(repeat_for(snapshot.loop_status));
    Ok(())
}

fn repeat_for(loop_status: Option<&str>) -> windows::Media::MediaPlaybackAutoRepeatMode {
    match loop_status {
        Some("playlist") => windows::Media::MediaPlaybackAutoRepeatMode::List,
        Some("track") => windows::Media::MediaPlaybackAutoRepeatMode::Track,
        _ => windows::Media::MediaPlaybackAutoRepeatMode::None,
    }
}

/// Whether the media player is stopped, for the tests.
#[cfg(test)]
pub(crate) fn is_playing_status(status: &str) -> bool {
    playback_status(status, false) == MediaPlaybackStatus::Playing
}

/// Removes the event handlers and disables the controls of one object.
fn detach(smtc: &Smtc, disable: bool) {
    let _ = smtc.controls.RemoveButtonPressed(smtc.token);
    let _ = smtc.controls.RemovePlaybackPositionChangeRequested(smtc.position_token);
    let _ = smtc.controls.RemoveAutoRepeatModeChangeRequested(smtc.repeat_token);
    let _ = smtc.controls.RemoveShuffleEnabledChangeRequested(smtc.shuffle_token);
    if disable {
        let _ = smtc.controls.SetIsEnabled(false);
    }
}

/// Drops the controls. Idempotent.
pub(crate) fn uninstall() {
    REMOVED.fetch_add(1, Ordering::AcqRel);
    // Bound first: an `if let` on the guard would hold the lock across `detach`.
    let taken = lock().take();
    if let Some(smtc) = taken {
        detach(&smtc, true);
    }
}

/// The state the tests can inspect without a window.
#[cfg(test)]
pub(crate) fn status_word(state: VideoState) -> &'static str {
    state.media_playback_status()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_button_the_original_handled_maps_to_a_control() {
        let cases = [
            (SystemMediaTransportControlsButton::Play, MediaControl::Play),
            (SystemMediaTransportControlsButton::Pause, MediaControl::Pause),
            (SystemMediaTransportControlsButton::Stop, MediaControl::Stop),
            (SystemMediaTransportControlsButton::Next, MediaControl::Next),
            (SystemMediaTransportControlsButton::Previous, MediaControl::Previous),
        ];
        for (button, control) in cases {
            assert_eq!(control_for(button), Some(control), "{button:?}");
        }
        assert_eq!(control_for(SystemMediaTransportControlsButton::Record), None);
        assert_eq!(control_for(SystemMediaTransportControlsButton::FastForward), None);
    }

    #[test]
    fn playpause_status_maps_like_the_original() {
        assert!(is_playing_status("playing"));
        assert!(!is_playing_status("paused"));
        assert!(!is_playing_status("stopped"));
        assert_eq!(status_word(VideoState::Buffering), "paused");
        assert_eq!(playback_status("paused", true), MediaPlaybackStatus::Changing);
    }

    #[test]
    fn repeat_modes_map_to_the_winrt_enum() {
        assert_eq!(repeat_for(Some("none")), windows::Media::MediaPlaybackAutoRepeatMode::None);
        assert_eq!(repeat_for(Some("playlist")), windows::Media::MediaPlaybackAutoRepeatMode::List);
        assert_eq!(repeat_for(Some("track")), windows::Media::MediaPlaybackAutoRepeatMode::Track);
        assert_eq!(repeat_for(None), windows::Media::MediaPlaybackAutoRepeatMode::None);
    }

    #[test]
    fn requested_position_ticks_convert_to_seconds() {
        assert!((seconds_from_timespan(TimeSpan { Duration: 0 }) - 0.0).abs() < 1e-9);
        assert!((seconds_from_timespan(TimeSpan { Duration: 125_000_000 }) - 12.5).abs() < 1e-9);
    }
}
