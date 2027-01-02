//! Splash status mapping and fade state machine (F352, F356).
//!
//! The splash is an overlay that appears while the player host is starting and
//! fades out over 0.25 s once it reports ready. It is driven only by events after
//! the first frame: startup never waits for a splash or an animation.

use std::time::{Duration, Instant};

use ytm_core::ViewStatus;

/// F352 — page loading status text.
pub const STATUS_LOADING: &str = "Connecting to YouTube Music...";
/// F352 — page loaded, waiting for the playback hooks.
pub const STATUS_WAITING: &str = "Getting the player ready...";
/// F352 — player ready.
pub const STATUS_READY: &str = "Ready";
/// F356 — splash fade-out duration.
pub const FADE_DURATION: Duration = Duration::from_millis(250);
/// F354 — slow-load warning threshold.
pub const SLOW_AFTER: Duration = Duration::from_secs(5);

/// The original splash status string for a `ViewStatus`.
pub const fn status_text(status: ViewStatus) -> &'static str {
    match status {
        ViewStatus::Loading => STATUS_LOADING,
        ViewStatus::Hooking => STATUS_WAITING,
        ViewStatus::Ready => STATUS_READY,
        ViewStatus::LoadFailed => STATUS_LOADING,
    }
}

/// What the app should paint for the splash this frame.
#[derive(Debug, Clone, PartialEq)]
pub enum SplashVisual {
    /// Nothing to draw.
    Hidden,
    /// Splash visible with the given status and opacity.
    Showing {
        /// Status string (one of the three original strings).
        text: &'static str,
        /// Show the slow-load warning (after 5 s).
        slow: bool,
        /// 1.0 while visible, fading to 0.0 over [`FADE_DURATION`].
        alpha: f32,
    },
    /// Load failure message.
    Error {
        /// Safe error detail.
        message: String,
        /// Opacity (1.0).
        alpha: f32,
    },
}

/// Pure splash visibility/fade state.
#[derive(Debug)]
pub struct SplashState {
    created_at: Instant,
    visible_since: Option<Instant>,
    fade_since: Option<Instant>,
}

impl Default for SplashState {
    fn default() -> Self {
        Self { created_at: Instant::now(), visible_since: None, fade_since: None }
    }
}

impl SplashState {
    /// Creates a hidden splash.
    pub fn new() -> Self {
        Self::default()
    }

    fn is_slow(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at)
            >= SLOW_AFTER.saturating_sub(Duration::from_millis(10))
    }

    /// Whether the splash is currently visible or fading.
    pub fn is_visible(&self) -> bool {
        self.visible_since.is_some()
    }

    /// Advances the state from the runtime's current view status and host availability.
    pub fn update(
        &mut self,
        now: Instant,
        status: Option<ViewStatus>,
        host_starting: bool,
        load_error: Option<&str>,
    ) -> SplashVisual {
        if matches!(status, Some(ViewStatus::LoadFailed)) {
            if self.visible_since.is_none() {
                self.visible_since = Some(now);
            }
            self.fade_since = None;
            return SplashVisual::Error {
                message: load_error.unwrap_or("unknown error").to_string(),
                alpha: 1.0,
            };
        }
        let active =
            host_starting || matches!(status, Some(ViewStatus::Loading | ViewStatus::Hooking));
        if active {
            let _started = *self.visible_since.get_or_insert(now);
            self.fade_since = None;
            let slow = self.is_slow(now);
            let effective = if host_starting && matches!(status, None | Some(ViewStatus::Ready)) {
                ViewStatus::Loading
            } else {
                status.unwrap_or(ViewStatus::Loading)
            };
            return SplashVisual::Showing { text: status_text(effective), slow, alpha: 1.0 };
        }
        let Some(_started) = self.visible_since else {
            return SplashVisual::Hidden;
        };
        if matches!(status, Some(ViewStatus::Ready)) {
            let fade_started = *self.fade_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(fade_started);
            if elapsed >= FADE_DURATION {
                self.visible_since = None;
                self.fade_since = None;
                return SplashVisual::Hidden;
            }
            let alpha = 1.0 - (elapsed.as_secs_f32() / FADE_DURATION.as_secs_f32()).clamp(0.0, 1.0);
            let slow = self.is_slow(now);
            return SplashVisual::Showing { text: STATUS_READY, slow, alpha };
        }
        // Host stopped/idle without ever reaching Ready: hide immediately.
        self.visible_since = None;
        self.fade_since = None;
        SplashVisual::Hidden
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_strings_match_the_original() {
        assert_eq!(status_text(ViewStatus::Loading), "Connecting to YouTube Music...");
        assert_eq!(status_text(ViewStatus::Hooking), "Getting the player ready...");
        assert_eq!(status_text(ViewStatus::Ready), "Ready");
    }

    #[test]
    fn splash_fades_over_a_quarter_second_and_never_blocks() {
        let start = Instant::now();
        let mut state = SplashState::new();
        assert_eq!(state.update(start, None, false, None), SplashVisual::Hidden);
        assert_eq!(
            state.update(start, Some(ViewStatus::Loading), true, None),
            SplashVisual::Showing { text: STATUS_LOADING, slow: false, alpha: 1.0 }
        );
        assert_eq!(
            state.update(start + Duration::from_millis(100), Some(ViewStatus::Hooking), true, None),
            SplashVisual::Showing { text: STATUS_WAITING, slow: false, alpha: 1.0 }
        );
        let ready = start + Duration::from_millis(200);
        let first = state.update(ready, Some(ViewStatus::Ready), false, None);
        match first {
            SplashVisual::Showing { text, alpha, .. } => {
                assert_eq!(text, STATUS_READY);
                assert!((alpha - 1.0).abs() < 0.001);
            }
            other => panic!("expected fade start, got {other:?}"),
        }
        let mid =
            state.update(ready + Duration::from_millis(125), Some(ViewStatus::Ready), false, None);
        match mid {
            SplashVisual::Showing { alpha, .. } => assert!((alpha - 0.5).abs() < 0.05),
            other => panic!("expected mid fade, got {other:?}"),
        }
        assert_eq!(
            state.update(ready + Duration::from_millis(251), Some(ViewStatus::Ready), false, None),
            SplashVisual::Hidden
        );
    }

    #[test]
    fn slow_warning_appears_after_five_seconds_and_errors_are_shown() {
        let start = Instant::now();
        let mut state = SplashState::new();
        let visual =
            state.update(start + Duration::from_secs(5), Some(ViewStatus::Loading), true, None);
        assert!(matches!(visual, SplashVisual::Showing { slow: true, .. }));
        let visual = state.update(
            start + Duration::from_secs(6),
            Some(ViewStatus::LoadFailed),
            false,
            Some("network down"),
        );
        assert_eq!(visual, SplashVisual::Error { message: "network down".to_string(), alpha: 1.0 });
    }
}
