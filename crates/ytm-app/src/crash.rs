//! Pre-ready crash handling (F343) and panic payload formatting shared by the shell.
//!
//! Panics that happen before the window exists cannot use the in-window crash
//! screen. They are caught at the top of `main`, reported with the original
//! `Vyro stopped unexpectedly` / `It happened while starting.` wording, logged, and
//! end the process with exit code 1.

use std::any::Any;
use std::process::ExitCode;

use ytm_ui::windows::model::CrashView;

/// Extracts a readable message from a panic payload.
pub fn panic_message(payload: &(dyn Any + Send)) -> String {
    let raw = if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    };
    ytm_log::Redactor::new().apply(&raw)
}

/// The original pre-ready crash dialog text.
pub fn pre_ready_crash_text(details: &str) -> String {
    format!("Vyro stopped unexpectedly\n\nIt happened while starting.\n\n{details}")
}

/// The crash report shown in the crash window, with every URL path and credential
/// redacted (F342/F344).
pub fn crash_report_text(view: &CrashView) -> String {
    let raw = format!(
        "Vyro stopped unexpectedly\n\nAbout this computer:\n{}\n\n{}\n\n{}",
        view.environment.join("\n"),
        view.message,
        view.stack
    );
    ytm_log::Redactor::new().apply(&raw)
}

/// Copies the redacted crash report to the clipboard and returns the copied text.
pub fn copy_crash_report(ctx: &egui::Context, view: &CrashView) -> String {
    let text = crash_report_text(view);
    ctx.copy_text(text.clone());
    text
}

/// Exit status for the shell loop: a crash screen exit must return code 1 (F342).
pub fn exit_code_for_shell_result(result: Result<(), String>, crashed: bool) -> ExitCode {
    if crashed || result.is_err() { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

/// Logs and reports a pre-ready crash.
pub fn report_pre_ready_crash(details: &str) {
    report_pre_ready_crash_inner(details, true);
}

fn report_pre_ready_crash_inner(details: &str, show_dialog: bool) {
    let text = pre_ready_crash_text(details);
    ytm_log::error!("{text}");
    eprintln!("{text}");
    if show_dialog && std::env::var("YTMD_CRASH_DIALOG").map(|v| v != "0").unwrap_or(true) {
        show_error_box(&text);
    }
}

/// Runs the application body, catching a panic before the window/UI crash screen
/// can take over and turning it into the pre-ready crash path + exit code 1.
pub fn run_guarded<F: FnOnce() -> ExitCode>(body: F) -> ExitCode {
    match try_run_guarded(body, true) {
        Ok(code) => code,
        Err(_) => ExitCode::FAILURE,
    }
}

fn try_run_guarded<F: FnOnce() -> ExitCode>(
    body: F,
    show_dialog: bool,
) -> Result<ExitCode, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(code) => Ok(code),
        Err(payload) => {
            let details = panic_message(payload.as_ref());
            report_pre_ready_crash_inner(&details, show_dialog);
            Err(details)
        }
    }
}

#[cfg(target_os = "linux")]
fn show_error_box(text: &str) {
    // Headless runs have no zenity; failures are ignored and stderr/log remain.
    let _ = std::process::Command::new("zenity")
        .args([
            "--error",
            "--no-wrap",
            "--title",
            "Vyro stopped unexpectedly",
            "--timeout=10",
            "--text",
            text,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(target_os = "macos")]
fn show_error_box(text: &str) {
    let script = format!(
        "display dialog {} with title \"Vyro stopped unexpectedly\" buttons {{\"Exit\"}} default button \"Exit\"",
        serde_json::to_string(text).unwrap_or_else(|_| "\"Vyro stopped unexpectedly\"".into())
    );
    let _ = std::process::Command::new("osascript")
        .args(["-e", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(target_os = "windows")]
fn show_error_box(text: &str) {
    let _ = ytm_os::message_box::show_error("Vyro stopped unexpectedly", text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_ready_text_matches_the_original_heading() {
        let text = pre_ready_crash_text("boom at startup");
        assert!(text.starts_with("Vyro stopped unexpectedly\n\nIt happened while starting.\n\n"));
        assert!(text.contains("boom at startup"));
    }

    #[test]
    fn panic_payloads_are_formatted() {
        assert_eq!(panic_message(&"static"), "static");
        assert_eq!(panic_message(&String::from("owned")), "owned");
        assert_eq!(panic_message(&42usize), "unknown panic");
    }

    #[test]
    fn crash_text_is_redacted() {
        let message = panic_message(&"Cookie: SID=super-secret; token=abc123");
        assert!(!message.contains("super-secret"), "{message}");
        assert!(!message.contains("abc123"), "{message}");
    }

    #[test]
    fn crash_report_redacts_cookies_tokens_and_signed_urls_and_copies_to_clipboard() {
        let view = CrashView {
            environment: vec!["version 2.1.0".into(), "Windows".into()],
            message: "Cookie: SID=super-secret; token=abc123 query".into(),
            stack: "GET https://music.youtube.com/watch?v=SECRETVISIBLE&sig=deadbeef".into(),
            dev_build: false,
        };
        let report = crash_report_text(&view);
        assert!(!report.contains("super-secret"), "{report}");
        assert!(!report.contains("abc123"), "{report}");
        assert!(!report.contains("SECRETVISIBLE"), "{report}");
        assert!(!report.contains("deadbeef"), "{report}");
        assert!(report.contains("[REDACTED]"));
        assert!(report.contains("About this computer"));

        let ctx = egui::Context::default();
        let mut copied = String::new();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            copied = copy_crash_report(ui.ctx(), &view);
        });
        assert!(out.platform_output.commands.iter().any(|command| matches!(
            command,
            egui::OutputCommand::CopyText(text) if text == &copied
        )));
        out.textures_delta.clear();
    }

    #[test]
    fn crash_exit_returns_code_one_and_continue_returns_success() {
        assert_eq!(exit_code_for_shell_result(Ok(()), true), ExitCode::FAILURE);
        assert_eq!(exit_code_for_shell_result(Ok(()), false), ExitCode::SUCCESS);
        assert_eq!(exit_code_for_shell_result(Err("window loop".into()), false), ExitCode::FAILURE);
    }

    #[test]
    fn guarded_run_catches_a_pre_ready_panic_and_reports_it() {
        let result = try_run_guarded(|| panic!("startup exploded"), false);
        let details = result.expect_err("panic must be caught");
        assert!(details.contains("startup exploded"));
    }
}
