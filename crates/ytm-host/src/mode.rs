//! How frames reach the screen, chosen at start: `--present=`, else the
//! "Graphics mode" setting, else [`AUTOMATIC`].
//!
//! Some GPU overlays react to one way of presenting; Composition is the default
//! and Window (`--present=window` or Classic) is the fallback.

use std::time::{Duration, Instant};

/// What "Automatic" means. Change this one line to turn the default back to
/// [`PresentMode::Window`].
pub const AUTOMATIC: PresentMode = PresentMode::Composition;

/// This many device losses within [`LOSS_WINDOW`] end composition.
const LOSSES: usize = 2;
const LOSS_WINDOW: Duration = Duration::from_secs(600);

/// The choices of `--present=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentMode {
    /// A flip-model swap chain on the window.
    Window,
    /// A premultiplied swap chain on a DirectComposition visual.
    Composition,
    /// As `Window`, drawn by Microsoft's software rasteriser: no GPU device.
    Warp,
}

impl PresentMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Composition => "composition",
            Self::Warp => "warp",
        }
    }

    /// The mode and where it came from. The last known `--present=` wins over
    /// the setting (`composition` or `classic`; anything else is automatic).
    pub fn choose<S: AsRef<str>>(
        args: impl IntoIterator<Item = S>,
        setting: Option<&str>,
    ) -> (Self, &'static str) {
        let argument = args
            .into_iter()
            .filter_map(|arg| arg.as_ref().strip_prefix("--present=").map(str::to_owned))
            .last()
            .and_then(|value| {
                [Self::Window, Self::Composition, Self::Warp]
                    .into_iter()
                    .find(|mode| mode.name() == value)
            });
        match (argument, setting) {
            (Some(mode), _) => (mode, "start argument"),
            (None, Some("composition")) => (Self::Composition, "setting"),
            (None, Some("classic")) => (Self::Window, "setting"),
            (None, _) => (AUTOMATIC, "automatic"),
        }
    }
}

/// Device losses while presenting through composition.
#[derive(Debug, Default)]
pub struct Losses(Vec<Instant>);

impl Losses {
    /// Records one; `true` when composition should be given up.
    pub fn too_many(&mut self, now: Instant) -> bool {
        self.0.retain(|at| now.saturating_duration_since(*at) < LOSS_WINDOW);
        self.0.push(now);
        self.0.len() >= LOSSES
    }
}

/// `--frame-latency=1|2`: frames the swap chain may hold ahead. 1 (default) is
/// the quickest to answer input; 2 gives a frame that runs long another refresh
/// of slack, at the price of one more refresh from input to screen.
pub fn frame_latency<S: AsRef<str>>(args: impl IntoIterator<Item = S>) -> u32 {
    let two = args.into_iter().any(|arg| arg.as_ref() == "--frame-latency=2");
    if two { 2 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_latency_is_one_unless_two_is_asked_for() {
        assert_eq!(frame_latency(["app"]), 1);
        assert_eq!(frame_latency(["--frame-latency=2"]), 2);
        assert_eq!(frame_latency(["--frame-latency=9"]), 1);
    }

    #[test]
    fn the_argument_wins_over_the_setting_and_automatic_is_the_rest() {
        let mode = |args: &[&str], setting| PresentMode::choose(args, setting).0;
        assert_eq!(mode(&[], None), AUTOMATIC);
        assert_eq!(mode(&[], Some("automatic")), AUTOMATIC);
        assert_eq!(mode(&[], Some("classic")), PresentMode::Window);
        assert_eq!(mode(&[], Some("composition")), PresentMode::Composition);
        assert_eq!(mode(&["--present=window"], Some("composition")), PresentMode::Window);
        let twice = ["--present=composition", "--present=warp"];
        assert_eq!(mode(&twice, Some("classic")), PresentMode::Warp);
        assert_eq!(mode(&["--present=vulkan"], Some("classic")), PresentMode::Window);
    }

    #[test]
    fn composition_is_given_up_after_losses_close_together() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut losses = Losses::default();
        assert!(!losses.too_many(at(0)));
        assert!(!losses.too_many(at(700)), "long ago");
        assert!(losses.too_many(at(720)));
    }
}
