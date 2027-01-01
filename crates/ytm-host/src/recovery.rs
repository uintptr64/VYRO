//! What to do after the graphics device is lost: retry the GPU a few times (a
//! driver update takes a moment), then fall back to WARP, backing off and never
//! giving up.

use std::time::{Duration, Instant};

const HARDWARE_ATTEMPTS: u32 = 3;
const FIRST_DELAY: Duration = Duration::from_millis(250);
const MAX_DELAY: Duration = Duration::from_secs(5);

/// Which Direct3D driver to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    /// The GPU.
    Hardware,
    /// Microsoft's software rasteriser.
    Warp,
}

/// Retry state while no device exists.
#[derive(Debug, Default)]
pub struct Recovery {
    attempts: u32,
    retry_at: Option<Instant>,
}

impl Recovery {
    /// The driver to try now, or `None` while backing off.
    pub fn next(&self, now: Instant) -> Option<Driver> {
        if self.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        Some(if self.attempts < HARDWARE_ATTEMPTS { Driver::Hardware } else { Driver::Warp })
    }

    /// Time left to back off; `None` when an attempt is due.
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.retry_at.and_then(|at| at.checked_duration_since(now)).filter(|left| !left.is_zero())
    }

    /// Records a failed attempt and returns when to try again.
    pub fn failed(&mut self, now: Instant) -> Duration {
        let delay = FIRST_DELAY.saturating_mul(1 << self.attempts.min(8)).min(MAX_DELAY);
        self.attempts = self.attempts.saturating_add(1);
        self.retry_at = Some(now + delay);
        delay
    }
}

/// How often a device that fell back to WARP looks for the GPU again.
const HARDWARE_RETRY: Duration = Duration::from_secs(60);

/// A driver update can outlast the attempts above, and software drawing must
/// not then last until the next start.
#[derive(Debug, Default)]
pub struct HardwareRetry {
    next: Option<Instant>,
}

impl HardwareRetry {
    /// Call while drawing on WARP; `true` when the GPU is worth asking for.
    pub fn due(&mut self, now: Instant) -> bool {
        let next = *self.next.get_or_insert(now + HARDWARE_RETRY);
        let due = now >= next;
        if due {
            self.next = Some(now + HARDWARE_RETRY);
        }
        due
    }
}

/// Tracks a swap chain's frame-latency waitable: it must be waited on exactly
/// once per present, or later waits run into their timeout.
#[derive(Debug, Default)]
pub struct FrameLatency {
    ready: bool,
}

impl FrameLatency {
    /// Whether to wait before drawing the next frame.
    pub fn must_wait(&self) -> bool {
        !self.ready
    }

    /// The wait succeeded: a slot is free until the next present.
    pub fn waited(&mut self) {
        self.ready = true;
    }

    /// A frame was presented and used the slot.
    pub fn presented(&mut self) {
        self.ready = false;
    }
}

/// Counts losses that no presented frame has ended, and says once when to give
/// the renderer up.
#[derive(Debug, Default)]
pub struct GiveUp {
    losses: u32,
    presented: bool,
}

/// Losses in a row after which the application is told.
const LOSSES: u32 = 8;

impl GiveUp {
    /// A frame reached the screen; `true` the first time.
    pub fn presented(&mut self) -> bool {
        self.losses = 0;
        !std::mem::replace(&mut self.presented, true)
    }

    /// A real attempt to recover, never a back-off wait; `true` when it is one
    /// too many.
    pub fn attempt(&mut self) -> bool {
        self.losses = self.losses.saturating_add(1);
        self.losses == LOSSES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_is_retried_then_warp_with_bounded_backoff() {
        let mut now = Instant::now();
        let mut r = Recovery::default();
        for attempt in 0..20 {
            let want = if attempt < 3 { Driver::Hardware } else { Driver::Warp };
            assert_eq!(r.next(now), Some(want));
            let delay = r.failed(now);
            assert!(delay <= MAX_DELAY);
            assert_eq!(r.next(now), None);
            now += delay;
        }
    }

    #[test]
    fn a_skipped_frame_does_not_wait_twice() {
        let mut latency = FrameLatency::default();
        assert!(latency.must_wait());
        latency.waited();
        assert!(!latency.must_wait(), "nothing presented since the wait");
        latency.presented();
        assert!(latency.must_wait());
    }

    #[test]
    fn only_real_attempts_count_and_warp_comes_before_giving_up() {
        // As the host does it, with a device that never presents a frame.
        let (mut recovery, mut give_up) = (Recovery::default(), GiveUp::default());
        let start = Instant::now();
        let mut now = start;
        let mut drivers = Vec::new();
        loop {
            if let Some(wait) = recovery.remaining(now) {
                // Waking early changes nothing and counts nothing.
                assert_eq!(recovery.next(now), None);
                now += wait.min(Duration::from_millis(100));
                continue;
            }
            let gave_up = give_up.attempt();
            drivers.push(recovery.next(now).unwrap());
            recovery.failed(now);
            if gave_up {
                break;
            }
        }
        let mut expected = vec![Driver::Hardware; HARDWARE_ATTEMPTS as usize];
        expected.resize(LOSSES as usize, Driver::Warp);
        assert_eq!(drivers, expected);
        // 0.25 + 0.5 + 1 + 2 + 4 + 5 + 5 seconds before the last attempt.
        assert_eq!(now - start, Duration::from_millis(17_750));
    }

    #[test]
    fn gives_up_once_after_losses_without_a_frame() {
        let mut give_up = GiveUp::default();
        assert!(give_up.presented());
        assert!(!give_up.presented());
        assert!((1..LOSSES).all(|_| !give_up.attempt()));
        assert!(!give_up.presented());
        assert!((1..LOSSES).all(|_| !give_up.attempt()));
        assert!(give_up.attempt());
        assert!(!give_up.attempt());
    }

    #[test]
    fn warp_looks_for_the_gpu_again_once_a_minute() {
        let mut retry = HardwareRetry::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert!(!retry.due(at(0)) && !retry.due(at(59)));
        assert!(retry.due(at(60)));
        assert!(!retry.due(at(61)) && retry.due(at(121)));
    }
}
