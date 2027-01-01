//! macOS global shortcuts (spec §22, D-019).
//!
//! macOS has no public API for an ordinary process to grab a global key combination: the
//! documented route is a `CGEventTap` or an `NSEvent` global monitor, and both need either
//! Accessibility permission or a signed app with the right entitlements. Registering a
//! system-wide shortcut on macOS is therefore a sandbox/entitlement decision, not a code
//! path this crate can take unilaterally.
//!
//! The backend reports [`crate::shortcuts::ShortcutFailure::Unsupported`] with that
//! explanation instead of claiming a shortcut that will never fire — the same honesty the
//! Wayland path uses (D-019). The rest of §22 (the grammar, the mapping to commands, the
//! failure reporting) is shared and works everywhere.

use ytm_core::CoreError;

use crate::RequestSink;
use crate::accelerator::Accelerator;
use crate::shortcuts::ShortcutAction;

/// Registers one accelerator. Always `Ok(false)` on macOS: there is no backend.
pub(crate) fn register(
    _action: ShortcutAction,
    _accelerator: &Accelerator,
    _sink: &RequestSink,
) -> Result<bool, CoreError> {
    Ok(false)
}

/// Nothing to unregister. Idempotent.
pub(crate) fn uninstall() -> Result<(), CoreError> {
    Ok(())
}

/// The explanation the settings UI shows for a macOS shortcut that cannot be registered.
#[cfg(test)]
pub(crate) const UNSUPPORTED_NOTE: &str = "Global shortcuts need Accessibility permission on macOS, which this build does not \
     request. Use the media keys (they work through Now Playing) or the menu-bar menu.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registering_never_claims_success() {
        let accelerator = Accelerator::parse("CmdOrCtrl+Shift+A").unwrap();
        assert_eq!(
            register(ShortcutAction::PlayPause, &accelerator, &Default::default()),
            Ok(false)
        );
        uninstall().unwrap();
    }

    #[test]
    fn the_note_says_what_to_do_instead() {
        assert!(UNSUPPORTED_NOTE.contains("Accessibility"));
        assert!(UNSUPPORTED_NOTE.contains("media keys"));
    }
}
