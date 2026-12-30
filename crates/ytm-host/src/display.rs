//! One line about the pixels on screen, so a blurry window can be diagnosed
//! from the log. Sizes and scales only.

use std::sync::{Mutex, PoisonError};

static LAST: Mutex<Option<String>> = Mutex::new(None);

/// The newest display line of the main window, for `--diagnose`.
pub fn last_display() -> Option<String> {
    LAST.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// What the system and the renderer believe about one window.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub client: [u32; 2],
    pub backbuffer: Option<[u32; 2]>,
    pub scale: f32,
    pub pixels_per_point: f32,
    pub zoom: f32,
    /// `None` off Windows.
    pub awareness: Option<&'static str>,
    pub window_dpi: Option<u32>,
    pub monitor: Option<[u32; 2]>,
    pub monitor_dpi: Option<u32>,
}

fn size(value: Option<[u32; 2]>) -> String {
    value.map_or_else(|| "unknown".into(), |[w, h]| format!("{w}x{h}"))
}

fn number(value: Option<u32>) -> String {
    value.map_or_else(|| "unknown".into(), |v| v.to_string())
}

impl Display {
    pub fn line(&self) -> String {
        format!(
            "display client={} backbuffer={} scale={:.3} ppp={:.3} zoom={:.3} awareness={} \
             window_dpi={} monitor={} monitor_dpi={}",
            size(Some(self.client)),
            size(self.backbuffer),
            self.scale,
            self.pixels_per_point,
            self.zoom,
            self.awareness.unwrap_or("unknown"),
            number(self.window_dpi),
            size(self.monitor),
            number(self.monitor_dpi),
        )
    }

    /// Why the picture may be stretched; empty when everything agrees.
    pub fn problems(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.backbuffer.is_some_and(|b| b != self.client) {
            out.push("backbuffer differs from the client area");
        }
        if (self.pixels_per_point - self.scale * self.zoom).abs() > 0.001 {
            out.push("pixels_per_point differs from scale times zoom");
        }
        if self.awareness.is_some_and(|a| a != "per-monitor") {
            out.push("process is not per-monitor DPI aware: Windows may stretch the window");
        }
        if self.window_dpi.is_some_and(|dpi| (dpi as f32 / 96.0 - self.scale).abs() > 0.01) {
            out.push("window DPI differs from the scale factor");
        }
        out
    }

    pub(crate) fn log(&self, root: bool) {
        let line = format!("{} window={}", self.line(), if root { "main" } else { "child" });
        ytm_os::diag::info(&line);
        for problem in self.problems() {
            ytm_os::diag::info(&format!("display warning: {problem}"));
        }
        if root {
            *LAST.lock().unwrap_or_else(PoisonError::into_inner) = Some(line);
        }
    }
}

/// `(awareness, window DPI, monitor DPI)` as Windows reports them.
#[cfg(target_os = "windows")]
pub(crate) fn system(
    window: &winit::window::Window,
) -> (Option<&'static str>, Option<u32>, Option<u32>) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::HMONITOR;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_PER_MONITOR_AWARE, DPI_AWARENESS_SYSTEM_AWARE, DPI_AWARENESS_UNAWARE,
        GetAwarenessFromDpiAwarenessContext, GetDpiForMonitor, GetDpiForWindow,
        GetThreadDpiAwarenessContext, MDT_EFFECTIVE_DPI,
    };
    use winit::platform::windows::MonitorHandleExtWindows;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    // SAFETY: plain queries about the calling thread.
    let awareness = unsafe { GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()) };
    let awareness = match awareness {
        DPI_AWARENESS_PER_MONITOR_AWARE => Some("per-monitor"),
        DPI_AWARENESS_SYSTEM_AWARE => Some("system"),
        DPI_AWARENESS_UNAWARE => Some("unaware"),
        _ => None,
    };
    let window_dpi = match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => {
            // SAFETY: the handle belongs to the live window.
            let dpi = unsafe { GetDpiForWindow(HWND(handle.hwnd.get() as *mut _)) };
            (dpi != 0).then_some(dpi)
        }
        _ => None,
    };
    let monitor_dpi = window.current_monitor().and_then(|monitor| {
        let (mut x, mut y) = (0, 0);
        // SAFETY: the monitor handle comes from winit; the outputs are locals.
        unsafe {
            GetDpiForMonitor(
                HMONITOR(monitor.hmonitor() as *mut _),
                MDT_EFFECTIVE_DPI,
                &mut x,
                &mut y,
            )
        }
        .ok()
        .map(|()| x)
    });
    (awareness, window_dpi, monitor_dpi)
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn system(
    _: &winit::window::Window,
) -> (Option<&'static str>, Option<u32>, Option<u32>) {
    (None, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> Display {
        Display {
            client: [1920, 1080],
            backbuffer: Some([1920, 1080]),
            scale: 1.5,
            pixels_per_point: 1.5,
            zoom: 1.0,
            awareness: Some("per-monitor"),
            window_dpi: Some(144),
            monitor: Some([2560, 1440]),
            monitor_dpi: Some(144),
        }
    }

    #[test]
    fn agreement_is_silent_and_every_mismatch_is_named() {
        assert!(good().problems().is_empty());
        let bad = Display {
            backbuffer: Some([1280, 720]),
            pixels_per_point: 1.0,
            awareness: Some("unaware"),
            window_dpi: Some(96),
            ..good()
        };
        assert_eq!(bad.problems().len(), 4);
        assert!(good().line().contains("client=1920x1080 backbuffer=1920x1080 scale=1.500"));
    }
}
