//! One log line per stage. Lines carry client, version, status, itag and timing
//! only; `clean_detail` removes anything URL-shaped as a second guard.

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static CAPTURE: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
/// Audio queued for the device in milliseconds; `u64::MAX` when unknown.
static QUEUED_MS: AtomicU64 = AtomicU64::new(u64::MAX);

pub(crate) fn set_queued(seconds: Option<f64>) {
    let ms = seconds.map_or(u64::MAX, |seconds| (seconds.max(0.0) * 1000.0) as u64);
    QUEUED_MS.store(ms, Ordering::Relaxed);
}

/// ` buffer_s=…` for a media line, when the playing sink reports it.
pub(crate) fn queued() -> String {
    match QUEUED_MS.load(Ordering::Relaxed) {
        u64::MAX => String::new(),
        ms => format!(" buffer_s={:.1}", ms as f64 / 1000.0),
    }
}

pub(crate) fn stage(line: fmt::Arguments<'_>) {
    let line = crate::error::clean_detail(&line.to_string());
    ytm_log::info!("native: {line}");
    if let Some(lines) = CAPTURE.lock().unwrap_or_else(|p| p.into_inner()).as_mut()
        && lines.1.len() < 400
    {
        let at = lines.0.elapsed().as_secs_f64();
        lines.1.push(format!("t={at:.1} {line}"));
    }
}

/// Starts collecting stage lines (the diagnostic report).
pub(crate) fn start_capture() {
    set_queued(None);
    *CAPTURE.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), Vec::new()));
}

pub(crate) fn take_capture() -> Vec<String> {
    CAPTURE.lock().unwrap_or_else(|p| p.into_inner()).take().map(|c| c.1).unwrap_or_default()
}
