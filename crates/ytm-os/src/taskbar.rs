//! Taskbar thumbnail buttons and progress (spec §21, F325, F326) — and the equivalents the
//! spec asks for on the other platforms.
//!
//! Windows is the platform the original implemented this for:
//!
//! * three `THUMBBUTTON`s — `Previous`, `Play/Pause` (icon switches on the playing state)
//!   and `Next` — all three carrying `THBF_DISABLED` when no track is loaded;
//! * a taskbar progress bar `videoProgress / durationSeconds` in `normal` or `paused` mode
//!   when `playback.progressInTaskbar` is on, and `-1` (no bar) otherwise.
//!
//! The macOS and Linux equivalents the spec names are the **dock menu** (macOS) and the
//! tray menu plus the desktop's own MPRIS controls (Linux) — both implemented, see
//! [`crate::macos::dock`] and [`crate::tray`]. Linux has no taskbar progress API, so
//! [`TaskbarProgress::Unsupported`] says so rather than silently doing nothing.

use std::path::{Path, PathBuf};

use ytm_core::{Command, PlayerState, VideoState};

use crate::{OsLayerConfig, OsRequest, RequestSink};

/// One thumbnail button shown on the taskbar preview.
#[derive(Debug, Clone, PartialEq)]
pub struct ThumbarButton {
    /// Tooltip, verbatim from the original.
    pub tooltip: &'static str,
    /// Icon file name inside `<icons>/controls`.
    pub icon: &'static str,
    /// The command a click sends.
    pub command: Command,
    /// Whether the button is greyed out (no track loaded, F325).
    pub disabled: bool,
}

/// The exact button triple from the original.
///
/// Icon files are the original's PNGs; `pause-button.png` is used while playing because the
/// button is "what a click would do", not "what is happening".
pub fn buttons(state: &PlayerState, icons_dir: &Path) -> Vec<ThumbarButton> {
    let disabled = state.track.is_none();
    let play_icon = if state.track_state == VideoState::Playing {
        "pause-button.png"
    } else {
        "play-button.png"
    };
    let _ = icons_dir;
    vec![
        ThumbarButton {
            tooltip: "Previous",
            icon: "play-previous-button.png",
            command: Command::Previous,
            disabled,
        },
        ThumbarButton {
            tooltip: "Play/Pause",
            icon: play_icon,
            command: Command::PlayPause,
            disabled,
        },
        ThumbarButton {
            tooltip: "Next",
            icon: "play-next-button.png",
            command: Command::Next,
            disabled,
        },
    ]
}

/// What the taskbar should show behind the icon.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TaskbarProgress {
    /// No bar at all (the original's `setProgressBar(-1)`).
    None,
    /// A bar at `fraction`, `0.0..=1.0`.
    Bar {
        /// How far through the track, clamped like Electron does.
        fraction: f64,
        /// `normal` while playing, `paused` otherwise.
        state: ProgressState,
    },
    /// The platform has no taskbar progress (macOS, Linux, unknown).
    Unsupported,
}

/// The taskbar progress bar's style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    /// Solid green: playing.
    Normal,
    /// Yellow: paused. The original used Electron's `paused` mode.
    Paused,
    /// Red: an error. Not used by the original, provided because `ITaskbarList3` has it.
    Error,
}

impl ProgressState {
    /// The `TBPF_*` flag value.
    pub const fn as_win32(self) -> u32 {
        match self {
            ProgressState::Normal => 0x2, // TBPF_NORMAL
            ProgressState::Error => 0x4,  // TBPF_ERROR
            ProgressState::Paused => 0x8, // TBPF_PAUSED
        }
    }
}

impl TaskbarProgress {
    /// The fraction, when there is a bar.
    pub const fn fraction(self) -> Option<f64> {
        match self {
            TaskbarProgress::Bar { fraction, .. } => Some(fraction),
            _ => None,
        }
    }

    /// `true` when the bar is shown.
    pub const fn is_visible(self) -> bool {
        matches!(self, TaskbarProgress::Bar { .. })
    }
}

/// Computes the progress bar for a state (§21, F326).
///
/// `enabled` is `playback.progressInTaskbar`. When it is off, or no track is loaded, the
/// bar is removed — the original called `setProgressBar(-1)` in exactly those cases.
pub fn progress(state: &PlayerState, enabled: bool) -> TaskbarProgress {
    if !platform_supports_taskbar() {
        return TaskbarProgress::Unsupported;
    }
    if !enabled || state.track.is_none() {
        return TaskbarProgress::None;
    }
    TaskbarProgress::Bar {
        fraction: state.progress_fraction(),
        state: if state.track_state == VideoState::Playing {
            ProgressState::Normal
        } else {
            ProgressState::Paused
        },
    }
}

/// Whether this build's platform has a taskbar progress bar at all.
const fn platform_supports_taskbar() -> bool {
    cfg!(target_os = "windows")
}

/// Whether two progress bars look the same.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn same_on_screen(a: &TaskbarProgress, b: &TaskbarProgress) -> bool {
    let shown = |progress: &TaskbarProgress| match progress {
        TaskbarProgress::Bar { fraction, state } => {
            Some(((fraction * 100.0).round() as i64, *state))
        }
        _ => None,
    };
    shown(a) == shown(b) && std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// Icon path for a button, so a missing PNG is a clear error rather than a blank button.
pub fn icon_path(icons_dir: &Path, icon: &str) -> PathBuf {
    icons_dir.join(icon)
}

/// Applies the current state to the platform taskbar. Idempotent; a no-op off Windows.
pub(crate) fn update(
    state: &PlayerState,
    config: &OsLayerConfig,
    sink: &RequestSink,
) -> Result<(), ytm_core::CoreError> {
    let _ = (state, config, sink);
    if crate::switches::get().no_taskbar {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::taskbar::update_for_window(
            config.window,
            &buttons(state, &config.controls_icon_dir()),
            &progress(state, config.progress_in_taskbar),
            &config.controls_icon_dir(),
        )?;
    }
    Ok(())
}

/// Re-applies the cached taskbar buttons after the main window is shown again.
///
/// Windows only: Electron's `setThumbarButtons` call before a window is shown could fail
/// permanently (upstream issue #1850), so the original re-applied its cached copy on every
/// `show`. Off Windows this is a no-op.
pub(crate) fn notify_window_shown(config: &OsLayerConfig) -> Result<(), ytm_core::CoreError> {
    let _ = config;
    if crate::switches::get().no_taskbar {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::taskbar::reapply_for_window(
            config.window,
            &config.controls_icon_dir(),
        )?;
    }
    Ok(())
}

/// Removes the buttons and the progress bar. Idempotent; a no-op off Windows.
pub(crate) fn uninstall() -> Result<(), ytm_core::CoreError> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::taskbar::uninstall()?;
    }
    Ok(())
}

/// Turns a button click into the request the front end should act on.
///
/// Every one of the three buttons has a media-control equivalent, so the front end sees
/// a taskbar click through the same channel as an OS media key.
pub fn button_request(button: &ThumbarButton) -> OsRequest {
    OsRequest::Media(
        crate::media::MediaControl::from_command(&button.command)
            .unwrap_or(crate::media::MediaControl::PlayPause),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::Track;

    fn state_with_track(state: VideoState, progress: f64) -> PlayerState {
        let mut track = Track::placeholder("vid1");
        track.title = "Song".into();
        track.duration_seconds = 200;
        track.metadata_filled = true;
        PlayerState {
            track_state: state,
            video_progress: progress,
            track: Some(track),
            ..PlayerState::default()
        }
    }

    #[test]
    fn three_buttons_with_the_originals_tooltips_and_commands() {
        let buttons = buttons(&state_with_track(VideoState::Playing, 0.0), Path::new("/icons"));
        assert_eq!(buttons.len(), 3);
        assert_eq!(buttons[0].tooltip, "Previous");
        assert_eq!(buttons[0].icon, "play-previous-button.png");
        assert_eq!(buttons[0].command, Command::Previous);
        assert_eq!(buttons[1].tooltip, "Play/Pause");
        assert_eq!(buttons[2].tooltip, "Next");
        assert_eq!(buttons[2].command, Command::Next);
        assert!(buttons.iter().all(|button| !button.disabled));
    }

    #[test]
    fn the_play_pause_icon_switches_on_the_playing_state() {
        let playing = buttons(&state_with_track(VideoState::Playing, 0.0), Path::new("/i"));
        assert_eq!(playing[1].icon, "pause-button.png");
        for state in [VideoState::Paused, VideoState::Buffering, VideoState::Unknown] {
            let buttons = buttons(&state_with_track(state, 0.0), Path::new("/i"));
            assert_eq!(buttons[1].icon, "play-button.png", "{state:?}");
        }
    }

    #[test]
    fn all_three_buttons_are_disabled_without_a_track() {
        let buttons = buttons(&PlayerState::default(), Path::new("/i"));
        assert!(buttons.iter().all(|button| button.disabled));
    }

    #[test]
    fn progress_needs_the_setting_and_a_track() {
        let state = state_with_track(VideoState::Playing, 50.0);
        // On Windows the bar exists; elsewhere it is honestly unsupported.
        let progress = progress(&state, true);
        if cfg!(target_os = "windows") {
            match progress {
                TaskbarProgress::Bar { fraction, state: style } => {
                    assert!((fraction - 0.25).abs() < 1e-9);
                    assert_eq!(style, ProgressState::Normal);
                }
                other => panic!("expected a bar, got {other:?}"),
            }
        } else {
            assert_eq!(progress, TaskbarProgress::Unsupported);
        }
    }

    #[test]
    fn progress_is_removed_when_disabled_or_without_a_track() {
        let state = state_with_track(VideoState::Paused, 50.0);
        if cfg!(target_os = "windows") {
            assert_eq!(progress(&state, false), TaskbarProgress::None);
            assert_eq!(progress(&PlayerState::default(), true), TaskbarProgress::None);
        } else {
            assert_eq!(progress(&state, false), TaskbarProgress::Unsupported);
        }
    }

    #[test]
    fn progress_uses_paused_style_unless_playing() {
        if !cfg!(target_os = "windows") {
            return;
        }
        for state in [VideoState::Paused, VideoState::Buffering, VideoState::Unknown] {
            match progress(&state_with_track(state, 10.0), true) {
                TaskbarProgress::Bar { state: style, .. } => {
                    assert_eq!(style, ProgressState::Paused, "{state:?}");
                }
                other => panic!("expected a bar, got {other:?}"),
            }
        }
    }

    #[test]
    fn progress_is_clamped_and_zero_duration_is_safe() {
        if !cfg!(target_os = "windows") {
            return;
        }
        let mut state = state_with_track(VideoState::Playing, 500.0);
        assert_eq!(progress(&state, true).fraction(), Some(1.0));
        state.video_progress = -5.0;
        assert_eq!(progress(&state, true).fraction(), Some(0.0));
        state.track.as_mut().unwrap().duration_seconds = 0;
        assert_eq!(progress(&state, true).fraction(), Some(0.0));
    }

    #[test]
    fn win32_progress_flags_match_the_shell_constants() {
        assert_eq!(ProgressState::Normal.as_win32(), 0x2);
        assert_eq!(ProgressState::Error.as_win32(), 0x4);
        assert_eq!(ProgressState::Paused.as_win32(), 0x8);
    }

    #[test]
    fn icon_paths_join_the_controls_directory() {
        assert_eq!(
            icon_path(Path::new("/icons/controls"), "play-button.png"),
            PathBuf::from("/icons/controls/play-button.png")
        );
    }

    #[test]
    fn button_clicks_become_media_controls() {
        let buttons = buttons(&state_with_track(VideoState::Playing, 0.0), Path::new("/i"));
        let requests: Vec<OsRequest> = buttons.iter().map(button_request).collect();
        assert_eq!(
            requests,
            vec![
                OsRequest::Media(crate::media::MediaControl::Previous),
                OsRequest::Media(crate::media::MediaControl::PlayPause),
                OsRequest::Media(crate::media::MediaControl::Next),
            ]
        );
    }
}
