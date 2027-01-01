//! Keeping a restored window on a screen that still exists.
//!
//! The original stored `windowBounds` as `{x, y, width, height}` and passed it straight to
//! `BrowserWindow`. Unplug the monitor those coordinates describe and the window is created
//! off-screen: it is running, it has focus, and the user cannot see it. Nothing in the
//! Electron app corrected for that.
//!
//! This module is that correction, and it is a pure function so it can be tested exhaustively:
//!
//! * a window that is **still partly visible** on some monitor is kept exactly as saved —
//!   users do deliberately park a window half off the edge;
//! * a window that is **not visible anywhere** keeps its size (clamped to the monitor and to
//!   the window's minimum) and is centred on the primary monitor;
//! * a window **smaller than the window's minimum** is grown to the minimum, which is what
//!   Electron's `minWidth`/`minHeight` would have done on the first resize anyway;
//! * with **no monitors known** (a headless test, or a compositor that has not answered yet)
//!   only the minimum clamp is applied — guessing a screen size is worse than passing the
//!   saved bounds through.

use ytm_core::Rect;

/// How much of a window must be on a monitor for it to count as visible.
///
/// The original's title bar is 36 logical pixels tall, so a 64×32 corner is enough for a user
/// to grab and drag the window back. Below this, the window is unreachable.
pub const MIN_VISIBLE_WIDTH: u32 = 64;
/// See [`MIN_VISIBLE_WIDTH`].
pub const MIN_VISIBLE_HEIGHT: u32 = 32;

/// One monitor's usable area.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Monitor {
    /// Usable area (excluding task bars and docks), in the same physical pixels as [`Rect`].
    pub work_area: Rect,
}

impl Monitor {
    /// A monitor with the given work area.
    pub const fn new(work_area: Rect) -> Self {
        Self { work_area }
    }
}

/// The size rules one kind of window has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSpec {
    /// Smallest width the window may have (Electron's `minWidth`).
    pub min_width: u32,
    /// Smallest height the window may have (Electron's `minHeight`).
    pub min_height: u32,
    /// Width to use when there is nothing saved.
    pub default_width: u32,
    /// Height to use when there is nothing saved.
    pub default_height: u32,
}

impl WindowSpec {
    /// The main window: 1280×720 at 100 % zoom, minimum 156×180 (spec §4.3).
    pub const fn main_window() -> Self {
        Self { min_width: 156, min_height: 180, default_width: 1280, default_height: 720 }
    }

    /// The miniplayer: 600×400, minimum 240×240 (spec §4.3).
    pub const fn miniplayer() -> Self {
        Self { min_width: 240, min_height: 240, default_width: 600, default_height: 400 }
    }

    fn clamp_size(self, width: u32, height: u32) -> (u32, u32) {
        (width.max(self.min_width), height.max(self.min_height))
    }
}

/// Where a window should be created, given what was saved and what monitors exist now.
///
/// `saved` is `None` on a first run. `monitors` is empty when the platform has not reported a
/// screen (headless tests).
pub fn place(saved: Option<Rect>, monitors: &[Monitor], spec: WindowSpec) -> Rect {
    let Some(primary) = monitors.first() else {
        return match saved {
            Some(bounds) => sized(bounds, spec),
            None => Rect { x: 0, y: 0, width: spec.default_width, height: spec.default_height },
        };
    };
    let Some(bounds) = saved else {
        return centred(spec.default_width, spec.default_height, primary.work_area, spec);
    };
    let bounds = sized(bounds, spec);
    if monitors.iter().any(|monitor| is_visible(bounds, monitor.work_area)) {
        return bounds;
    }
    centred(bounds.width, bounds.height, primary.work_area, spec)
}

/// Default placement for a first start, centred in the active monitor's work area.
///
/// The default size is logical (DIP) and capped at 90 % of the work area at the active
/// monitor's scale, so 1280×720 stays 1280×720 at 125 %, becomes 1152×624 logical at
/// 150 % and 864×468 logical at 200 % on a 1920×1080 screen.
pub fn first_run_bounds(work_area: Rect, scale: f32, spec: WindowSpec) -> Rect {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let max_width_dip = ((work_area.width as f32) * 0.9 / scale).floor();
    let max_height_dip = ((work_area.height as f32) * 0.9 / scale).floor();
    let width_dip = (spec.default_width as f32).min(max_width_dip.max(spec.min_width as f32));
    let height_dip = (spec.default_height as f32).min(max_height_dip.max(spec.min_height as f32));
    let width = ((width_dip * scale).round() as u32)
        .clamp(spec.min_width, work_area.width.max(spec.min_width));
    let height = ((height_dip * scale).round() as u32)
        .clamp(spec.min_height, work_area.height.max(spec.min_height));
    let x = i64::from(work_area.x) + (i64::from(work_area.width) - i64::from(width)) / 2;
    let y = i64::from(work_area.y) + (i64::from(work_area.height) - i64::from(height)) / 2;
    Rect {
        x: i32::try_from(x).unwrap_or(work_area.x),
        y: i32::try_from(y).unwrap_or(work_area.y),
        width,
        height,
    }
}

/// Grows a window that is smaller than the minimum, keeping its position.
fn sized(bounds: Rect, spec: WindowSpec) -> Rect {
    let (width, height) = spec.clamp_size(bounds.width, bounds.height);
    Rect { x: bounds.x, y: bounds.y, width, height }
}

/// Whether enough of `window` sits inside `area` for the user to reach it.
pub fn is_visible(window: Rect, area: Rect) -> bool {
    let overlap_width = overlap(window.x, window.width, area.x, area.width);
    let overlap_height = overlap(window.y, window.height, area.y, area.height);
    overlap_width >= MIN_VISIBLE_WIDTH.min(window.width) && overlap_height >= MIN_VISIBLE_HEIGHT
}

/// The overlap of two spans in one axis, as a non-negative width.
fn overlap(a_start: i32, a_len: u32, b_start: i32, b_len: u32) -> u32 {
    let a_end = i64::from(a_start) + i64::from(a_len);
    let b_end = i64::from(b_start) + i64::from(b_len);
    let start = i64::from(a_start).max(i64::from(b_start));
    let end = a_end.min(b_end);
    if end <= start { 0 } else { u32::try_from(end - start).unwrap_or(u32::MAX) }
}

/// Centres a window of `width`×`height` on `area`, clamped so it fits when the area is small.
fn centred(width: u32, height: u32, area: Rect, spec: WindowSpec) -> Rect {
    let (width, height) = spec.clamp_size(
        width.min(area.width.max(spec.min_width)),
        height.min(area.height.max(spec.min_height)),
    );
    let x = i64::from(area.x) + (i64::from(area.width) - i64::from(width)) / 2;
    let y = i64::from(area.y) + (i64::from(area.height) - i64::from(height)) / 2;
    Rect {
        x: i32::try_from(x).unwrap_or(area.x),
        y: i32::try_from(y).unwrap_or(area.y),
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(x: i32, y: i32, width: u32, height: u32) -> Monitor {
        Monitor::new(Rect { x, y, width, height })
    }

    #[test]
    fn a_visible_window_is_left_alone() {
        let saved = Rect { x: 100, y: 80, width: 1000, height: 700 };
        let placed = place(Some(saved), &[monitor(0, 0, 1920, 1080)], WindowSpec::main_window());
        assert_eq!(placed, saved);
    }

    #[test]
    fn a_window_half_off_the_edge_is_still_the_users_choice() {
        let saved = Rect { x: 1820, y: 0, width: 1000, height: 700 };
        let placed = place(Some(saved), &[monitor(0, 0, 1920, 1080)], WindowSpec::main_window());
        assert_eq!(placed, saved, "100 pixels are visible: keep it");
    }

    #[test]
    fn a_window_on_a_removed_monitor_is_centred_on_the_primary() {
        let saved = Rect { x: 2600, y: 120, width: 1000, height: 700 };
        let placed = place(Some(saved), &[monitor(0, 0, 1920, 1080)], WindowSpec::main_window());
        assert_eq!(placed.width, 1000);
        assert_eq!(placed.height, 700);
        assert_eq!(placed.x, (1920 - 1000) / 2);
        assert_eq!(placed.y, (1080 - 700) / 2);
        assert!(is_visible(placed, Rect { x: 0, y: 0, width: 1920, height: 1080 }));
    }

    #[test]
    fn a_second_monitor_keeps_a_window_that_lives_there() {
        let monitors = [monitor(0, 0, 1920, 1080), monitor(1920, 0, 2560, 1440)];
        let saved = Rect { x: 2600, y: 120, width: 1000, height: 700 };
        assert_eq!(place(Some(saved), &monitors, WindowSpec::main_window()), saved);
    }

    #[test]
    fn a_tiny_window_is_grown_to_the_minimum() {
        let saved = Rect { x: 10, y: 10, width: 20, height: 10 };
        let placed = place(Some(saved), &[monitor(0, 0, 1920, 1080)], WindowSpec::main_window());
        assert_eq!(placed.x, 10);
        assert_eq!(placed.y, 10);
        assert_eq!(placed.width, 156);
        assert_eq!(placed.height, 180);
    }

    #[test]
    fn the_miniplayer_has_its_own_minimum() {
        let saved = Rect { x: 0, y: 0, width: 100, height: 100 };
        let placed = place(Some(saved), &[monitor(0, 0, 1920, 1080)], WindowSpec::miniplayer());
        assert_eq!(placed.width, 240);
        assert_eq!(placed.height, 240);
    }

    #[test]
    fn a_first_run_is_a_centred_default() {
        let placed = place(None, &[monitor(0, 0, 1920, 1080)], WindowSpec::main_window());
        assert_eq!(placed, Rect { x: 320, y: 180, width: 1280, height: 720 });
        let mini = place(None, &[monitor(0, 0, 1920, 1080)], WindowSpec::miniplayer());
        assert_eq!(mini, Rect { x: 660, y: 340, width: 600, height: 400 });
    }

    #[test]
    fn a_small_screen_still_fits_the_window() {
        let placed = place(None, &[monitor(0, 0, 800, 600)], WindowSpec::main_window());
        assert_eq!(placed.width, 800);
        assert_eq!(placed.height, 600);
        assert_eq!(placed.x, 0);
        assert_eq!(placed.y, 0);
    }

    #[test]
    fn no_monitors_keeps_the_saved_bounds_with_the_minimum_applied() {
        let saved = Rect { x: 5, y: 6, width: 10, height: 10 };
        assert_eq!(
            place(Some(saved), &[], WindowSpec::main_window()),
            Rect { x: 5, y: 6, width: 156, height: 180 }
        );
        assert_eq!(
            place(None, &[], WindowSpec::main_window()),
            Rect { x: 0, y: 0, width: 1280, height: 720 }
        );
    }

    #[test]
    fn a_negative_position_is_visible_when_it_overlaps() {
        // A monitor to the left of the primary has negative coordinates.
        let monitors = [monitor(0, 0, 1920, 1080), monitor(-1920, 0, 1920, 1080)];
        let saved = Rect { x: -1500, y: 100, width: 800, height: 600 };
        assert_eq!(place(Some(saved), &monitors, WindowSpec::main_window()), saved);
    }

    #[test]
    fn overlap_never_underflows() {
        assert_eq!(overlap(i32::MIN, 100, i32::MAX, 100), 0);
        assert_eq!(overlap(0, 100, 50, 100), 50);
        assert_eq!(overlap(0, 100, 100, 100), 0);
    }

    #[test]
    fn first_run_is_centred_and_scaled_sensibly_at_125_150_and_200_percent() {
        let work = Rect { x: 0, y: 0, width: 1920, height: 1040 };
        let cases =
            [(1.0f32, 1280u32, 720u32), (1.25, 1600, 900), (1.5, 1728, 936), (2.0, 1728, 936)];
        for (scale, width, height) in cases {
            let placed = first_run_bounds(work, scale, WindowSpec::main_window());
            assert_eq!((placed.width, placed.height), (width, height), "scale {scale}");
            assert_eq!(placed.x, (1920 - width) as i32 / 2, "scale {scale}");
            assert_eq!(placed.y, (1040 - height) as i32 / 2, "scale {scale}");
            assert!(placed.width <= (work.width as f32 * 0.9) as u32 + 1);
            assert!(placed.height <= (work.height as f32 * 0.9) as u32 + 1);
        }
        // A tiny work area still gives at least the minimum size and stays clamped.
        let tiny = Rect { x: -800, y: 0, width: 800, height: 600 };
        let placed = first_run_bounds(tiny, 2.0, WindowSpec::main_window());
        assert!(placed.width >= 156 && placed.width <= 800);
        assert!(placed.height >= 180 && placed.height <= 600);
        assert!(placed.x >= -800 && placed.x + placed.width as i32 <= 0);

        // Miniplayer uses the same first-start rule with its own size/minimum.
        let mini = first_run_bounds(work, 2.0, WindowSpec::miniplayer());
        assert!(mini.width >= 240 && mini.height >= 240);
        assert_eq!(mini.x, (1920 - mini.width as i32) / 2);
        assert_eq!(mini.y, (1040 - mini.height as i32) / 2);
    }

    #[test]
    fn f036_main_window_creation_defaults_and_minimums_match_the_spec() {
        let main = WindowSpec::main_window();
        assert_eq!((main.default_width, main.default_height), (1280, 720));
        assert_eq!((main.min_width, main.min_height), (156, 180));
        let placed = place(None, &[monitor(0, 0, 2560, 1440)], main);
        assert_eq!(placed, Rect { x: 640, y: 360, width: 1280, height: 720 });
        let saved = Rect { x: 20, y: 30, width: 100, height: 90 };
        let restored = place(Some(saved), &[monitor(0, 0, 2560, 1440)], main);
        assert_eq!(restored, Rect { x: 20, y: 30, width: 156, height: 180 });
        let mini = WindowSpec::miniplayer();
        assert_eq!((mini.default_width, mini.default_height), (600, 400));
        assert_eq!((mini.min_width, mini.min_height), (240, 240));
    }
}
