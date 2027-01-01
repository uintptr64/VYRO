//! Windows global shortcuts (spec §22, F327–F328).
//!
//! `RegisterHotKey` on a dedicated message-only window, because a hotkey needs an `HWND` to
//! deliver `WM_HOTKEY` to and this crate must not borrow the front end's window procedure.
//! A failed `RegisterHotKey` (the combination belongs to another application) becomes
//! `Ok(false)`, which the caller reports as [`crate::shortcuts::ShortcutFailure::Taken`].
//!
//! Modifier values are the `MOD_*` constants; the key is the accelerator's virtual-key
//! code, so `CmdOrCtrl` is `Control` and `Meta` is the Windows key.

use std::sync::Mutex;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
};
use ytm_core::CoreError;

use crate::accelerator::Accelerator;
use crate::shortcuts::ShortcutAction;
use crate::windows_impl::raw::{self, MessageWindow};
use crate::{OsRequest, RequestSink};

/// `MOD_NOREPEAT`: held keys do not retrigger, matching Electron's behaviour.
const MOD_NOREPEAT: u32 = 0x4000;

/// The running shortcut host.
struct Host {
    window: MessageWindow,
    registrations: Vec<(i32, ShortcutAction)>,
}

static HOST: Mutex<Option<Host>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Host>> {
    HOST.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `MOD_*` flags for an accelerator.
pub(crate) fn modifier_flags(accelerator: &Accelerator) -> u32 {
    let mut flags = MOD_NOREPEAT;
    if accelerator.shift {
        flags |= MOD_SHIFT.0;
    }
    if accelerator.cmd_or_ctrl {
        flags |= MOD_CONTROL.0;
    }
    if accelerator.alt {
        flags |= MOD_ALT.0;
    }
    if accelerator.meta {
        flags |= MOD_WIN.0;
    }
    flags
}

/// The hotkey id for a slot: the slot's index plus one, so 0 is never a valid id.
fn hotkey_id(action: ShortcutAction) -> i32 {
    crate::shortcuts::ALL_SHORTCUTS.iter().position(|slot| *slot == action).unwrap_or(0) as i32 + 1
}

/// Registers one accelerator.
pub(crate) fn register(
    action: ShortcutAction,
    accelerator: &Accelerator,
    sink: &RequestSink,
) -> Result<bool, CoreError> {
    let backend = crate::shortcuts::ShortcutBackend::detect();
    if !backend.available {
        return Ok(false);
    }
    let Some(code) = accelerator.native_codes(crate::Platform::Windows).code else {
        return Ok(false);
    };
    let mut guard = lock();
    let host = match guard.as_mut() {
        Some(host) => host,
        None => {
            let action_sink = sink.clone();
            let installer_quit = raw::installer_quit_message();
            let window =
                MessageWindow::open("VYRO shortcuts", move |_hwnd, message, wparam, _lparam| {
                    if message == installer_quit && installer_quit != 0 {
                        action_sink.push(OsRequest::InstallerQuit);
                        return;
                    }
                    // WM_HOTKEY (0x0312): its wParam is the id registered above.
                    if message == 0x0312 {
                        let id = wparam.0 as i32;
                        if let Some(action) = action_for_id(id) {
                            action_sink.push(OsRequest::Shortcut(action));
                        }
                    }
                })?;
            guard.insert(Host { window, registrations: Vec::new() })
        }
    };
    // SAFETY: registering a hotkey for our own hidden window; the call takes no pointers.
    let registered = unsafe {
        RegisterHotKey(
            Some(host.window.hwnd),
            hotkey_id(action),
            HOT_KEY_MODIFIERS(modifier_flags(accelerator)),
            code,
        )
    };
    match registered {
        Ok(()) => {
            host.registrations.push((hotkey_id(action), action));
            Ok(true)
        }
        // ERROR_HOTKEY_ALREADY_REGISTERED (1409) and friends: the combination is taken.
        Err(_) => Ok(false),
    }
}

/// The action registered under a hotkey id.
fn action_for_id(id: i32) -> Option<ShortcutAction> {
    lock()
        .as_ref()?
        .registrations
        .iter()
        .find(|(registered, _)| *registered == id)
        .map(|(_, action)| *action)
}

/// Unregisters everything and stops the message window. Idempotent.
pub(crate) fn uninstall() -> Result<(), CoreError> {
    let Some(host) = lock().take() else {
        return Ok(());
    };
    for (id, _) in &host.registrations {
        // SAFETY: unregistering ids we registered on our own window; failures are ignored
        // because the window is going away anyway.
        unsafe {
            let _ = UnregisterHotKey(Some(host.window.hwnd), *id);
        }
    }
    host.window.close();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_flags_are_the_win32_bits() {
        let parsed = Accelerator::parse("CmdOrCtrl+Shift+A").unwrap();
        let flags = modifier_flags(&parsed);
        assert_ne!(flags & MOD_CONTROL.0, 0);
        assert_ne!(flags & MOD_SHIFT.0, 0);
        assert_eq!(flags & MOD_ALT.0, 0);
        assert_eq!(flags & MOD_WIN.0, 0);
        assert_ne!(flags & MOD_NOREPEAT, 0);
    }

    #[test]
    fn every_slot_has_a_distinct_non_zero_hotkey_id() {
        let mut ids: Vec<i32> =
            crate::shortcuts::ALL_SHORTCUTS.iter().map(|slot| hotkey_id(*slot)).collect();
        assert!(ids.iter().all(|id| *id > 0));
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), crate::shortcuts::ALL_SHORTCUTS.len());
    }
}
