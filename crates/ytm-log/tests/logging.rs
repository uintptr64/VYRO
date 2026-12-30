//! End-to-end behaviour of the logger on a real directory: formats, levels, rotation and
//! redaction as they appear in `main.log`.
//!
//! One test function, so the files are unambiguous and the process-wide logger is only
//! touched by the test that asks for it.

use std::path::{Path, PathBuf};

use ytm_log::{Level, Logger, LoggerConfig, ProcessType, Timestamp, install_panic_hook};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ytm-log-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn logger(dir: &TempDir, level: Level) -> Logger {
    Logger::new(LoggerConfig::new(dir.path()).with_level(level)).expect("logger")
}

#[test]
fn file_logging_end_to_end() {
    formats_and_levels();
    rotation_bounds_the_directory();
    secrets_never_reach_the_disk();
    log_files_and_directories_are_owner_only();
    a_failing_sink_is_counted_not_fatal();
    the_panic_hook_writes_the_panic_and_runs_callbacks();
}

fn formats_and_levels() {
    let dir = TempDir::new("formats");
    let logger = Logger::new(
        LoggerConfig::new(dir.path())
            .with_level(Level::Info)
            .with_process_type(ProcessType::Renderer),
    )
    .expect("logger");
    logger.log_at(
        Level::Info,
        "AutoUpdater initialized",
        Timestamp::from_unix_millis(1_800_000_000_123),
    );
    logger.log_at(
        Level::Error,
        "AutoUpdater errored",
        Timestamp::from_unix_millis(1_800_000_000_456),
    );
    logger.debug("this is filtered");
    logger.event("watchdog", "crash");

    let text = dir.read("main.log");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "debug must be filtered, got: {text:?}");
    assert_eq!(lines[0], "[2027-01-15 08:00:00.123][renderer][info] AutoUpdater initialized");
    assert_eq!(lines[1], "[2027-01-15 08:00:00.456][renderer][error] AutoUpdater errored");
    assert!(lines[2].ends_with("[renderer][info] Event watchdog#crash recorded"));
    assert_eq!(logger.filtered(), 1);
    assert_eq!(logger.written(), 3);

    // The level can be raised after the fact and takes effect on the next line.
    logger.set_level(Level::Trace);
    logger.debug("now visible");
    assert!(dir.read("main.log").contains("now visible"));
}

fn rotation_bounds_the_directory() {
    let dir = TempDir::new("rotation");
    let logger =
        Logger::new(LoggerConfig::new(dir.path()).with_rotation(1_000, 2)).expect("logger");
    for index in 0..200u32 {
        logger.info(&format!("line {index:03} {:-<40}", ""));
    }
    let files: Vec<PathBuf> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    assert_eq!(files.len(), 3, "the live file plus two rotated ones");
    assert!(!dir.path().join("main.3.log").exists());
    for file in &files {
        let size = std::fs::metadata(file).expect("metadata").len();
        assert!(size <= 1_200, "{file:?} is {size} bytes, over the rotation budget");
    }
    // The newest line is still in the live file.
    assert!(dir.read("main.log").contains("line 199"));
}

fn secrets_never_reach_the_disk() {
    let dir = TempDir::new("secrets");
    let logger =
        Logger::new(LoggerConfig::new(dir.path()).with_level(Level::Trace)).expect("logger");
    logger.info("GET https://music.youtube.com/watch?v=TRACKID123&list=PL1 200");
    logger.info("Authorization: Bearer SI_SECRET_TOKEN_Q8GFT2KD");
    logger.info("Cookie: SAPISID=SI_SECRET_PASSWORD_ABC123; SID=SI_SECRET_PASSWORD_DEF456");
    logger.info("session key SI_SECRET_TOKEN_PQ77ZZ12 saved");
    logger.info("token=[SECRET_1e34fe5c]");
    logger.info("Third-party cookie will be blocked. Learn more in the Issues tab.");

    let text = dir.read("main.log");
    for leaked in [
        "TRACKID123",
        "PL1",
        "SI_SECRET_TOKEN_Q8GFT2KD",
        "SI_SECRET_PASSWORD_ABC123",
        "SI_SECRET_PASSWORD_DEF456",
        "SI_SECRET_TOKEN_PQ77ZZ12",
        "1e34fe5c",
    ] {
        assert!(!text.contains(leaked), "{leaked} leaked into the log: {text}");
    }
    assert!(text.contains("https://music.youtube.com/[REDACTED]"));
    assert!(!text.contains("Third-party"), "cookie noise must be dropped: {text}");
    assert_eq!(logger.dropped(), 1);
}

fn log_files_and_directories_are_owner_only() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let parent = TempDir::new("log-perms-root");
        let log_dir = parent.path().join("logs");
        let logger = Logger::new(LoggerConfig::new(&log_dir)).expect("logger");
        logger.info("permission check");
        let file_mode =
            std::fs::metadata(log_dir.join("main.log")).unwrap().permissions().mode() & 0o777;
        let dir_mode = std::fs::metadata(&log_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "the log file must be owner-only");
        assert_eq!(dir_mode, 0o700, "the log directory must be owner-only");
    }
}

fn a_failing_sink_is_counted_not_fatal() {
    let dir = TempDir::new("failing");
    let blocker = dir.path().join("blocked");
    std::fs::write(&blocker, b"not a directory").expect("write blocker");
    let logger =
        Logger::new(LoggerConfig::new(blocker.join("logs"))).expect("logger construction succeeds");
    logger.info("this line cannot be written");
    assert_eq!(logger.failures(), 1);
    assert_eq!(logger.written(), 0);
    // Logging again does not panic and does not abort the process.
    logger.error("nor can this one");
    assert_eq!(logger.failures(), 2);
}

fn the_panic_hook_writes_the_panic_and_runs_callbacks() {
    let dir = TempDir::new("panic");
    let logger = logger(&dir, Level::Trace);
    let hook = install_panic_hook(logger.clone());
    let ran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&ran);
    hook.add_crash_callback(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    hook.add_crash_callback(|| panic!("the second callback is broken"));
    assert_eq!(hook.callback_count(), 2);

    let outcome = std::panic::catch_unwind(|| panic!("state store exploded"));
    // Quiet the default hook for the rest of the test before restoring ours.
    std::panic::set_hook(Box::new(|_| {}));
    assert!(outcome.is_err());
    assert!(ytm_log::panic_hook::crashed(), "the hook must mark the process crashed");

    // Callbacks run outside the hook, where `catch_unwind` can isolate one that panics.
    hook.run_callbacks();
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(hook.callback_count(), 0, "callbacks are one-shot");
    let text = dir.read("main.log");
    assert!(text.contains("Application panic on thread"), "got: {text}");
    assert!(text.contains("state store exploded"), "got: {text}");
    assert!(text.contains("crates/ytm-log/tests/"), "the panic location must be logged: {text}");
    assert!(
        text.contains("A crash cleanup callback panicked"),
        "the broken callback must be reported: {text}"
    );
    // A second call has nothing left to run: cleanup never repeats.
    hook.run_callbacks();
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    ytm_log::panic_hook::clear_crashed();
    assert!(!ytm_log::panic_hook::crashed());
}
