//! Play history reporting: the typed report result and the pure listening counter.
//!
//! The network request lives in [`crate::client::InnerTubeClient`]. This module
//! holds the UI-neutral pieces so they can be tested without a clock or a socket:
//! [`PlayReport`] (what one history report ended as) and [`ListenCounter`] (when a
//! play has really been listened to enough to report once).

use ytm_core::VideoState;

/// Why YouTube stopped history reporting (and playback) after a report answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayStop {
    /// YouTube asked for a bot check / verification.
    BotCheck,
    /// YouTube showed an account warning (suspended, verify, policy warning, ...).
    AccountWarning,
    /// YouTube blocked or rate-limited the request.
    Block,
}

impl PlayStop {
    /// Stable short label for logs and the existing failure-message table.
    pub const fn label(self) -> &'static str {
        match self {
            Self::BotCheck => "bot_check",
            Self::AccountWarning => "account_warning",
            Self::Block => "blocked",
        }
    }

    /// Plain short reason stored in the STOP marker and shown in Settings.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::BotCheck => "bot check",
            Self::AccountWarning => "account warning",
            Self::Block => "blocked",
        }
    }
}

/// The typed outcome of one history report attempt.
///
/// Deliberately carries no URL, cookie, video id or error text: none of those may
/// reach a log or a UI string through this result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayReport {
    /// The history call was sent once and accepted.
    Reported,
    /// The player answer did not offer a tracking URL to call.
    NotOffered,
    /// There was no signed-in session, or the session was rejected.
    SignedOut,
    /// YouTube answered with a stop signal (bot check, account warning or block).
    Stopped(PlayStop),
    /// The request failed, was cancelled, or the tracking URL was not allowed.
    Failed,
}

/// One compact playback sample for [`ListenCounter`].
///
/// `is_preview` is the explicit preview input: previews must never be counted or
/// reported. The engine's previews never change the player state, so the app has
/// no preview samples to pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListenSample<'a> {
    /// Video id of the current track, or an empty string when nothing is loaded.
    pub video_id: &'a str,
    /// Playback state of the track.
    pub track_state: VideoState,
    /// Current progress in seconds.
    pub progress_secs: f64,
    /// Track length in seconds (`0` when unknown or live).
    pub duration_secs: u32,
    /// Whether this sample belongs to a quick preview.
    pub is_preview: bool,
}

/// A play that reached its listening threshold and should be reported once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayReached {
    /// Video id of the play that reached the threshold.
    pub video_id: String,
}

/// Minimum listening time before a play is reported.
pub const REPORT_AFTER_SECS: f64 = 30.0;

/// Largest progress step treated as continuous listening rather than a seek.
const MAX_PROGRESS_STEP_SECS: f64 = 3.0;
/// Distance from the end/start that marks a replay rather than a seek.
const RESTART_EPSILON_SECS: f64 = 2.0;

#[derive(Debug, Clone)]
struct CurrentPlay {
    video_id: String,
    last_progress: f64,
    listened_secs: f64,
    fired: bool,
}

/// Pure listen counter: counts real listening time from playback progress.
///
/// There is no clock inside. While the same track is `Playing` and not a preview,
/// positive progress steps within [`MAX_PROGRESS_STEP_SECS`] are accumulated. Pauses
/// add nothing; seeks (large forward jumps, backward jumps) neither add nor reset
/// the accumulated time. A replay of the same song (progress returns to the start
/// after it was near the end or already reported) starts a fresh play. It fires at
/// most once per play, after [`REPORT_AFTER_SECS`] or half the track, whichever is
/// shorter.
#[derive(Debug, Clone, Default)]
pub struct ListenCounter {
    current: Option<CurrentPlay>,
}

impl ListenCounter {
    /// Creates an empty counter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets the current play (for example on sign-out or account switch).
    pub fn reset(&mut self) {
        self.current = None;
    }

    /// Seconds really listened to the current play.
    pub fn listened_secs(&self) -> f64 {
        self.current.as_ref().map_or(0.0, |play| play.listened_secs)
    }

    /// The listening threshold for a track of `duration_secs`.
    pub fn threshold_secs(duration_secs: u32) -> f64 {
        if duration_secs == 0 {
            REPORT_AFTER_SECS
        } else {
            (f64::from(duration_secs) / 2.0).min(REPORT_AFTER_SECS)
        }
    }

    /// Feeds one playback sample in. Returns `Some` exactly when this play first
    /// reaches its threshold.
    pub fn observe(&mut self, sample: ListenSample<'_>) -> Option<PlayReached> {
        if sample.is_preview {
            return None;
        }
        let video_id = sample.video_id.trim();
        if video_id.is_empty() {
            self.current = None;
            return None;
        }
        let progress =
            if sample.progress_secs.is_finite() { sample.progress_secs.max(0.0) } else { 0.0 };
        let new_track = self.current.as_ref().is_none_or(|play| play.video_id != video_id);
        if new_track {
            self.current = Some(CurrentPlay {
                video_id: video_id.to_owned(),
                last_progress: progress,
                listened_secs: 0.0,
                fired: false,
            });
        }
        let play = self.current.as_mut()?;
        let delta = progress - play.last_progress;
        let near_end = sample.duration_secs > 0
            && play.last_progress
                >= (f64::from(sample.duration_secs) - RESTART_EPSILON_SECS).max(0.0);
        let restarted = delta < -MAX_PROGRESS_STEP_SECS
            && progress <= RESTART_EPSILON_SECS
            && (play.fired || near_end);
        if restarted {
            play.listened_secs = 0.0;
            play.fired = false;
        }

        match sample.track_state {
            VideoState::Playing => {
                if !restarted && delta > 0.0 && delta <= MAX_PROGRESS_STEP_SECS {
                    play.listened_secs += delta;
                }
                play.last_progress = progress;
                if !play.fired
                    && play.listened_secs + 1e-6 >= Self::threshold_secs(sample.duration_secs)
                {
                    play.fired = true;
                    return Some(PlayReached { video_id: play.video_id.clone() });
                }
            }
            _ => {
                // Paused, buffering or unknown: no listening time. Keep the position
                // current so a seek while paused is not counted after resume.
                play.last_progress = progress;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample<'a>(
        video_id: &'a str,
        state: VideoState,
        progress: f64,
        duration: u32,
        is_preview: bool,
    ) -> ListenSample<'a> {
        ListenSample {
            video_id,
            track_state: state,
            progress_secs: progress,
            duration_secs: duration,
            is_preview,
        }
    }

    fn drive(
        counter: &mut ListenCounter,
        video_id: &str,
        duration: u32,
        from: u32,
        to: u32,
    ) -> Vec<PlayReached> {
        let mut fired = Vec::new();
        for second in from..=to {
            if let Some(reached) = counter.observe(sample(
                video_id,
                VideoState::Playing,
                f64::from(second),
                duration,
                false,
            )) {
                fired.push(reached);
            }
        }
        fired
    }

    #[test]
    fn fires_once_at_thirty_seconds_and_never_again_for_the_same_play() {
        let mut counter = ListenCounter::new();
        assert!(drive(&mut counter, "v1", 200, 0, 29).is_empty());
        let fired = drive(&mut counter, "v1", 200, 30, 80);
        assert_eq!(fired, vec![PlayReached { video_id: "v1".to_owned() }]);
        assert_eq!(fired.len(), 1);
    }

    #[test]
    fn short_tracks_fire_at_half_the_track() {
        let mut counter = ListenCounter::new();
        // 40 s track: half is 20 s, before the 30 s cap.
        assert!(drive(&mut counter, "short", 40, 0, 19).is_empty());
        let fired = drive(&mut counter, "short", 40, 20, 25);
        assert_eq!(fired.len(), 1);
        assert_eq!(ListenCounter::threshold_secs(40), 20.0);
        assert_eq!(ListenCounter::threshold_secs(0), 30.0);
        assert_eq!(ListenCounter::threshold_secs(200), 30.0);
    }

    #[test]
    fn seeks_do_not_count_as_listening_and_do_not_reset_accumulated_time() {
        let mut counter = ListenCounter::new();
        assert!(drive(&mut counter, "v1", 300, 0, 20).is_empty());
        // Jump forward by a seek: ignored, no threshold reached.
        assert!(counter.observe(sample("v1", VideoState::Playing, 220.0, 300, false)).is_none());
        // Jump back by a seek: also ignored, accumulated 20 s stays.
        assert!(counter.observe(sample("v1", VideoState::Playing, 5.0, 300, false)).is_none());
        // Nine more seconds of real listening reach 30 s total.
        assert!(drive(&mut counter, "v1", 300, 6, 14).is_empty());
        let fired = drive(&mut counter, "v1", 300, 15, 16);
        assert_eq!(fired.len(), 1);
    }

    #[test]
    fn pausing_does_not_accumulate_and_resuming_continues() {
        let mut counter = ListenCounter::new();
        assert!(drive(&mut counter, "v1", 200, 0, 10).is_empty());
        for _ in 0..20 {
            assert!(counter.observe(sample("v1", VideoState::Paused, 10.0, 200, false)).is_none());
        }
        assert!(drive(&mut counter, "v1", 200, 11, 29).is_empty());
        let fired = drive(&mut counter, "v1", 200, 30, 30);
        assert_eq!(fired.len(), 1);
    }

    #[test]
    fn repeating_the_same_song_is_a_new_play() {
        let mut counter = ListenCounter::new();
        assert_eq!(drive(&mut counter, "v1", 200, 0, 35).len(), 1);
        // The song restarts at 0 (repeat one / replay): a new play can fire again.
        assert!(drive(&mut counter, "v1", 200, 0, 29).is_empty());
        assert_eq!(drive(&mut counter, "v1", 200, 30, 31).len(), 1);
    }

    #[test]
    fn a_preview_never_fires() {
        let mut counter = ListenCounter::new();
        for second in 0..=60 {
            assert!(
                counter
                    .observe(sample("preview", VideoState::Playing, f64::from(second), 200, true))
                    .is_none()
            );
        }
    }

    #[test]
    fn a_restored_paused_song_never_fires() {
        let mut counter = ListenCounter::new();
        // Saved position at 150 s, restored paused: no listening happened.
        assert!(counter.observe(sample("v1", VideoState::Paused, 150.0, 200, false)).is_none());
        for _ in 0..=40 {
            assert!(counter.observe(sample("v1", VideoState::Paused, 150.0, 200, false)).is_none());
        }
        // Real listening starts only from the resumed position.
        assert!(drive(&mut counter, "v1", 200, 151, 179).is_empty());
        assert_eq!(drive(&mut counter, "v1", 200, 180, 181).len(), 1);
    }

    #[test]
    fn changing_track_resets_the_counter() {
        let mut counter = ListenCounter::new();
        assert!(drive(&mut counter, "v1", 200, 0, 20).is_empty());
        assert!(drive(&mut counter, "v2", 200, 0, 20).is_empty());
        assert!(drive(&mut counter, "v2", 200, 21, 29).is_empty());
        assert_eq!(drive(&mut counter, "v2", 200, 30, 30).len(), 1);
    }
}
