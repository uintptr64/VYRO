mod common;

use common::{Harness, TempDir};
use ytm_log::{Logger, LoggerConfig};
use ytm_ui::PlayerAvailability;

#[test]
fn host_failure_reason_is_logged_without_entering_the_crash_screen() {
    let dir = TempDir::new("failure-log");
    let logger = Logger::new(LoggerConfig::new(dir.path().join("logs"))).expect("logger");
    ytm_log::set_global(logger.clone()).expect("test global logger");

    let h = Harness::new("failure-log-harness");
    let reason = "player host crashed 4 times within 60 s; manual restart required";
    h.controller.report_host_failure(reason.into());
    match h.controller.player_availability() {
        PlayerAvailability::Unavailable { reason: shown } => assert_eq!(shown, reason),
        other => panic!("expected unavailable, got {other:?}"),
    }
    assert!(!h.lifecycle.is_crashed(), "host failure must not enter the crash screen");
    assert!(!h.state.is_blocked(), "host failure must not block state writes");
    logger.flush().expect("flush logger");
    let log_file = logger.log_file().expect("log file");
    let text = std::fs::read_to_string(log_file).expect("read log");
    assert!(
        text.contains(&format!("Player unavailable: {reason}")),
        "failure reason missing from log: {text:?}"
    );
    assert!(
        !text.contains("Vyro stopped unexpectedly"),
        "log must not claim an app crash: {text:?}"
    );
}
