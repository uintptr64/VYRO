//! Sign-in: Google's own page as a child of the main window, only while the user
//! signs in. [`Flow`] drives it and is platform independent; a [`View`] is the
//! web view itself ([`webview2`] on Windows, [`fake`] in tests and elsewhere).
//!
//! Nothing typed into the page is read, logged or stored. The only things taken
//! from it are the cookies of the YouTube hosts and three page values.

pub mod fake;
pub mod flow;
pub mod host;
pub mod policy;
pub mod profile;
#[cfg(target_os = "windows")]
pub mod webview2;

pub use flow::{
    Accept, Answer, Export, Flow, HiddenReport, Renewed, Stage, View, ViewEvent, ViewFactory,
};
pub use host::{HostEvent, HostWindow};

/// Microsoft's download page for the WebView2 Runtime.
pub const RUNTIME_DOWNLOAD_URL: &str = "https://developer.microsoft.com/microsoft-edge/webview2/";

/// Where the view sits inside the window, in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}
