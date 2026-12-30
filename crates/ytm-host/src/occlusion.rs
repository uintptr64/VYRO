//! Whether a window is fully covered, and so not worth drawing.
//!
//! Only the graphics system saying so counts: `Present` answering "occluded",
//! and then every `DXGI_PRESENT_TEST` answering the same. Anything else, an
//! error included, means draw. A wrong "visible" costs some drawing; a wrong
//! "covered" would leave a stale or black window.
//!
//! Windows reports this for some covered states only (a locked session or a
//! display that is off among them); under desktop composition a window hidden
//! behind another is usually still reported visible, and is drawn as before.

use std::time::Duration;

/// How often a covered window is asked whether it is visible again. No event
/// tells us, so this is the longest a returning window waits for its frame.
pub const PROBE_EVERY: Duration = Duration::from_millis(200);

/// Shortest gap between frames while nothing on screen can be seen: without a
/// present there is no vertical sync to pace an animating UI.
pub const COVERED_INTERVAL: Duration = Duration::from_millis(100);

/// One window's state.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Occlusion {
    covered: bool,
}

impl Occlusion {
    pub fn covered(self) -> bool {
        self.covered
    }

    /// A `Present` or test answered. A window not yet shown is never covered:
    /// its first frame must not be held back.
    pub fn answered(&mut self, occluded: bool, revealed: bool) {
        self.covered = occluded && revealed;
    }
}

/// Whether frames should be slowed: at least one window is covered and none
/// that is on screen can be seen. `windows` is `(on screen, state)`.
pub fn all_covered(windows: impl IntoIterator<Item = (bool, Occlusion)>) -> bool {
    let mut any = false;
    for (on_screen, occlusion) in windows {
        if on_screen {
            if !occlusion.covered() {
                return false;
            }
            any = true;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covered_only_on_a_clear_answer_for_a_shown_window() {
        let mut o = Occlusion::default();
        assert!(!o.covered());
        o.answered(true, false);
        assert!(!o.covered(), "the first frame is never held back");
        o.answered(true, true);
        assert!(o.covered());
        o.answered(false, true);
        assert!(!o.covered());
    }

    #[test]
    fn one_visible_window_keeps_the_pace() {
        let mut covered = Occlusion::default();
        covered.answered(true, true);
        let seen = Occlusion::default();
        assert!(all_covered([(true, covered)]));
        assert!(all_covered([(true, covered), (false, seen)]));
        assert!(!all_covered([(true, covered), (true, seen)]));
        assert!(!all_covered([(false, seen)]));
        assert!(!all_covered([]));
    }
}
