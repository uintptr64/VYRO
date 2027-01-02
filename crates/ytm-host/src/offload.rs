//! When a hidden window gives its buffers back, as a decision over a clock.

use std::time::{Duration, Instant};

/// What to do on this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offload {
    /// Visible, or already released.
    Keep,
    /// Hidden; look again after this long.
    Wait(Duration),
    /// Drop the swap chains and trim, once per spell of being hidden.
    Release,
}

/// One window's time spent hidden or minimised.
#[derive(Debug, Default)]
pub struct HiddenTimer {
    since: Option<Instant>,
    released: bool,
}

impl HiddenTimer {
    /// Whether this spell of being hidden has given the buffers back.
    pub fn released(&self) -> bool {
        self.released
    }

    pub fn tick(&mut self, hidden: bool, now: Instant, after: Duration) -> Offload {
        if !hidden {
            *self = Self::default();
            return Offload::Keep;
        }
        let since = *self.since.get_or_insert(now);
        if self.released {
            return Offload::Keep;
        }
        let left = after.saturating_sub(now.saturating_duration_since(since));
        if !left.is_zero() {
            return Offload::Wait(left);
        }
        self.released = true;
        Offload::Release
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AFTER: Duration = Duration::from_secs(15);

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    #[test]
    fn minimised_for_the_delay_releases_once_and_restore_starts_over() {
        let (mut timer, start) = (HiddenTimer::default(), Instant::now());
        assert_eq!(timer.tick(true, start, AFTER), Offload::Wait(AFTER));
        assert_eq!(timer.tick(true, at(start, 5), AFTER), Offload::Wait(Duration::from_secs(10)));
        assert_eq!(timer.tick(true, at(start, 15), AFTER), Offload::Release);
        assert_eq!(timer.tick(true, at(start, 60), AFTER), Offload::Keep);
        assert_eq!(timer.tick(false, at(start, 61), AFTER), Offload::Keep);
        assert_eq!(timer.tick(true, at(start, 62), AFTER), Offload::Wait(AFTER));
        assert_eq!(timer.tick(true, at(start, 77), AFTER), Offload::Release);
    }

    #[test]
    fn quick_toggling_never_releases() {
        let (mut timer, start) = (HiddenTimer::default(), Instant::now());
        for second in 0..120 {
            let hidden = second % 20 < 14;
            assert_ne!(timer.tick(hidden, at(start, second), AFTER), Offload::Release);
        }
    }
}
