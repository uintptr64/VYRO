//! The `ytmd://` handler on macOS.
//!
//! macOS takes URL schemes from an app bundle's `Info.plist`: the `CFBundleURLTypes` array
//! must contain a `CFBundleURLSchemes` entry with `ytmd`, and the bundle has to be
//! registered with LaunchServices. A bare executable has no `Info.plist` to edit, and the
//! plist is covered by the code signature once the app is signed, so this backend cannot
//! register itself. It reports `Unavailable` with that explanation and
//! [`ProtocolState::unsupported`] rather than pretending.
//!
//! The shipping app's bundle will carry the declaration; this module is where the check
//! lives so a packaged build can verify it at startup.

use std::path::Path;

use ytm_core::CoreError;

use crate::protocol::ProtocolState;

/// The bundle-identifier key the app reads to tell it is running from a bundle.
pub(crate) const BUNDLE_ID_ENV: &str = "__CFBundleIdentifier";

pub(crate) fn state() -> Result<ProtocolState, CoreError> {
    // Running from a bundle is necessary but not sufficient: the `Info.plist` also has to
    // declare the scheme. That is read by the packager, not by this crate.
    if std::env::var(BUNDLE_ID_ENV).as_deref() == Ok(ytm_core::identity::MACOS_BUNDLE_ID) {
        return Ok(ProtocolState {
            registered: true,
            executable: None,
            location: Some(Path::new("Contents/Info.plist").to_path_buf()),
        });
    }
    Ok(ProtocolState::unsupported())
}

pub(crate) fn register(_executable: &Path) -> Result<ProtocolState, CoreError> {
    Err(CoreError::Unavailable(
        "registering ytmd:// on macOS (the scheme must be declared in the app bundle's \
         Info.plist, which a bare binary cannot edit)",
    ))
}

pub(crate) fn unregister() -> Result<ProtocolState, CoreError> {
    Err(CoreError::Unavailable(
        "unregistering ytmd:// on macOS (the scheme is declared in the app bundle's Info.plist)",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_a_bundle_the_answer_is_unsupported_not_a_lie() {
        if std::env::var(BUNDLE_ID_ENV).is_ok() {
            return;
        }
        assert_eq!(state().unwrap(), ProtocolState::unsupported());
        let error = register(Path::new("/usr/local/bin/vyro")).unwrap_err();
        assert!(matches!(error, CoreError::Unavailable(_)), "{error:?}");
        let error = unregister().unwrap_err();
        assert!(matches!(error, CoreError::Unavailable(_)), "{error:?}");
    }
}
