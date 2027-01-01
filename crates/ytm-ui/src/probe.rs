//! Debug-only widget geometry probe used by local layout-independent UI drivers.
//!
//! Linux smoke drivers cannot rely on fixed pixel coordinates when the visual
//! layout changes. In debug builds (`cfg(debug_assertions)`) every interactive
//! control instrumented in the UI records its rectangle, and when the
//! `YTMD_UI_PROBE` environment variable names a file the probe writes a TSV map
//! of `scope name x y w h focused` once per rendered frame.
//!
//! Release builds do not compile this module or the `probe_record!` macro body,
//! so neither the environment variable nor widget names leak into the release
//! binary.

use std::cell::RefCell;
use std::env;
use std::fs;
use std::path::PathBuf;

use egui::{Context, Rect};

struct ProbeState {
    path: Option<PathBuf>,
    lines: Vec<String>,
}

thread_local! {
    static STATE: RefCell<ProbeState> = const { RefCell::new(ProbeState { path: None, lines: Vec::new() }) };
}

/// Starts a frame: reads the probe path once and clears entries from the last
/// frame so closed windows and changed pages disappear from the report.
pub fn begin_frame() {
    let path = env::var_os("YTMD_UI_PROBE").map(PathBuf::from);
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.path = path;
        state.lines.clear();
    });
}

/// Records one control's rectangle (converted to physical pixels relative to
/// its viewport origin) under a `scope` ("main", "miniplayer", ...) and a
/// stable `name`.
pub fn record(ctx: &Context, scope: &str, name: &str, rect: Rect, focused: bool) {
    if !rect.is_positive() {
        return;
    }
    let ppp = ctx.pixels_per_point();
    let x = rect.min.x * ppp;
    let y = rect.min.y * ppp;
    let w = rect.width() * ppp;
    let h = rect.height() * ppp;
    let focused = u8::from(focused);
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        if state.path.is_none() {
            return;
        }
        state.lines.push(format!("{scope}\t{name}\t{x:.2}\t{y:.2}\t{w:.2}\t{h:.2}\t{focused}\n"));
    });
}

/// Flushes the entries gathered this frame atomically to the probe file.
pub fn end_frame() {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Some(path) = state.path.take() else {
            return;
        };
        if state.lines.is_empty() {
            return;
        }
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, state.lines.concat()).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
        state.lines.clear();
    });
}
