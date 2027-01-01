#![cfg(target_os = "linux")]

//! Single instance with two real processes.
//!
//! Process A claims the lock and loops on `pump()`, appending every request it sees to a
//! file. Process B (a *second* invocation of this same test binary, so it really is a
//! separate process with its own global state) forwards a `ytmd://` URL. The test then
//! asserts that A saw `SecondInstance` **and** the parsed deep link, which is the behaviour
//! §4.5 requires: focus the window, then act on the link.

mod common;

use std::io::Write;

use common::{TempDir, is_child, run_child, wait_child, wait_for_file};

#[test]
fn a_second_process_hands_its_deep_link_to_the_running_one() {
    if is_child() {
        return;
    }
    let dir = TempDir::new("single-instance");
    let output = dir.path().join("primary-requests.txt");
    let ready = dir.path().join("primary-ready");
    let env = [
        ("XDG_RUNTIME_DIR", dir.path().to_str().unwrap()),
        ("HOME", dir.path().to_str().unwrap()),
        ("YTM_OS_PRIMARY_OUT", output.to_str().unwrap()),
        ("YTM_OS_PRIMARY_READY", ready.to_str().unwrap()),
        ("YTM_OS_PRIMARY_TIMEOUT_MS", "15000"),
    ];

    let primary = run_child("single_instance_primary_process", &env);
    // Wait until the primary owns the lock before starting the second process.
    wait_for_file(&ready, "the primary's ready marker");
    wait_child(primary, "the primary instance");

    let seen = std::fs::read_to_string(&output).expect("primary output");
    let lines: Vec<&str> = seen.lines().collect();
    assert!(
        lines.iter().any(|line| line.contains("SecondInstance")),
        "the primary must report a second instance, saw:\n{seen}"
    );
    assert!(
        lines.iter().any(|line| line.contains("DeepLink(Play")
            && line.contains("\"abc123\"")
            && line.contains("\"PLtest\"")),
        "the forwarded deep link must be parsed, saw:\n{seen}"
    );
}

/// The primary half: owns the lock and records what reaches `pump()`.
#[test]
fn single_instance_primary_process() {
    if !is_child() {
        return;
    }
    let output = std::env::var("YTM_OS_PRIMARY_OUT").expect("output path");
    let ready = std::env::var("YTM_OS_PRIMARY_READY").expect("ready path");
    let timeout_ms: u64 = std::env::var("YTM_OS_PRIMARY_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10_000);
    let sink: ytm_os::RequestSink = Default::default();
    let instance = ytm_os::SingleInstance::new();
    instance.claim(&sink).expect("nothing else owns the lock in this test");
    std::fs::write(&ready, b"1").expect("write ready marker");

    // The second process: connects to the primary's socket and forwards its argv.
    let child = run_child(
        "single_instance_second_process",
        &[("XDG_RUNTIME_DIR", std::env::var("XDG_RUNTIME_DIR").unwrap_or_default().as_str())],
    );
    wait_child(child, "the second instance");

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut file = std::fs::File::create(&output).expect("create output");
    let mut saw_deep_link = false;
    while std::time::Instant::now() < deadline && !saw_deep_link {
        for request in sink.drain() {
            writeln!(file, "{request:?}").expect("write");
            if matches!(request, ytm_os::OsRequest::DeepLink(_)) {
                saw_deep_link = true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // Give the writer a moment to flush on the way out.
    let _ = file.flush();
    instance.release();
    assert!(saw_deep_link, "the primary never saw the forwarded deep link");
}

/// The second half: does not own the lock, so it forwards and exits.
#[test]
fn single_instance_second_process() {
    if !is_child() {
        return;
    }
    let instance = ytm_os::SingleInstance::new();
    assert!(!instance.is_held());
    instance
        .forward(&[
            "vyro".to_string(),
            "--flag".to_string(),
            "ytmd://play/abc123/PLtest".to_string(),
        ])
        .expect("the primary must be listening");
}
