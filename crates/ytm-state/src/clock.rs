//! A clock the state store reads, so the 30 s debounce is testable without sleeping.
//!
//! The original used `setTimeout`, which meant nothing about `StateManager` could be tested
//! without waiting 30 real seconds. Here the store asks a [`Clock`] for the time and the
//! debounce is a deadline comparison, so a test advances a [`ManualClock`] and gets the same
//! behaviour in microseconds.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// A monotonic millisecond clock.
pub trait Clock: Send + Sync {
    /// Milliseconds since an arbitrary origin. Only differences are meaningful.
    fn now_ms(&self) -> u64;
}

/// The real clock: milliseconds since the process started (monotonic, immune to clock jumps).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock {
    origin: Option<Instant>,
}

impl SystemClock {
    /// A clock whose origin is now.
    pub fn new() -> Self {
        Self { origin: Some(Instant::now()) }
    }

    /// A clock whose origin is set on first use, so `Default` is cheap in a struct literal.
    pub fn lazy() -> Self {
        Self { origin: None }
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        match self.origin {
            Some(origin) => origin.elapsed().as_millis().min(u64::MAX as u128) as u64,
            // A `Default`-constructed clock: measure from a process-wide origin so two of them
            // agree (this is the case a `#[derive(Default)]` struct field hits).
            None => {
                static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
                let origin = *ORIGIN.get_or_init(Instant::now);
                origin.elapsed().as_millis().min(u64::MAX as u128) as u64
            }
        }
    }
}

/// A clock a test moves by hand. Shared handles clone the same time.
#[derive(Debug, Clone, Default)]
pub struct ManualClock {
    now_ms: Arc<AtomicU64>,
}

impl ManualClock {
    /// A clock at `0`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Moves the clock forward by `delta_ms` and returns the new time.
    pub fn advance(&self, delta_ms: u64) -> u64 {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst) + delta_ms
    }

    /// Sets the clock to an absolute time.
    pub fn set(&self, now_ms: u64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// A shared clock, as the store holds it.
pub type SharedClock = Arc<dyn Clock>;

/// Wraps a clock for the store.
pub fn shared<C: Clock + 'static>(clock: C) -> SharedClock {
    Arc::new(clock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manual_clock_moves_only_when_told() {
        let clock = ManualClock::new();
        assert_eq!(clock.now_ms(), 0);
        assert_eq!(clock.advance(1_500), 1_500);
        assert_eq!(clock.now_ms(), 1_500);
        clock.set(10);
        assert_eq!(clock.now_ms(), 10);
    }

    #[test]
    fn cloned_manual_clocks_share_one_time() {
        let clock = ManualClock::new();
        let clone = clock.clone();
        clock.advance(30_000);
        assert_eq!(clone.now_ms(), 30_000);
    }

    #[test]
    fn the_system_clock_is_monotonic_per_instance() {
        let clock = SystemClock::new();
        let first = clock.now_ms();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(clock.now_ms() >= first);
    }

    #[test]
    fn a_default_system_clock_still_works() {
        let clock = SystemClock::lazy();
        let first = clock.now_ms();
        assert!(clock.now_ms() >= first);
    }
}
