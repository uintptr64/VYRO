//! All the sign-in view needs from the application window, whatever draws it
//! (eframe today, another winit host later): a [`HostWindow`] once, then
//! [`HostEvent`]s. Both are for the thread that owns the window.

use std::sync::Arc;

use raw_window_handle::RawWindowHandle;

use crate::Bounds;

/// The main window.
pub struct HostWindow {
    /// Its handle; the view is created as a child of a Win32 window.
    pub handle: RawWindowHandle,
    /// Requests a repaint, so that [`crate::Flow::tick`] runs.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// What happens to the window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HostEvent {
    /// The content rectangle for the page, in physical pixels. Send after every
    /// resize or DPI change. WebView2 follows the monitor's scale itself;
    /// `scale` is the host's, for views that do not.
    Layout { content: Bounds, scale: f32 },
    /// False while minimised or in the tray.
    Shown(bool),
    /// Keyboard focus should go into the page.
    Focus,
    /// The application is closing: end the sign-in now (waits, bounded).
    Close,
}
