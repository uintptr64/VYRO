//! Ends the process when an explicit quit does not: the shutdown limits only
//! start once the window loop returns, so a stalled loop would otherwise leave
//! the app running unseen.

use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// Longest a quit stays for the stored sign-in's write.
pub(crate) const SIGN_IN_WRITE_LIMIT: Duration = Duration::from_secs(3);

type Step = Arc<dyn Fn() + Send + Sync>;

struct Installed {
    after: Duration,
    save: Step,
    release: Step,
    /// Whether the stored sign-in is still being written.
    writing: Box<dyn Fn() -> bool + Send + Sync>,
    end: Box<dyn Fn(&'static str) + Send + Sync>,
}

/// The timer behind an explicit quit. Does nothing until [`Self::install`].
#[derive(Default)]
pub struct QuitBackstop {
    installed: OnceLock<Installed>,
    /// When to give up, once a quit was asked for.
    deadline: Mutex<Option<Instant>>,
    stage: Mutex<&'static str>,
}

impl QuitBackstop {
    pub(crate) fn install(
        &self,
        after: Duration,
        save: Step,
        release: Step,
        writing: Box<dyn Fn() -> bool + Send + Sync>,
        end: Box<dyn Fn(&'static str) + Send + Sync>,
    ) {
        let _ = self.installed.set(Installed { after, save, release, writing, end });
    }

    /// Starts the timer; later calls do not move it.
    pub(crate) fn arm(self: &Arc<Self>) {
        let Some(installed) = self.installed.get() else { return };
        {
            let mut deadline = self.lock_deadline();
            if deadline.is_some() {
                return;
            }
            *deadline = Some(Instant::now() + installed.after);
        }
        self.enter("window loop");
        let this = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name("ytm-quit-backstop".to_owned())
            .spawn(move || this.run())
        {
            ytm_log::warn!("could not start the quit timer: {error}");
        }
    }

    /// Records what the quit is doing now.
    pub(crate) fn enter(&self, stage: &'static str) {
        *self.stage.lock().unwrap_or_else(PoisonError::into_inner) = stage;
    }

    /// Leaves a running shutdown at least `limit` from now, its own time limits.
    pub(crate) fn allow(&self, limit: Duration) {
        if let Some(deadline) = self.lock_deadline().as_mut() {
            *deadline = (*deadline).max(Instant::now() + limit);
        }
    }

    /// The shutdown is over and everything is saved: the caller ends the process.
    pub(crate) fn disarm(&self) {
        *self.lock_deadline() = None;
    }

    fn lock_deadline(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.deadline.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self) {
        let asked = Instant::now();
        loop {
            let Some(deadline) = *self.lock_deadline() else { return };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // A sign-out or renewed session alone may take longer.
                let writing = self.installed.get().is_some_and(|installed| (installed.writing)());
                if writing && asked.elapsed() < SIGN_IN_WRITE_LIMIT {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                break;
            }
            std::thread::sleep(left);
        }
        let Some(installed) = self.installed.get() else { return };
        let stage = *self.stage.lock().unwrap_or_else(PoisonError::into_inner);
        // Whatever is stuck may hold a lock these need, so none of it is waited
        // for beyond a short limit.
        bounded(Duration::from_millis(180), &installed.save);
        let log: Step = Arc::new(move || {
            ytm_log::warn!("quit did not finish (stuck in: {stage}); ending the process");
            if let Some(logger) = ytm_log::global() {
                let _ = logger.flush();
            }
        });
        bounded(Duration::from_millis(30), &log);
        bounded(Duration::from_millis(30), &installed.release);
        (installed.end)(stage);
    }
}

/// Runs `step` on its own thread and waits at most `limit` for it.
fn bounded(limit: Duration, step: &Step) {
    let step = Arc::clone(step);
    let (done, ack) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("ytm-quit-step".to_owned()).spawn(move || {
        step();
        let _ = done.send(());
    });
    if spawned.is_ok() {
        let _ = ack.recv_timeout(limit);
    }
}
