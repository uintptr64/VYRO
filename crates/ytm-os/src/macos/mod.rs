//! The macOS backend (spec §19, §20, §6.1 `general.startOnBoot`).
//!
//! AppKit and MediaPlayer, through `objc2`/`objc2-app-kit`/`objc2-media-player`:
//!
//! * the tray is an `NSStatusItem` with the `trayTemplate.png` image (a template image, so
//!   macOS tints it for light and dark menu bars) and the same menu items as every other
//!   platform, built from [`crate::tray::context_menu`];
//! * now playing is `MPNowPlayingInfoCenter` plus the relevant `MPRemoteCommand`s, which is
//!   what makes the media keys and the Control Centre widget work;
//! * the login item is a `LaunchAgent` plist in `~/Library/LaunchAgents`.
//!
//! Every AppKit call has to run on the main thread. The backends here do not spawn threads:
//! they assume the caller is the front end, and [`crate::OsLayer::enable`] documents that it
//! must be called from the main thread on macOS. A backend reached from another thread
//! reports [`ytm_core::CoreError::Unavailable`] rather than crashing.

pub(crate) mod autostart;
pub(crate) mod dock;
pub(crate) mod external;
pub(crate) mod http;
pub(crate) mod menu;
pub(crate) mod notifications;
pub(crate) mod now_playing;
pub(crate) mod open_url;
pub(crate) mod protocol;
pub(crate) mod shortcuts;
pub(crate) mod tray;

/// Whether the current thread is the main thread, which AppKit requires.
///
/// Used by the tests; the production paths use [`objc2::MainThreadMarker::new`], which is
/// the type the bindings demand anyway.
#[cfg(test)]
pub(crate) fn on_main_thread() -> bool {
    objc2_foundation::NSThread::isMainThread_class()
}
