//! Handing a track to the web player when native resolution or streaming fails.
//!
//! The engine calls the configured [`WebPlayerHandoff`] once per failure with the
//! track id, the position playback had reached, and a typed reason. Block or
//! account-warning failures put the controller into a stopped state: automatic
//! resolution stays off (and repeated play requests hand straight to the web
//! player, with no network request) until the user explicitly clears it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::NativeAudioError;

/// The engine's stop: empty, or why nothing may be requested. Shared, so that
/// everything that sends a request reads the same value.
#[derive(Clone, Default)]
pub struct StopCell(Arc<Mutex<Option<String>>>);

impl StopCell {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Why requests are stopped, if they are.
    pub fn reason(&self) -> Option<String> {
        self.lock().clone()
    }
}

/// A request to continue a track in the official web player.
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackRequest {
    /// Video id to load in the web player.
    pub video_id: String,
    /// Position in seconds to resume at.
    pub position_secs: f64,
    /// Human-readable reason (typed error's message; never contains secrets).
    pub reason: String,
    /// Stable label of the error kind (`bot_check`, `player_script_required`, ...).
    pub error_label: &'static str,
    /// Whether automatic native resolution has been stopped by a block/warning.
    pub stopped: bool,
    /// The track was playing as a live stream.
    pub live: bool,
}

/// App callback that loads `video_id` in the official web player at `position_secs`.
///
/// It should be cheap and non-blocking (send a command to the player host). The
/// engine never retries a hand-off by itself.
pub trait WebPlayerHandoff: Send + Sync {
    /// Hands the track over. An error is recorded for diagnostics only.
    fn hand_off(&self, request: &FallbackRequest) -> Result<(), String>;
}

/// Test/diagnostic hand-off that records requests instead of touching a webview.
#[derive(Default)]
pub struct RecordingHandoff {
    requests: Mutex<Vec<FallbackRequest>>,
}

impl RecordingHandoff {
    /// Creates an empty recorder.
    pub fn new() -> Self {
        Self::default()
    }

    /// All requests received so far.
    pub fn requests(&self) -> Vec<FallbackRequest> {
        self.requests.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl WebPlayerHandoff for RecordingHandoff {
    fn hand_off(&self, request: &FallbackRequest) -> Result<(), String> {
        self.requests.lock().unwrap_or_else(|p| p.into_inner()).push(request.clone());
        Ok(())
    }
}

/// Decides when to hand a track to the web player and when to stop asking YouTube.
pub struct FallbackController {
    handoff: Option<Arc<dyn WebPlayerHandoff>>,
    duplicate_window: Duration,
    stop: StopCell,
    last_fallback: Option<(String, Instant)>,
    fallback_count: u32,
    last_handoff_error: Option<String>,
    live: bool,
}

impl std::fmt::Debug for FallbackController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackController")
            .field("has_handoff", &self.handoff.is_some())
            .field("duplicate_window", &self.duplicate_window)
            .field("stop_reason", &self.stop.reason())
            .field("fallback_count", &self.fallback_count)
            .finish()
    }
}

impl FallbackController {
    /// Creates a controller. Without a hand-off, failures are only recorded.
    pub fn new(handoff: Option<Arc<dyn WebPlayerHandoff>>, duplicate_window: Duration) -> Self {
        Self {
            handoff,
            duplicate_window,
            stop: StopCell::default(),
            last_fallback: None,
            fallback_count: 0,
            last_handoff_error: None,
            live: false,
        }
    }

    /// Whether the failures reported next are about a live stream.
    pub fn set_live(&mut self, live: bool) {
        self.live = live;
    }

    /// Reports a failure. Returns the hand-off request when one was issued (or
    /// would have been issued without a configured callback).
    pub fn on_failure(
        &mut self,
        video_id: &str,
        position_secs: f64,
        error: &NativeAudioError,
    ) -> Option<FallbackRequest> {
        if let Some(stop) = error.stop_signal() {
            let newly_stopped = self.stop.lock().replace(stop).is_none();
            if newly_stopped {
                // A stop must always reach the app so it can persist the STOP
                // marker, even if this same video failed normally a moment ago.
                self.last_fallback = None;
            }
        }
        let request = FallbackRequest {
            video_id: video_id.to_owned(),
            position_secs: position_secs.max(0.0),
            reason: format!("{}: {error}", error.reason().text()),
            error_label: error_label(error),
            stopped: self.is_stopped(),
            live: self.live,
        };
        self.dispatch(request)
    }

    /// [`Self::on_failure`] for a stop met in the background. It is handed on
    /// even right after another report for the same track.
    pub fn on_background_stop(
        &mut self,
        video_id: &str,
        position_secs: f64,
        error: &NativeAudioError,
    ) {
        self.last_fallback = None;
        self.on_failure(video_id, position_secs, error);
    }

    /// Called for a play request while automatic resolution is stopped: hand
    /// straight to the web player without any network request.
    pub fn hand_off_stopped(
        &mut self,
        video_id: &str,
        position_secs: f64,
    ) -> Option<FallbackRequest> {
        let reason = self
            .stop
            .reason()
            .unwrap_or_else(|| "native audio is stopped after a block".to_owned());
        let request = FallbackRequest {
            video_id: video_id.to_owned(),
            position_secs: position_secs.max(0.0),
            reason,
            error_label: "stopped",
            stopped: true,
            live: self.live,
        };
        self.dispatch(request)
    }

    fn dispatch(&mut self, request: FallbackRequest) -> Option<FallbackRequest> {
        if let Some((last_video, last_time)) = &self.last_fallback {
            if last_video == &request.video_id && last_time.elapsed() < self.duplicate_window {
                // Do not storm the web player with identical hand-offs.
                return None;
            }
        }
        self.last_fallback = Some((request.video_id.clone(), Instant::now()));
        self.fallback_count = self.fallback_count.saturating_add(1);
        if let Some(handoff) = &self.handoff {
            if let Err(err) = handoff.hand_off(&request) {
                self.last_handoff_error = Some(err);
            }
        }
        Some(request)
    }

    /// Whether automatic resolution is stopped by a block/account warning.
    pub fn is_stopped(&self) -> bool {
        self.stop.lock().is_some()
    }

    /// The stop value itself, for others that send requests.
    pub fn stop_cell(&self) -> StopCell {
        self.stop.clone()
    }

    /// The clear message describing why automatic resolution is stopped.
    pub fn stop_message(&self) -> Option<String> {
        self.stop.reason()
    }

    /// Stops for a reason found outside playback.
    pub fn set_stop(&mut self, reason: &str) {
        self.stop.lock().get_or_insert_with(|| reason.to_owned());
    }

    /// Clears the stop state (explicit user action only).
    pub fn clear_stop(&mut self) {
        *self.stop.lock() = None;
    }

    /// Number of hand-offs issued (after duplicate suppression).
    pub fn fallback_count(&self) -> u32 {
        self.fallback_count
    }

    /// Last error returned by the app's hand-off callback, if any.
    pub fn last_handoff_error(&self) -> Option<&str> {
        self.last_handoff_error.as_deref()
    }
}

pub(crate) fn error_label(error: &NativeAudioError) -> &'static str {
    match error {
        NativeAudioError::Resolution(err) => err.label(),
        NativeAudioError::StreamRejected { status: 403 | 410, .. } => "media_refused",
        NativeAudioError::StreamRejected { status: 429, .. } => "media_rate_limited",
        NativeAudioError::StreamRejected { .. } => "stream_rejected",
        NativeAudioError::StreamNetwork { .. } => "stream_network",
        NativeAudioError::Decode { .. } => "decode",
        NativeAudioError::Output { .. } => "output",
        NativeAudioError::Unavailable(_) => "unavailable",
        NativeAudioError::InvalidArgument { .. } => "invalid_argument",
        NativeAudioError::Unsupported { .. } => "unsupported",
        NativeAudioError::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ResolutionError;

    #[test]
    fn block_stops_and_duplicate_handoff_is_suppressed() {
        let recorder = Arc::new(RecordingHandoff::new());
        let mut controller =
            FallbackController::new(Some(recorder.clone()), Duration::from_millis(100));
        let error = NativeAudioError::Resolution(ResolutionError::BotCheck {
            reason: "Sign in to confirm you're not a bot".to_owned(),
        });
        let request = controller.on_failure("vid", 12.5, &error).unwrap();
        assert!(request.stopped);
        assert_eq!(request.position_secs, 12.5);
        assert!(controller.is_stopped());
        // Immediate second hand-off for the same video is suppressed.
        assert!(controller.hand_off_stopped("vid", 12.5).is_none());
        assert_eq!(recorder.requests().len(), 1);
        // Another video still hands off without touching the network.
        let other = controller.hand_off_stopped("vid2", 0.0).unwrap();
        assert_eq!(other.error_label, "stopped");
        assert_eq!(recorder.requests().len(), 2);
        controller.clear_stop();
        assert!(!controller.is_stopped());
    }

    #[test]
    fn first_stop_is_not_suppressed_by_a_recent_regular_failure() {
        let recorder = Arc::new(RecordingHandoff::new());
        let mut controller =
            FallbackController::new(Some(recorder.clone()), Duration::from_secs(10));
        let regular = NativeAudioError::Resolution(ResolutionError::NoAudioFormat {
            client: "test",
            reason: "fixture".to_owned(),
        });
        let first = controller.on_failure("same-video", 1.0, &regular).unwrap();
        assert!(!first.stopped);
        let bot = NativeAudioError::Resolution(ResolutionError::BotCheck {
            reason: "Sign in to confirm you're not a bot".to_owned(),
        });
        let stop = controller
            .on_failure("same-video", 1.0, &bot)
            .expect("stop notification must not be duplicate-suppressed");
        assert!(stop.stopped);
        assert_eq!(stop.error_label, "bot_check");
        assert!(controller.is_stopped());
        assert_eq!(recorder.requests().len(), 2);
    }

    #[test]
    fn content_limit_hands_off_without_stopping_everything() {
        let recorder = Arc::new(RecordingHandoff::new());
        let mut controller =
            FallbackController::new(Some(recorder.clone()), Duration::from_millis(100));
        let error = NativeAudioError::Resolution(ResolutionError::AgeRestricted {
            reason: "Sign in to confirm your age".to_owned(),
        });
        let request = controller.on_failure("vid", 0.0, &error).unwrap();
        assert!(!request.stopped);
        assert!(!controller.is_stopped());
        assert_eq!(request.error_label, "age_restricted");
    }
}
