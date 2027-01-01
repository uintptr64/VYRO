//! Opens a URL in the user's browser on macOS.
//!
//! `NSWorkspace.openURL:`, which is what Electron's `shell.openExternal` uses. The URL has
//! already passed [`crate::external::ExternalLinkPolicy`], so it is an `http(s)` URL on an
//! allowed host; nothing here constructs a command line.

use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};
use ytm_core::CoreError;

pub(crate) fn open(url: &str) -> Result<(), CoreError> {
    let text = NSString::from_str(url);
    let Some(parsed) = NSURL::URLWithString(&text) else {
        return Err(CoreError::InvalidArgument(format!("not a url: {url}")));
    };
    let workspace = NSWorkspace::sharedWorkspace();
    if workspace.openURL(&parsed) {
        Ok(())
    } else {
        Err(CoreError::Unavailable("the default browser (NSWorkspace refused the URL)"))
    }
}
