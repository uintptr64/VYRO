//! UI-thread watchdog: if a frame or an event handler runs longer than the
//! limit, the log names it, so a hang on a user's PC can be diagnosed.
//!
//! The report comes from a separate thread because a real hang never returns.
//! Operation names are `&'static str`, so no user data can reach the log.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Longest a frame or handler may run before it is reported.
pub const LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct Running {
    name: &'static str,
    since: Instant,
    reported: bool,
}

type Report = Box<dyn Fn(&'static str, Duration, bool) + Send + Sync>;

/// Watches one thread's operations. Cheap when idle: one mutex per operation
/// and a sleeping thread that wakes twice a second.
pub struct Watchdog {
    running: Mutex<Option<Running>>,
    limit: Duration,
    report: Report,
}

impl Watchdog {
    /// Starts a watchdog; `report(name, elapsed, finished)` is called once when
    /// an operation passes `limit` and once more if it then finishes.
    pub fn start(
        limit: Duration,
        report: impl Fn(&'static str, Duration, bool) + Send + Sync + 'static,
    ) -> Arc<Self> {
        let dog = Arc::new(Self { running: Mutex::new(None), limit, report: Box::new(report) });
        let weak = Arc::downgrade(&dog);
        let poll = (limit / 4).max(Duration::from_millis(10));
        let _ = std::thread::Builder::new()
            .name("ytm-ui-watchdog".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                loop {
                    std::thread::sleep(poll);
                    let Some(dog) = weak.upgrade() else { return };
                    dog.check();
                }
            });
        dog
    }

    fn check(&self) {
        let stalled = {
            let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            match running.as_mut() {
                Some(op) if !op.reported && op.since.elapsed() >= self.limit => {
                    op.reported = true;
                    Some(*op)
                }
                _ => None,
            }
        };
        if let Some(op) = stalled {
            (self.report)(op.name, op.since.elapsed(), false);
        }
    }

    /// Marks `name` as running until the returned guard is dropped. Nested
    /// operations take over and hand back to the outer one.
    pub fn watch(self: &Arc<Self>, name: &'static str) -> Guard {
        let previous = self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(Running { name, since: Instant::now(), reported: false });
        Guard { dog: Arc::clone(self), previous }
    }
}

/// Ends the watched operation when dropped.
pub struct Guard {
    dog: Arc<Watchdog>,
    previous: Option<Running>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let finished = {
            let mut running = self.dog.running.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *running, self.previous)
        };
        if let Some(op) = finished
            && op.since.elapsed() >= self.dog.limit
        {
            (self.dog.report)(op.name, op.since.elapsed(), true);
        }
    }
}

/// Watches `name` on the app's UI thread with the process-wide watchdog, which
/// writes to the log.
pub fn ui(name: &'static str) -> Guard {
    static DOG: OnceLock<Arc<Watchdog>> = OnceLock::new();
    DOG.get_or_init(|| {
        // Test builds only: the end-to-end run asks for a tighter limit.
        let limit = std::env::var("YTMD_UI_STALL_MS")
            .ok()
            .filter(|_| cfg!(debug_assertions))
            .and_then(|ms| ms.parse().ok())
            .map_or(LIMIT, Duration::from_millis);
        Watchdog::start(limit, |name, elapsed, finished| {
            ytm_log::warn!(
                "ui thread {}: {name} took {} ms",
                if finished { "resumed" } else { "stalled" },
                elapsed.as_millis()
            );
            if let Some(logger) = ytm_log::global() {
                let _ = logger.flush();
            }
        })
    })
    .watch(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_a_stall_while_it_is_still_running() {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let dog = Watchdog::start(Duration::from_millis(40), move |name, _, finished| {
            let _ = tx.lock().unwrap().send((name, finished));
        });
        let outer = dog.watch("frame");
        let inner = dog.watch("switch engine");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(("switch engine", false)));
        drop(inner);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(("switch engine", true)));
        drop(outer);
        let quick = dog.watch("quick");
        drop(quick);
        assert!(rx.try_iter().all(|(name, _)| name != "quick"));
    }
}
