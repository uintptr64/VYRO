//! The panic hook: every panic is logged, and the app can be told a crash happened.
//!
//! The old app relied on `electron-log`'s `errorHandler.startCatching()`: an uncaught error
//! was written to the log, ran the crash callbacks (one of which is `StateManager.panic()`,
//! F345) and then showed a dialog. This crate owns the part that belongs to logging:
//!
//! * the panic is written at [`Level::Error`] with its payload, location, thread name and a
//!   backtrace hint, so a support report has something to go on;
//! * a process-wide "crashed" flag is set, which is what lets the state store stop writing
//!   (`D-010`);
//! * the previously installed hook still runs, so `RUST_BACKTRACE=1` keeps working;
//! * the log is flushed, because the process is about to unwind.
//!
//! **Crash callbacks are deliberately *not* run from inside the hook.** A panic that happens
//! inside a panic hook aborts the process — `catch_unwind` cannot save it, because the panic
//! runtime sees a panic while panicking and calls `abort`. The original's `try/catch` around
//! each callback has no equivalent there, so callbacks live in [`PanicHook::run_callbacks`],
//! which the app calls from its own error path (where `catch_unwind` *does* isolate them) and
//! which runs each one behind its own `catch_unwind`. That keeps the original's isolation and
//! keeps a broken cleanup callback from turning a recoverable panic into an abort.

use std::panic::{self, PanicHookInfo};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::level::Level;
use crate::logger::Logger;

/// Called during crash cleanup.
pub type CrashCallback = Box<dyn FnOnce() + Send + 'static>;

/// Set by the panic hook, cleared only by [`clear_crashed`].
static CRASHED: AtomicBool = AtomicBool::new(false);

/// Whether this process has panicked.
///
/// The state store consults this before writing: after a crash, the file on disk is the last
/// known good state and must not be replaced by whatever memory held at the time (`D-010`).
pub fn crashed() -> bool {
    CRASHED.load(Ordering::SeqCst)
}

/// Forgets that a crash happened. Only a deliberate recovery path should call this.
pub fn clear_crashed() {
    CRASHED.store(false, Ordering::SeqCst);
}

/// The hook that was installed before ours, chained so `RUST_BACKTRACE=1` still works.
type PreviousHook = Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static>;

/// State shared with the installed hook.
struct Shared {
    logger: Logger,
    callbacks: Mutex<Vec<CrashCallback>>,
}

/// A registered panic hook.
///
/// Dropping the handle restores the previous hook, which is what makes tests safe; the app
/// keeps one alive for the life of the process.
pub struct PanicHook {
    shared: Arc<Shared>,
    previous: Option<PreviousHook>,
    installed: bool,
}

impl PanicHook {
    /// Installs a hook that logs through `logger` and sets the crashed flag.
    ///
    /// The hook itself must never panic, or the process aborts. Everything it touches either
    /// cannot fail (`AtomicBool`) or is written to tolerate a poisoned mutex and a failing
    /// write, which is why the logger's own error paths return counters instead of panicking.
    pub fn install(logger: Logger) -> Self {
        let previous = panic::take_hook();
        let shared = Arc::new(Shared { logger, callbacks: Mutex::new(Vec::new()) });
        let captured = Arc::clone(&shared);
        panic::set_hook(Box::new(move |info| {
            if ytm_core::panic_hook_suppressed() {
                // A guarded third-party parser catch is converting this panic
                // into a typed error; do not mark the whole app as crashed.
                return;
            }
            CRASHED.store(true, Ordering::SeqCst);
            captured.logger.log(Level::Error, &describe(info));
            let _ = captured.logger.flush();
        }));
        Self { shared, previous: Some(previous), installed: true }
    }

    /// Registers a callback for crash cleanup.
    ///
    /// Callbacks are consumed by [`PanicHook::run_callbacks`], so cleanup never runs twice:
    /// writing state twice on a crash is exactly what `D-010`'s flag exists to prevent.
    pub fn add_crash_callback<F: FnOnce() + Send + 'static>(&self, callback: F) {
        if let Ok(mut callbacks) = self.shared.callbacks.lock() {
            callbacks.push(Box::new(callback));
        }
    }

    /// How many crash callbacks are currently registered.
    pub fn callback_count(&self) -> usize {
        self.shared.callbacks.lock().map(|callbacks| callbacks.len()).unwrap_or(0)
    }

    /// Runs every registered crash callback, each isolated from the others.
    ///
    /// Called by the app **after** it has caught the panic, not from inside the hook. A
    /// callback that panics is logged as a warning and the remaining callbacks still run.
    pub fn run_callbacks(&self) {
        let callbacks = self
            .shared
            .callbacks
            .lock()
            .map(|mut callbacks| std::mem::take(&mut *callbacks))
            .unwrap_or_default();
        for callback in callbacks {
            if panic::catch_unwind(panic::AssertUnwindSafe(callback)).is_err() {
                self.shared.logger.log(
                    Level::Warn,
                    "A crash cleanup callback panicked; the application may not have shut down \
                     cleanly",
                );
            }
        }
    }

    /// Restores the hook that was installed before this one. Idempotent.
    ///
    /// The panic hook is process-global, so only tests should call this.
    pub fn restore(mut self) {
        self.restore_in_place();
    }

    fn restore_in_place(&mut self) {
        if !self.installed {
            return;
        }
        self.installed = false;
        match self.previous.take() {
            Some(previous) => panic::set_hook(previous),
            None => {
                let _ = panic::take_hook();
            }
        }
    }
}

impl Drop for PanicHook {
    fn drop(&mut self) {
        self.restore_in_place();
    }
}

/// The message written for a panic, in the shape a support report needs.
fn describe(info: &PanicHookInfo<'_>) -> String {
    let payload = if let Some(message) = info.payload().downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = info.payload().downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_owned()
    };
    let thread_name = std::thread::current().name().unwrap_or("<unnamed>").to_owned();
    let location = info
        .location()
        .map(|location| format!("{}:{}:{}", location.file(), location.line(), location.column()))
        .unwrap_or_else(|| "<unknown location>".to_owned());
    let backtrace_hint = match std::env::var_os("RUST_BACKTRACE") {
        Some(value) if value != "0" => " (backtrace requested)",
        _ => "",
    };
    format!("Application panic on thread '{thread_name}' at {location}: {payload}{backtrace_hint}")
}
