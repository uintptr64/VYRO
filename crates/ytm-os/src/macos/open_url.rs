//! macOS `open-url` AppleEvent delivery (spec §3.12, §25.1; F022).
//!
//! When macOS opens a `ytmd://` link it sends the application a
//! `kInternetEventClass`/`kAEGetURL` (`GURL`/`GURL`) Apple event. An
//! `NSAppleEventManager` handler reads the direct-object descriptor's string value and
//! pushes the same [`crate::OsRequest::DeepLink`] the argv path produces. Main-thread-only
//! and compile-checked only on macOS (D-018).

use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol, NSString};
use ytm_core::CoreError;

use crate::RequestSink;
use crate::open_url::request_for_open_url;

/// `kInternetEventClass` / `kAEGetURL` (both are the four-character code `GURL`).
const GURL: u32 = 0x4755_524c;
/// `keyDirectObject` (the four-character code `----`).
const KEY_DIRECT_OBJECT: u32 = 0x2d2d_2d2d;

#[derive(Debug)]
pub(crate) struct OpenUrlTargetIvars {
    sink: RequestSink,
}

define_class!(
    /// The `NSObject` the AppleEvent manager sends `handleGetURLEvent:withReplyEvent:` to.
    #[unsafe(super(NSObject))]
    #[name = "YtmOsOpenUrlTarget"]
    #[ivars = OpenUrlTargetIvars]
    pub(crate) struct OpenUrlTarget;

    unsafe impl NSObjectProtocol for OpenUrlTarget {}

    impl OpenUrlTarget {
        /// `handleGetURLEvent:withReplyEvent:`, the selector registered with the manager.
        #[unsafe(method(handleGetURLEvent:withReplyEvent:))]
        fn handle_get_url_event(&self, event: Option<&AnyObject>, _reply: Option<&AnyObject>) {
            let Some(event) = event else {
                return;
            };
            let Some(url) = extract_url(event) else {
                return;
            };
            self.ivars().sink.push(request_for_open_url(&url));
        }
    }
);

impl OpenUrlTarget {
    fn new(sink: RequestSink) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OpenUrlTargetIvars { sink });
        // SAFETY: `NSObject`'s designated initialiser; the ivars are already set.
        unsafe { msg_send![super(this), init] }
    }
}

/// Reads the direct-object string from an Apple event descriptor.
fn extract_url(event: &AnyObject) -> Option<String> {
    // SAFETY: `paramDescriptorForKeyword:` is the documented accessor on
    // `NSAppleEventDescriptor`; it returns nil or a retained descriptor.
    let descriptor: Option<Retained<AnyObject>> =
        unsafe { msg_send![event, paramDescriptorForKeyword: KEY_DIRECT_OBJECT] };
    let descriptor = descriptor?;
    // SAFETY: `stringValue` is the documented accessor; it returns nil when the
    // descriptor is not a string.
    let value: Option<Retained<NSString>> = unsafe { msg_send![&*descriptor, stringValue] };
    value.map(|text| text.to_string())
}

struct InstalledOpenUrl {
    _target: Retained<OpenUrlTarget>,
}

// SAFETY: the target is a main-thread-only AppKit object; access is serialised by the
// mutex and every path checks `MainThreadMarker`.
unsafe impl Send for InstalledOpenUrl {}

static OPEN_URL: Mutex<Option<InstalledOpenUrl>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<InstalledOpenUrl>> {
    OPEN_URL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registers the `kAEGetURL` handler. Idempotent.
pub(crate) fn install(sink: &RequestSink) -> Result<(), CoreError> {
    let mut guard = lock();
    if guard.is_some() {
        return Ok(());
    }
    if MainThreadMarker::new().is_none() {
        return Err(CoreError::Unavailable("macOS open-url events (not on the main thread)"));
    }
    let target = OpenUrlTarget::new(sink.clone());
    // SAFETY: `sharedAppleEventManager` returns the process-wide manager; the selector
    // is the method defined on `OpenUrlTarget` above and the target is kept alive.
    let manager: *mut AnyObject =
        unsafe { msg_send![objc2::class!(NSAppleEventManager), sharedAppleEventManager] };
    if manager.is_null() {
        return Err(CoreError::Unavailable("NSAppleEventManager"));
    }
    let selector: Sel = sel!(handleGetURLEvent:withReplyEvent:);
    let _: () = unsafe {
        msg_send![&*manager, setEventHandler: &*target, andSelector: selector, forEventClass: GURL, andEventID: GURL]
    };
    *guard = Some(InstalledOpenUrl { _target: target });
    Ok(())
}

/// Removes the `kAEGetURL` handler. Idempotent.
pub(crate) fn uninstall() {
    if let Some(installed) = lock().take() {
        if MainThreadMarker::new().is_some() {
            // SAFETY: as in `install`, the shared manager is live.
            let manager: *mut AnyObject =
                unsafe { msg_send![objc2::class!(NSAppleEventManager), sharedAppleEventManager] };
            if !manager.is_null() {
                let _: () = unsafe {
                    msg_send![&*manager, removeEventHandlerForEventClass: GURL, andEventID: GURL]
                };
            }
        }
        let _ = installed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registering_off_the_main_thread_is_refused() {
        if MainThreadMarker::new().is_none() {
            let error = install(&Default::default()).unwrap_err();
            assert!(matches!(error, CoreError::Unavailable(_)), "{error:?}");
        }
    }

    #[test]
    fn uninstalling_when_idle_is_a_no_op() {
        uninstall();
        uninstall();
    }
}
