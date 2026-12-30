//! Representative checks that plain user messages still log their real causes
//! (redacted) so the first Windows session can be diagnosed from main.log.

mod common;

use std::time::Duration;

use common::{Harness, TempDir, wait_until};
use ytm_api::ApiError;
use ytm_core::Event;
use ytm_core::event::IntegrationState;
use ytm_log::{Logger, LoggerConfig};
use ytm_ui::{PlayerAvailability, UiAction};

fn log_text(logger: &Logger) -> String {
    let _ = logger.flush();
    logger.log_file().and_then(|path| std::fs::read_to_string(path).ok()).unwrap_or_default()
}

#[test]
fn plain_errors_keep_real_causes_in_the_log_and_redact_secrets() {
    let dir = TempDir::new("plain-error-logs");
    let logger = Logger::new(LoggerConfig::new(dir.path().join("logs"))).expect("logger");
    ytm_log::set_global(logger.clone()).expect("test global logger");

    let h = Harness::new("plain-error-logs-harness");

    // Page load failure: the UI shows a plain message, the log keeps the cause
    // (and the logger redacts credential-shaped text).
    h.api.fail_next_auth(
        "home",
        1,
        ApiError::Network("connection refused detail token=supersecret".into()),
    );
    h.controller.dispatch(UiAction::Refresh);
    assert!(
        wait_until(Duration::from_secs(30), || log_text(&logger).contains("page failed: Home:")),
        "page failure was not logged: {}",
        log_text(&logger)
    );

    // Player view load failure: description is logged with its code, not shown
    // in the availability message.
    h.controller.bus().publish(&Event::ViewLoadFailed {
        code: -2,
        description: "ERR_INTERNET_DISCONNECTED".into(),
    });
    assert!(
        matches!(
            h.controller.player_availability(),
            PlayerAvailability::Unavailable { reason }
                if reason == "YouTube Music couldn't be loaded. Try again."
        ),
        "view load detail leaked into the UI: {:?}",
        h.controller.player_availability()
    );

    // Integration failure detail is logged when the toast becomes plain.
    h.controller.bus().publish(&Event::IntegrationState {
        name: "discord-presence".into(),
        state: IntegrationState::Failed("integration-detail-xyz".into()),
    });

    let text = log_text(&logger);
    assert!(text.contains("page failed: Home:"), "{text:?}");
    assert!(text.contains("connection refused detail"), "{text:?}");
    assert!(
        text.contains("player view load failed (code -2): ERR_INTERNET_DISCONNECTED"),
        "{text:?}"
    );
    assert!(
        text.contains("integration discord-presence failed: integration-detail-xyz"),
        "{text:?}"
    );
    assert!(!text.contains("supersecret"), "credentials must be redacted: {text:?}");
}
