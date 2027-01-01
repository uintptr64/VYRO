//! Display monitor work areas, for restoring windows on a still-existing monitor.
//!
//! The pure placement rules live in `ytm-state::bounds`; this module supplies the real
//! monitor rectangles (physical pixels, excluding the taskbar) through
//! `EnumDisplayMonitors`/`GetMonitorInfoW`. The primary monitor is returned first, which is
//! the order `ytm_state::bounds::place` expects when it has to re-centre an off-screen
//! window or place a first-run window.

use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, MONITORINFOF_PRIMARY};
use windows::core::BOOL;

use ytm_core::Rect;

pub(crate) fn work_areas() -> Vec<Rect> {
    let mut monitors: Vec<(bool, Rect)> = Vec::new();
    // SAFETY: the callback only pushes into the `Vec` behind `lparam`, which is alive for
    // the duration of `EnumDisplayMonitors`; passing no clip rectangle enumerates all
    // monitors on the virtual screen.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor),
            LPARAM((&mut monitors as *mut Vec<(bool, Rect)>) as isize),
        );
    }
    // Stable sort puts the primary monitor first while preserving enumeration order for the
    // rest; `EnumDisplayMonitors` makes no ordering guarantee.
    monitors.sort_by_key(|(primary, _)| !*primary);
    monitors.into_iter().map(|(_, rect)| rect).collect()
}

unsafe extern "system" fn enum_monitor(
    monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let mut info =
        MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `monitor` is supplied by the enumeration and `info` is a live, correctly
    // sized MONITORINFO out-parameter.
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info) };
    if ok.as_bool() {
        let work = info.rcWork;
        let width = (work.right - work.left).max(0) as u32;
        let height = (work.bottom - work.top).max(0) as u32;
        if width > 0 && height > 0 {
            let rect = Rect { x: work.left, y: work.top, width, height };
            let primary = (info.dwFlags & MONITORINFOF_PRIMARY) != 0;
            // SAFETY: `lparam` is the `&mut Vec` pointer passed by `work_areas` above.
            let list = unsafe { &mut *(lparam.0 as *mut Vec<(bool, Rect)>) };
            list.push((primary, rect));
        }
    }
    BOOL(1)
}

/// The work area and effective DPI scale of the monitor under the cursor.
///
/// Used on first start to centre a new window on the active monitor and choose a sensible
/// default size at 125 %, 150 % and 200 % scaling. Cursor-monitor selection matches where
/// the user launched the app; if the cursor query fails the caller falls back to the
/// default placement.
pub(crate) fn active_work_area() -> Option<(Rect, f32)> {
    let mut point = POINT::default();
    // SAFETY: `point` is a valid out-parameter for GetCursorPos.
    unsafe { GetCursorPos(&mut point) }.ok()?;
    // SAFETY: pure coordinate-to-monitor lookup with a fallback to the nearest monitor.
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    if monitor.0.is_null() {
        return None;
    }
    let mut info =
        MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `monitor` is a live HMONITOR and `info` is a correctly sized out-parameter.
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    // SAFETY: `monitor` is live and both out-parameters are local u32s.
    let dpi_ok =
        unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok();
    let scale = if dpi_ok && dpi_x > 0 { dpi_x as f32 / 96.0 } else { 1.0 };
    let work = info.rcWork;
    let width = (work.right - work.left).max(0) as u32;
    let height = (work.bottom - work.top).max(0) as u32;
    (width > 0 && height > 0).then_some((Rect { x: work.left, y: work.top, width, height }, scale))
}
