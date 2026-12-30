//! The logger: one file sink with rotation, one console sink, and a level filter.
//!
//! Formatting is exactly the original's (F339):
//!
//! ```text
//! console  [main][info] AutoUpdater initialized
//! file     [2026-07-29 12:34:56.789][main][info] AutoUpdater initialized
//! event    Event watchdog#crash recorded
//! ```
//!
//! Everything is `std`. A line costs one `Mutex` acquisition, one `write_all` and one
//! `flush`; nothing is allocated until a line is actually written, and the file is not opened
//! until the first line arrives, so registering the logger at startup costs one boxed
//! struct. Rotation happens inline when a line would take the file past `max_bytes`: the file
//! is closed, `main.<n>.log` files shift up by one, the oldest is removed and a fresh
//! `main.log` is opened on the next write.

use std::fmt::Arguments;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::level::{Level, ProcessType};
use crate::paths::LogPaths;
use crate::redact::Redactor;
use crate::time::Timestamp;

/// Default rotation threshold: 2 MiB, about a week of a normal desktop session.
pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Default number of rotated files kept (plus the live one).
pub const DEFAULT_MAX_FILES: u32 = 5;

/// Why starting the logger failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogError {
    /// No log directory could be resolved and none was given.
    NoDirectory,
    /// The directory or the file could not be created.
    Io(String),
    /// A global logger was already registered.
    AlreadyRegistered,
    /// A rotation or write failed at runtime; the message was dropped.
    Write(String),
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogError::NoDirectory => f.write_str("no log directory could be resolved"),
            LogError::Io(reason) => write!(f, "failed to open the log file: {reason}"),
            LogError::AlreadyRegistered => f.write_str("the global logger has already been set"),
            LogError::Write(reason) => write!(f, "failed to write to the log: {reason}"),
        }
    }
}

impl std::error::Error for LogError {}

/// How to build a [`Logger`].
#[derive(Debug, Clone)]
pub struct LoggerConfig {
    /// Most verbose level written. `Info` by default.
    pub level: Level,
    /// Where the file goes. `None` disables the file sink (console only).
    pub paths: Option<LogPaths>,
    /// Whether to mirror every line to stderr.
    pub console: bool,
    /// Rotate when the live file would exceed this.
    pub max_bytes: u64,
    /// How many rotated files to keep.
    pub max_files: u32,
    /// The process name in every line.
    pub process_type: ProcessType,
}

impl Default for LoggerConfig {
    fn default() -> Self {
        Self {
            level: Level::Info,
            paths: LogPaths::discover(),
            console: true,
            max_bytes: DEFAULT_MAX_BYTES,
            max_files: DEFAULT_MAX_FILES,
            process_type: ProcessType::Main,
        }
    }
}

impl LoggerConfig {
    /// A configuration for an explicit directory, as tests and portable builds use.
    pub fn new(directory: impl Into<std::path::PathBuf>) -> Self {
        Self { paths: Some(LogPaths::new(directory)), console: false, ..Self::default() }
    }

    /// Sets the most verbose level written.
    pub fn with_level(mut self, level: Level) -> Self {
        self.level = level;
        self
    }

    /// Turns the console sink on or off.
    pub fn with_console(mut self, console: bool) -> Self {
        self.console = console;
        self
    }

    /// Sets the rotation threshold and how many rotated files to keep.
    pub fn with_rotation(mut self, max_bytes: u64, max_files: u32) -> Self {
        self.max_bytes = max_bytes.max(1);
        self.max_files = max_files;
        self
    }

    /// Sets the process name written into every line.
    pub fn with_process_type(mut self, process_type: ProcessType) -> Self {
        self.process_type = process_type;
        self
    }
}

/// The live file and its rotation policy.
#[derive(Debug)]
struct FileSink {
    paths: LogPaths,
    max_bytes: u64,
    max_files: u32,
    file: Option<File>,
    size: u64,
}

impl FileSink {
    fn new(paths: LogPaths, max_bytes: u64, max_files: u32) -> Self {
        Self { paths, max_bytes: max_bytes.max(1), max_files, file: None, size: 0 }
    }

    /// Writes one already-formatted line, rotating first when it would not fit.
    fn write(&mut self, line: &str) -> Result<(), LogError> {
        if self.file.is_none() {
            self.open()?;
        }
        if self.size > 0 && self.size + line.len() as u64 > self.max_bytes {
            self.rotate()?;
            self.open()?;
        }
        let file = self.file.as_mut().expect("opened above");
        file.write_all(line.as_bytes()).map_err(|error| LogError::Write(error.to_string()))?;
        file.flush().map_err(|error| LogError::Write(error.to_string()))?;
        self.size += line.len() as u64;
        Ok(())
    }

    /// Creates the directory and opens the file for appending, learning its current size.
    ///
    /// On Unix the directory is owner-only (`0700`) and the log file is `0600`, because a
    /// log is a support artefact that may contain local paths and activity even after
    /// secret redaction.
    fn open(&mut self) -> Result<(), LogError> {
        let directory = self.paths.directory();
        std::fs::create_dir_all(directory).map_err(|error| LogError::Io(error.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file =
            options.open(self.paths.log_file()).map_err(|error| LogError::Io(error.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        self.size = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        self.file = Some(file);
        Ok(())
    }

    /// `main.log` → `main.1.log` → … and the oldest is removed.
    fn rotate(&mut self) -> Result<(), LogError> {
        self.file = None;
        if self.max_files == 0 {
            let _ = std::fs::remove_file(self.paths.log_file());
            self.size = 0;
            return Ok(());
        }
        let oldest = self.paths.rotated_file(self.max_files);
        let _ = std::fs::remove_file(oldest);
        for index in (1..self.max_files).rev() {
            let from = self.paths.rotated_file(index);
            let to = self.paths.rotated_file(index + 1);
            if from.exists() {
                std::fs::rename(&from, &to).map_err(|error| LogError::Write(error.to_string()))?;
            }
        }
        if self.paths.log_file().exists() {
            std::fs::rename(self.paths.log_file(), self.paths.rotated_file(1))
                .map_err(|error| LogError::Write(error.to_string()))?;
        }
        self.size = 0;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), LogError> {
        match self.file.as_mut() {
            Some(file) => file.flush().map_err(|error| LogError::Write(error.to_string())),
            None => Ok(()),
        }
    }
}

/// Counters that make silent losses visible in a bug report.
#[derive(Debug, Default)]
struct Counters {
    written: AtomicU64,
    filtered: AtomicU64,
    dropped: AtomicU64,
    failures: AtomicU64,
}

/// A file + console logger.
///
/// Cloning is cheap (one `Arc`), so every subsystem can hold its own handle.
#[derive(Debug, Clone)]
pub struct Logger {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    level: AtomicU8,
    process_type: ProcessType,
    console: bool,
    file: Option<Mutex<FileSink>>,
    counters: Counters,
}

fn level_from_index(index: u8) -> Level {
    Level::ALL.get(index as usize).copied().unwrap_or(Level::Info)
}

impl Logger {
    /// Builds a logger. Nothing is touched on disk until the first line is written.
    pub fn new(config: LoggerConfig) -> Result<Self, LogError> {
        let file = config
            .paths
            .map(|paths| Mutex::new(FileSink::new(paths, config.max_bytes, config.max_files)));
        if file.is_none() && !config.console {
            return Err(LogError::NoDirectory);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                level: AtomicU8::new(config.level.rank()),
                process_type: config.process_type,
                console: config.console,
                file,
                counters: Counters::default(),
            }),
        })
    }

    /// Builds a logger for `YTMD_LOG_DIR`, falling back to console-only when no directory can
    /// be resolved. This is what the binary calls: logging must never stop the app starting.
    pub fn from_environment() -> Self {
        let config = LoggerConfig {
            level: std::env::var("YTMD_LOG_LEVEL")
                .ok()
                .and_then(|name| Level::parse(&name))
                .unwrap_or(Level::Info),
            ..LoggerConfig::default()
        };
        Self::new(config).unwrap_or_else(|_| {
            Self::new(LoggerConfig { paths: None, ..LoggerConfig::default() })
                .expect("console-only logger always builds")
        })
    }

    /// The most verbose level written.
    pub fn level(&self) -> Level {
        level_from_index(self.inner.level.load(Ordering::Relaxed))
    }

    /// Changes the most verbose level written, at runtime.
    pub fn set_level(&self, level: Level) {
        self.inner.level.store(level.rank(), Ordering::Relaxed);
    }

    /// The process name in every line.
    pub fn process_type(&self) -> ProcessType {
        self.inner.process_type
    }

    /// The log file, when a file sink is configured.
    pub fn log_file(&self) -> Option<std::path::PathBuf> {
        self.inner.file.as_ref().map(|sink| {
            sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).paths.log_file()
        })
    }

    /// How many lines were written.
    pub fn written(&self) -> u64 {
        self.inner.counters.written.load(Ordering::Relaxed)
    }

    /// How many lines were dropped by the level filter.
    pub fn filtered(&self) -> u64 {
        self.inner.counters.filtered.load(Ordering::Relaxed)
    }

    /// How many lines were dropped by the redactor (third-party cookie spam).
    pub fn dropped(&self) -> u64 {
        self.inner.counters.dropped.load(Ordering::Relaxed)
    }

    /// How many writes failed. A failure is never fatal.
    pub fn failures(&self) -> u64 {
        self.inner.counters.failures.load(Ordering::Relaxed)
    }

    /// Writes a line at `level` with the current time.
    pub fn log(&self, level: Level, message: &str) {
        self.log_at(level, message, Timestamp::now());
    }

    /// Writes a line at `level` with an explicit timestamp (tests, imported records).
    pub fn log_at(&self, level: Level, message: &str, timestamp: Timestamp) {
        if !self.level().allows(level) {
            self.inner.counters.filtered.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let process_type = self.inner.process_type;
        if let Some(sink) = self.inner.file.as_ref() {
            let Some(line) = Redactor::for_file().redact(message) else {
                self.inner.counters.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let record = file_record(timestamp, process_type, level, &line);
            let mut sink = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if sink.write(&record).is_err() {
                self.inner.counters.failures.fetch_add(1, Ordering::Relaxed);
            } else {
                self.inner.counters.written.fetch_add(1, Ordering::Relaxed);
            }
        }
        if self.inner.console {
            let line = Redactor::for_console().redact(message);
            if let Some(line) = line {
                let record = console_record(process_type, level, &line);
                let mut stderr = std::io::stderr().lock();
                if stderr.write_all(record.as_bytes()).is_err() {
                    self.inner.counters.failures.fetch_add(1, Ordering::Relaxed);
                }
                let _ = stderr.flush();
            }
        }
    }

    /// Writes an event record in the form `Event <source>#<name> recorded`.
    pub fn event(&self, source: &str, name: &str) {
        self.log(Level::Info, &format!("Event {source}#{name} recorded"));
    }

    /// Flushes the file sink. Call once on shutdown.
    pub fn flush(&self) -> Result<(), LogError> {
        if let Some(sink) = self.inner.file.as_ref() {
            let mut sink = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            return sink.flush();
        }
        Ok(())
    }

    /// Writes one line at [`Level::Error`].
    pub fn error(&self, message: &str) {
        self.log(Level::Error, message);
    }

    /// Writes one line at [`Level::Warn`].
    pub fn warn(&self, message: &str) {
        self.log(Level::Warn, message);
    }

    /// Writes one line at [`Level::Info`].
    pub fn info(&self, message: &str) {
        self.log(Level::Info, message);
    }

    /// Writes one line at [`Level::Debug`].
    pub fn debug(&self, message: &str) {
        self.log(Level::Debug, message);
    }

    /// Writes one line at [`Level::Trace`].
    pub fn trace(&self, message: &str) {
        self.log(Level::Trace, message);
    }
}

/// The console format from spec §24/F339: `[processType][level] text`.
fn console_record(process_type: ProcessType, level: Level, message: &str) -> String {
    format!("[{process_type}][{level}] {message}\n")
}

/// The file format from spec §24/F339: `[y-m-d h:i:s.ms][processType][level] text`.
fn file_record(
    timestamp: Timestamp,
    process_type: ProcessType,
    level: Level,
    message: &str,
) -> String {
    format!("[{}][{process_type}][{level}] {message}\n", timestamp.format_electron_file())
}

static GLOBAL: OnceLock<Logger> = OnceLock::new();

/// Registers the process-wide logger used by the [`info!`](crate::info) family of macros.
///
/// Only the first call wins: a second registration returns
/// [`LogError::AlreadyRegistered`] and leaves the first logger in place, because replacing a
/// live logger would silently lose the lines already queued behind its mutex.
pub fn set_global(logger: Logger) -> Result<(), LogError> {
    GLOBAL.set(logger).map_err(|_| LogError::AlreadyRegistered)
}

/// The global logger, if one was registered.
pub fn global() -> Option<&'static Logger> {
    GLOBAL.get()
}

/// Writes a formatted line through the global logger, or to stderr when none is registered.
///
/// This is what the macros call; calling it directly is allowed but the macros are nicer.
pub fn log_at_global(level: Level, args: Arguments<'_>) {
    let message = args.to_string();
    match global() {
        Some(logger) => logger.log(level, &message),
        None => {
            // Before the logger exists (or in a test that never registered one) the line goes
            // to stderr in the console format, so nothing is lost.
            let record = console_record(ProcessType::Main, level, &message);
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(record.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::DROP_MARKER;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("ytm-log-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn logger(dir: &TempDir) -> Logger {
        Logger::new(LoggerConfig::new(&dir.0).with_level(Level::Trace)).expect("logger")
    }

    fn contents(dir: &TempDir) -> String {
        std::fs::read_to_string(dir.0.join(crate::paths::LOG_FILE)).unwrap_or_default()
    }

    #[test]
    fn the_file_format_matches_electron_log() {
        let dir = TempDir::new("format");
        let logger = logger(&dir);
        logger.log_at(
            Level::Info,
            "AutoUpdater initialized",
            Timestamp::from_unix_millis(1_800_000_000_123),
        );
        let text = contents(&dir);
        assert!(text.starts_with("[2027-01-15 08:00:00.123][main][info] "), "got: {text}");
        assert!(text.contains("AutoUpdater initialized"), "got: {text}");
        assert_eq!(text.matches('\n').count(), 1);
    }

    #[test]
    fn f339_the_console_and_file_formats_match_electron_log_exactly() {
        assert_eq!(
            console_record(ProcessType::Main, Level::Info, "AutoUpdater initialized"),
            "[main][info] AutoUpdater initialized\n"
        );
        assert_eq!(
            console_record(ProcessType::Renderer, Level::Warn, "renderer said hi"),
            "[renderer][warn] renderer said hi\n"
        );
        assert_eq!(
            file_record(
                Timestamp::from_unix_millis(1_800_000_000_123),
                ProcessType::Main,
                Level::Info,
                "AutoUpdater initialized"
            ),
            "[2027-01-15 08:00:00.123][main][info] AutoUpdater initialized\n"
        );
    }

    #[test]
    fn the_event_format_matches() {
        let dir = TempDir::new("event");
        let logger = logger(&dir);
        logger.event("watchdog", "crash");
        assert!(contents(&dir).contains("Event watchdog#crash recorded"));
    }

    #[test]
    fn the_process_type_appears_in_every_line() {
        let dir = TempDir::new("process");
        let logger =
            Logger::new(LoggerConfig::new(&dir.0).with_process_type(ProcessType::Renderer))
                .expect("logger");
        logger.warn("renderer said hi");
        assert!(contents(&dir).contains("[renderer][warn] renderer said hi"));
    }

    #[test]
    fn the_level_filter_drops_quieter_lines_and_counts_them() {
        let dir = TempDir::new("level");
        let logger =
            Logger::new(LoggerConfig::new(&dir.0).with_level(Level::Info)).expect("logger");
        logger.trace("trace line");
        logger.debug("debug line");
        logger.info("info line");
        logger.warn("warn line");
        logger.error("error line");
        let text = contents(&dir);
        assert!(!text.contains("trace line"));
        assert!(!text.contains("debug line"));
        assert!(text.contains("info line"));
        assert!(text.contains("warn line"));
        assert!(text.contains("error line"));
        assert_eq!(logger.filtered(), 2);
        assert_eq!(logger.written(), 3);
    }

    #[test]
    fn the_level_can_change_at_runtime() {
        let dir = TempDir::new("runtime-level");
        let logger =
            Logger::new(LoggerConfig::new(&dir.0).with_level(Level::Error)).expect("logger");
        logger.info("hidden");
        logger.set_level(Level::Trace);
        logger.info("shown");
        let text = contents(&dir);
        assert!(!text.contains("hidden"));
        assert!(text.contains("shown"));
        assert_eq!(logger.level(), Level::Trace);
    }

    #[test]
    fn creating_the_logger_does_not_touch_the_disk() {
        let dir = TempDir::new("lazy");
        let log_dir = dir.0.join("not-yet-created");
        let logger = Logger::new(LoggerConfig::new(&log_dir)).expect("logger");
        assert!(!log_dir.exists(), "the directory must not be created at construction");
        assert_eq!(logger.written(), 0);
        logger.info("first line");
        assert!(log_dir.join(crate::paths::LOG_FILE).exists());
    }

    #[test]
    fn rotation_shifts_files_and_removes_the_oldest() {
        let dir = TempDir::new("rotation");
        // Each line is ~55 bytes; 120 bytes fits two, so rotation happens every second line.
        let logger = Logger::new(LoggerConfig::new(&dir.0).with_rotation(200, 3)).expect("logger");
        for index in 0..8u32 {
            logger.info(&format!("line {index:02} padding padding padding"));
        }
        let live = std::fs::read_to_string(dir.0.join("main.log")).unwrap_or_default();
        let first = std::fs::read_to_string(dir.0.join("main.1.log")).unwrap_or_default();
        let second = std::fs::read_to_string(dir.0.join("main.2.log")).unwrap_or_default();
        let third = std::fs::read_to_string(dir.0.join("main.3.log")).unwrap_or_default();
        assert!(!first.is_empty(), "main.1.log should exist after rotation");
        assert!(!second.is_empty(), "main.2.log should exist after rotation");
        assert!(!third.is_empty(), "main.3.log should exist after rotation");
        assert!(!dir.0.join("main.4.log").exists(), "only three rotated files are kept");
        assert!(live.contains("line 07"), "the newest line is in the live file: {live}");
        // With ~75-byte lines and 200-byte files, each rotated file holds two lines, so the
        // four kept files hold the newest eight lines exactly.
        let all = format!("{third}{second}{first}{live}");
        for index in 0..8u32 {
            assert!(all.contains(&format!("line {index:02}")), "line {index} was lost");
        }
        // The newest line is in the live file, not in a rotated one.
        assert!(!first.contains("line 07"));
        assert!(third.contains("line 00"), "the oldest kept line is in the last rotated file");
    }

    #[test]
    fn a_rotation_of_zero_keeps_only_the_live_file() {
        let dir = TempDir::new("rotation-zero");
        let logger = Logger::new(LoggerConfig::new(&dir.0).with_rotation(100, 0)).expect("logger");
        for index in 0..6u32 {
            logger.info(&format!("line {index} pad pad pad pad pad"));
        }
        assert!(dir.0.join("main.log").exists());
        assert!(!dir.0.join("main.1.log").exists());
        assert!(contents(&dir).contains("line 5"));
    }

    #[test]
    fn lines_are_redacted_in_the_file() {
        let dir = TempDir::new("redact");
        let logger = logger(&dir);
        logger.info("GET https://music.youtube.com/watch?v=SECRETVISIBLE token=abcdef");
        logger.info(&format!("spam: {DROP_MARKER}"));
        let text = contents(&dir);
        assert!(!text.contains("SECRETVISIBLE"), "URL path leaked: {text}");
        assert!(text.contains("https://music.youtube.com/[REDACTED]"));
        assert!(!text.contains("abcdef"));
        assert!(!text.contains("Third-party cookie"), "cookie spam must be dropped: {text}");
        assert_eq!(logger.dropped(), 1);
    }

    #[test]
    fn a_line_survives_a_sink_that_cannot_be_written() {
        let dir = TempDir::new("failing");
        let logger = Logger::new(LoggerConfig::new(dir.0.join("a-file-not-a-dir").join("x")))
            .expect("logger");
        // Create a *file* where the logger wants its directory, so opening must fail.
        let blocker = dir.0.join("a-file-not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        logger.info("this cannot be written");
        assert_eq!(logger.failures(), 1);
        assert_eq!(logger.written(), 0);
        // And it keeps working: logging never panics or aborts the app.
        logger.info("still alive");
        assert_eq!(logger.failures(), 2);
    }

    #[test]
    fn a_console_only_logger_writes_nothing_to_disk() {
        let logger = Logger::new(LoggerConfig { paths: None, ..LoggerConfig::default() })
            .expect("console logger");
        logger.info("console only");
        assert!(logger.log_file().is_none());
        assert_eq!(logger.failures(), 0);
    }

    #[test]
    fn a_logger_with_no_sink_is_an_error() {
        let config = LoggerConfig { paths: None, console: false, ..LoggerConfig::default() };
        assert_eq!(Logger::new(config).unwrap_err(), LogError::NoDirectory);
    }
}
