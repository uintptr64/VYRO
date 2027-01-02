//! `ytm-log` — file logging, rotation, levels, a panic hook and redaction (spec §24,
//! F339–F341, F345).
//!
//! The original used `electron-log` with one file transport (`main.log`) and two console
//! formats, plus a hook that was supposed to keep URLs out of the file. This crate keeps the
//! observable behaviour and fixes what was broken:
//!
//! * **Formats** are the original's, character for character (F339):
//!   `[main][info] text` on the console and
//!   `[2026-07-29 12:34:56.789][main][info] text` in the file, plus
//!   `Event <source>#<name> recorded` for event records.
//!   The timestamp is UTC rather than local time — see the deviations below.
//! * **Redaction** runs on every sink: URL paths, `Cookie`/`Authorization` headers, `Bearer`
//!   tokens, credential-shaped `name=value` pairs and JWT-shaped strings, and lines containing
//!   `Third-party cookie will be blocked.` are dropped (F340).
//! * **Rotation** exists because a desktop app that logs to one file forever is a disk-space
//!   bug. It is size-based and rotates inline, so it never needs a background thread.
//! * **The panic hook** writes the panic, marks the process crashed and flushes the file; the
//!   app then calls `PanicHook::run_callbacks`, which isolates each cleanup callback — the
//!   half of the original's crash path that belongs to a logger (F341, F345).
//!
//! # Layout
//!
//! ```text
//! <log dir>/main.log       the live file
//! <log dir>/main.1.log     previous file
//! <log dir>/main.<n>.log   … up to max_files
//! ```
//!
//! `<log dir>` is `%APPDATA%\vyro\logs` on Windows,
//! `~/Library/Logs/vyro` on macOS and
//! `$XDG_STATE_HOME/vyro/log` (else `~/.local/state/…`) on Linux;
//! `YTMD_LOG_DIR` overrides all of it. Files are created lazily on the first line, so
//! constructing the logger costs one allocation.
//!
//! # Example
//!
//! ```no_run
//! use ytm_log::{Logger, LoggerConfig, Level, set_global, info};
//!
//! let logger = Logger::new(LoggerConfig::new("/tmp/vyro-logs").with_level(Level::Debug)).unwrap();
//! set_global(logger.clone()).unwrap();
//! info!("StateManager initialised");
//! let hook = ytm_log::install_panic_hook(logger);
//! hook.add_crash_callback(|| {
//!     // a good place to release a lock or write a crash marker
//! });
//! // …later, after catching a panic yourself:
//! hook.run_callbacks();
//! ```
//!
//! # Deviations from the original
//!
//! * **UTC, not local time.** A correct local-time conversion needs a timezone database; the
//!   format is otherwise identical. If the UI ever shows log times, it converts.
//! * **Redaction actually happens.** The original's hook ran only for the file transport and
//!   only for boxed strings, which never matched, so it redacted nothing (F340 `[UNCLEAR]`).
//!   The rewrite applies it everywhere and adds credential shapes, because the companion
//!   server writes bearer tokens into the same process.
//! * **Rotation** is new (the original used `electron-log`'s defaults, which rotated by size
//!   with a `main.old.log` name). The names are `main.<n>.log` so an operator can see the age
//!   order at a glance.
//! * **Levels** keep `error/warn/info/debug` and fold `electron-log`'s `verbose` into `debug`
//!   and `silly` into `trace`. `Level::parse` still accepts the old spellings.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod level;
pub mod logger;
pub mod panic_hook;
pub mod paths;
pub mod redact;
pub mod time;

pub use level::{Level, ProcessType};
pub use logger::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_FILES, LogError, Logger, LoggerConfig, global, log_at_global,
    set_global,
};
pub use panic_hook::{PanicHook, clear_crashed, crashed};
pub use paths::{LOG_DIR_ENV, LOG_FILE, LogPaths};
pub use redact::{DROP_MARKER, REDACTED, Redactor};
pub use time::Timestamp;

/// Installs the panic hook for `logger`.
///
/// A free function so the app does not need to name [`panic_hook::PanicHook`].
pub fn install_panic_hook(logger: Logger) -> PanicHook {
    PanicHook::install(logger)
}

/// Writes an error line through the global logger.
#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => {
        $crate::log_at_global($crate::Level::Error, format_args!($($arg)*))
    };
}

/// Writes a warning line through the global logger.
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {
        $crate::log_at_global($crate::Level::Warn, format_args!($($arg)*))
    };
}

/// Writes an info line through the global logger.
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {
        $crate::log_at_global($crate::Level::Info, format_args!($($arg)*))
    };
}

/// Writes a debug line through the global logger.
#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => {
        $crate::log_at_global($crate::Level::Debug, format_args!($($arg)*))
    };
}

/// Writes a trace line through the global logger.
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {
        $crate::log_at_global($crate::Level::Trace, format_args!($($arg)*))
    };
}
