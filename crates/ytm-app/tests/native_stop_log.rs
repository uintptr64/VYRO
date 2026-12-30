//! The unattended Windows runner stops on one fixed log line when the engine
//! stops for a real YouTube block/account warning (never ordinary errors).

mod common;

use common::{FakeEngine, TempDir};
use ytm_log::{Logger, LoggerConfig};

#[test]
fn native_stop_signal_writes_fixed_log_marker_but_ordinary_failure_does_not() {
    let dir = TempDir::new("native-stop-log");
    let logger = Logger::new(LoggerConfig::new(dir.path().join("logs"))).expect("logger");
    ytm_log::set_global(logger.clone()).expect("test global logger");
    let (engine, _player) = FakeEngine::player(None);

    // Ordinary network failure: no unattended-runner marker.
    engine.fail("track-ordinary", "stream_network", "network error", false);
    logger.flush().expect("flush logger");
    let log_file = logger.log_file().expect("log file");
    let text = std::fs::read_to_string(&log_file).unwrap_or_default();
    assert!(!text.contains("vyro-player: bot-check-or-sign-in-required"), "{text:?}");

    // Real bot-check stop signal: exactly one fixed marker line, no details.
    engine.fail("track-private-id", "bot_check", "Sign in to confirm you're not a bot", true);
    engine.fail("track-private-id", "bot_check", "Sign in to confirm you're not a bot", true);
    logger.flush().expect("flush logger");
    let text = std::fs::read_to_string(&log_file).unwrap_or_default();
    let marker_lines = text
        .lines()
        .filter(|line| line.ends_with("vyro-player: bot-check-or-sign-in-required"))
        .count();
    assert_eq!(marker_lines, 1, "expected one fixed marker line in {text:?}");
    assert!(!text.contains("track-private-id"), "ids must not be logged: {text:?}");
    assert!(!text.contains("not a bot"), "reasons must not be logged: {text:?}");
}
