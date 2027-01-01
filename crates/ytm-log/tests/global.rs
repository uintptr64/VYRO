//! The process-wide logger and the `YTMD_LOG_DIR` override.
//!
//! One test function per binary: `set_global` and the environment are process-wide.

use std::path::{Path, PathBuf};

use ytm_log::{Level, LogPaths, Logger, LoggerConfig, global, info, set_global, warn};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("ytm-log-global-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_global_logger_and_the_directory_override() {
    let dir = TempDir::new("global");
    // `YTMD_LOG_DIR` wins over the platform default.
    // SAFETY: this binary has a single test, so no other thread reads the environment.
    unsafe { std::env::set_var("YTMD_LOG_DIR", dir.path()) };
    let discovered = LogPaths::discover().expect("a directory from the environment");
    assert_eq!(discovered.directory(), dir.path());
    assert_eq!(discovered.log_file(), dir.path().join("main.log"));

    let config = LoggerConfig::default().with_level(Level::Debug);
    assert_eq!(config.paths.as_ref().map(LogPaths::log_file), Some(dir.path().join("main.log")));
    let logger = Logger::new(config).expect("logger from the environment");
    set_global(logger).expect("first registration");
    assert!(global().is_some());

    info!("StateManager initialized");
    warn!("dropping a line with token=abc123");
    ytm_log::debug!("debug detail {}", 7 * 6);

    // A second registration is refused and does not replace the first logger.
    let second = Logger::new(LoggerConfig::new(dir.path())).expect("logger");
    assert!(set_global(second).is_err());

    let text = std::fs::read_to_string(dir.path().join("main.log")).unwrap_or_default();
    assert!(text.contains("[main][info] StateManager initialized"), "got: {text}");
    assert!(text.contains("[main][warn] dropping a line with token=[REDACTED]"), "got: {text}");
    assert!(text.contains("[main][debug] debug detail 42"), "got: {text}");

    // SAFETY: as above; the binary runs one test.
    unsafe { std::env::remove_var("YTMD_LOG_DIR") };
}
