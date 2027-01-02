//! Fixed-window rate limiting reproducing `@fastify/rate-limit`'s in-memory store.
//!
//! A window starts on the first request for a key and lasts the full window; further
//! requests increment the counter and the TTL counts down from the window start. The
//! response headers and the 429 message are the ones fastify emitted
//! (`x-ratelimit-limit`, `x-ratelimit-remaining`, `x-ratelimit-reset`, `retry-after`
//! and `Rate limit exceeded, retry in <humanized>`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Limits from the spec (§13.1/§13.2, F243–F248).
pub(crate) const GLOBAL_MAX: u32 = 100;
pub(crate) const GLOBAL_WINDOW: Duration = Duration::from_secs(60);
pub(crate) const AUTH_MAX: u32 = 5;
pub(crate) const AUTH_WINDOW: Duration = Duration::from_secs(60);
pub(crate) const PLAYLISTS_MAX: u32 = 1;
pub(crate) const PLAYLISTS_WINDOW: Duration = Duration::from_secs(30);
pub(crate) const STATE_MAX: u32 = 1;
pub(crate) const STATE_WINDOW: Duration = Duration::from_secs(5);
pub(crate) const COMMAND_MAX: u32 = 2;
pub(crate) const COMMAND_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
struct Window {
    count: u32,
    start: Instant,
    window: Duration,
}

/// The result of one rate-limit check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RateOutcome {
    pub allowed: bool,
    pub max: u32,
    pub remaining: u32,
    /// `x-ratelimit-reset`, in whole seconds (ceiling).
    pub reset_seconds: u64,
    /// `retry-after`, present only when the limit is exceeded.
    pub retry_after_seconds: Option<u64>,
    /// The remaining window in milliseconds, for the humanized message.
    pub ttl_ms: u64,
}

impl RateOutcome {
    /// The exact 429 message fastify produced.
    pub(crate) fn message(&self) -> String {
        format!("Rate limit exceeded, retry in {}", humanize_ms(self.ttl_ms))
    }
}

/// Humanizes a millisecond duration the way `@lukeed/ms`'s `format(ms, true)` does.
pub(crate) fn humanize_ms(ms: u64) -> String {
    let abs = ms;
    if abs < 1_000 {
        return format!("{ms} ms");
    }
    if abs < 60_000 {
        let value = round_half_up(abs as f64 / 1_000.0);
        return plural(value, "second");
    }
    if abs < 3_600_000 {
        let value = round_half_up(abs as f64 / 60_000.0);
        return plural(value, "minute");
    }
    if abs < 86_400_000 {
        let value = round_half_up(abs as f64 / 3_600_000.0);
        return plural(value, "hour");
    }
    if abs < 31_536_000_000 {
        let value = round_half_up(abs as f64 / 86_400_000.0);
        return plural(value, "day");
    }
    let value = round_half_up(abs as f64 / 31_536_000_000.0);
    plural(value, "year")
}

fn round_half_up(value: f64) -> i64 {
    // @lukeed/ms: `(val | 0) === val ? val : ~~(val + 0.5)`
    if value.fract() == 0.0 { value as i64 } else { (value + 0.5) as i64 }
}

fn plural(value: i64, unit: &str) -> String {
    if value == 1 { format!("{value} {unit}") } else { format!("{value} {unit}s") }
}

/// All rate-limit buckets for one running server.
#[derive(Debug, Default)]
pub(crate) struct RateLimiter {
    windows: HashMap<String, Window>,
}

impl RateLimiter {
    /// Checks and records one request for `key` at `now`.
    pub(crate) fn check(
        &mut self,
        key: String,
        max: u32,
        window: Duration,
        now: Instant,
    ) -> RateOutcome {
        if self.windows.len() > 512 {
            self.windows
                .retain(|_, entry| now.saturating_duration_since(entry.start) < entry.window);
        }
        let entry = match self.windows.get(&key) {
            Some(existing) if now.saturating_duration_since(existing.start) < existing.window => {
                let mut updated = existing.clone();
                updated.count = updated.count.saturating_add(1);
                updated
            }
            _ => Window { count: 1, start: now, window },
        };
        let elapsed = now.saturating_duration_since(entry.start);
        let ttl = entry.window.saturating_sub(elapsed);
        let ttl_ms = ttl.as_millis() as u64;
        let reset_seconds = ttl.as_secs_f64().ceil() as u64;
        let exceeded = entry.count > max;
        let remaining = max.saturating_sub(entry.count);
        self.windows.insert(key, entry);
        RateOutcome {
            allowed: !exceeded,
            max,
            remaining,
            reset_seconds,
            retry_after_seconds: exceeded.then_some(reset_seconds),
            ttl_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_request_starts_the_window_and_headers_match_fastify() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();
        let first = limiter.check("k".into(), 1, Duration::from_secs(5), start);
        assert!(first.allowed);
        assert_eq!(first.max, 1);
        assert_eq!(first.remaining, 0);
        assert_eq!(first.reset_seconds, 5);
        assert_eq!(first.retry_after_seconds, None);

        let second =
            limiter.check("k".into(), 1, Duration::from_secs(5), start + Duration::from_millis(50));
        assert!(!second.allowed);
        assert_eq!(second.remaining, 0);
        assert_eq!(second.reset_seconds, 5);
        assert_eq!(second.retry_after_seconds, Some(5));
        assert_eq!(second.message(), "Rate limit exceeded, retry in 5 seconds");
    }

    #[test]
    fn window_expiry_resets_the_counter() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();
        assert!(limiter.check("k".into(), 2, Duration::from_secs(1), start).allowed);
        assert!(
            limiter
                .check("k".into(), 2, Duration::from_secs(1), start + Duration::from_millis(500))
                .allowed
        );
        let blocked = limiter.check(
            "k".into(),
            2,
            Duration::from_secs(1),
            start + Duration::from_millis(999),
        );
        assert!(!blocked.allowed);
        assert_eq!(blocked.retry_after_seconds, Some(1));
        // At exactly one second the window has expired.
        let after =
            limiter.check("k".into(), 2, Duration::from_secs(1), start + Duration::from_secs(1));
        assert!(after.allowed);
        assert_eq!(after.remaining, 1);
        assert_eq!(after.reset_seconds, 1);
    }

    #[test]
    fn keys_are_independent() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();
        assert!(limiter.check("a".into(), 1, Duration::from_secs(5), start).allowed);
        assert!(limiter.check("b".into(), 1, Duration::from_secs(5), start).allowed);
        assert!(!limiter.check("a".into(), 1, Duration::from_secs(5), start).allowed);
    }

    #[test]
    fn humanized_durations_match_lukeed_ms() {
        assert_eq!(humanize_ms(500), "500 ms");
        assert_eq!(humanize_ms(1_000), "1 second");
        assert_eq!(humanize_ms(5_000), "5 seconds");
        assert_eq!(humanize_ms(60_000), "1 minute");
        assert_eq!(humanize_ms(120_000), "2 minutes");
        assert_eq!(humanize_ms(3_600_000), "1 hour");
        assert_eq!(humanize_ms(90_000), "2 minutes");
    }
}
