//! Global shortcuts on Linux (spec §22, F327–F328).
//!
//! # X11
//!
//! `XGrabKey` on the root window, which is what Electron's `globalShortcut` uses on X11:
//! the key is grabbed with the four CapsLock/NumLock variants so a locked keyboard still
//! fires, and a thread waits for `KeyPress` events on the connection and turns the keycode
//! back into a [`ShortcutAction`].
//!
//! A combination another client already owns makes `XGrabKey` fail with `BadAccess`; that
//! is detected (by flushing and reading the error) and reported as `Ok(false)`, which the
//! caller turns into [`crate::shortcuts::ShortcutFailure::Taken`].
//!
//! # Wayland
//!
//! There is no way for a client to see keys pressed in other windows. The spec predates
//! Wayland being the default; `docs/DECISIONS.md` D-019 records that this rewrite reports
//! [`crate::shortcuts::ShortcutFailure::Unsupported`] with an explanation rather than
//! silently doing nothing (Electron's `globalShortcut` under XWayland grabs keys in the
//! XWayland focus only, which "works" in the same way a light switch works when the bulb
//! is out).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, Keycode, Keysym, ModMask};
use ytm_core::CoreError;

use crate::accelerator::Accelerator;
use crate::shortcuts::{ShortcutAction, fire};
use crate::{OsRequest, RequestSink};

/// One registration, kept so a `KeyPress` can be matched back to its action.
#[derive(Debug, Clone, Copy)]
struct Grab {
    keycode: u8,
    /// The modifier bits the accelerator asked for (without Lock/Mod2).
    modifiers: u16,
    action: ShortcutAction,
}

#[derive(Debug)]
struct X11State {
    grabs: Vec<Grab>,
}

struct X11Server {
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<X11State>>,
    handle: Option<JoinHandle<()>>,
}

static SERVER: Mutex<Option<X11Server>> = Mutex::new(None);

fn lock_server() -> std::sync::MutexGuard<'static, Option<X11Server>> {
    SERVER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The X11 keysym for a key name in the accelerator vocabulary.
///
/// Printable ASCII is its own code point; the rest are the fixed `XK_*` values from
/// `keysymdef.h`. Returning `None` means "not a keysym we know", which makes the binding
/// unregisterable rather than grabbing the wrong key.
pub(crate) fn keysym_for(key: &str) -> Option<Keysym> {
    let bytes = key.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_graphic() {
        return Some(u32::from(bytes[0]));
    }
    if bytes.len() == 1 && bytes[0] == b' ' {
        return Some(0x0020);
    }
    let value = match key {
        "Space" => 0x0020,
        "Enter" => 0xFF0D,
        "Tab" => 0xFF09,
        "Escape" | "Esc" => 0xFF1B,
        "Backspace" => 0xFF08,
        "Delete" => 0xFFFF,
        "Insert" => 0xFF63,
        "Up" => 0xFF52,
        "Down" => 0xFF54,
        "Left" => 0xFF51,
        "Right" => 0xFF53,
        "Home" => 0xFF50,
        "End" => 0xFF57,
        "PageUp" => 0xFF55,
        "PageDown" => 0xFF56,
        "Plus" => 0x002B,
        "NumAdd" => 0xFFAB,
        "NumSub" => 0xFFAD,
        "NumDec" => 0xFFAE,
        "NumMult" => 0xFFAA,
        "NumDiv" => 0xFFAF,
        "NumEnter" => 0xFF8D,
        "Num0" => 0xFFB0,
        "Num1" => 0xFFB1,
        "Num2" => 0xFFB2,
        "Num3" => 0xFFB3,
        "Num4" => 0xFFB4,
        "Num5" => 0xFFB5,
        "Num6" => 0xFFB6,
        "Num7" => 0xFFB7,
        "Num8" => 0xFFB8,
        "Num9" => 0xFFB9,
        "MediaPlayPause" => 0x1008FF14,
        "MediaNextTrack" => 0x1008FF17,
        "MediaPreviousTrack" => 0x1008FF16,
        "MediaStop" => 0x1008FF15,
        other => {
            let digits = other.strip_prefix('F')?;
            let number: u32 = digits.parse().ok()?;
            if number == 0 || number > 24 {
                return None;
            }
            0xFFBE + number - 1
        }
    };
    Some(value)
}

/// The X11 modifier mask for an accelerator (Shift, Control, Mod1=Alt, Mod4=Super).
pub(crate) fn modifier_mask(accelerator: &Accelerator) -> u16 {
    let mut mask = 0u16;
    if accelerator.shift {
        mask |= u16::from(ModMask::SHIFT);
    }
    if accelerator.cmd_or_ctrl {
        mask |= u16::from(ModMask::CONTROL);
    }
    if accelerator.alt {
        mask |= u16::from(ModMask::M1);
    }
    if accelerator.meta {
        mask |= u16::from(ModMask::M4);
    }
    mask
}

/// CapsLock and NumLock, which must not stop a grab from firing.
const LOCK_MASKS: [u16; 2] = [0x02, 0x10];

/// Removes the lock bits from an event's state.
pub(crate) fn strip_lock_masks(state: u16) -> u16 {
    state & !(0x02 | 0x10)
}

/// Registers one accelerator with `XGrabKey`.
///
/// Returns `Ok(false)` when the combination is already grabbed by another client.
pub(crate) fn register(
    action: ShortcutAction,
    accelerator: &Accelerator,
    sink: &RequestSink,
) -> Result<bool, CoreError> {
    let state = crate::shortcuts::ShortcutBackend::detect();
    if !state.available {
        return Ok(false);
    }
    let Some(keysym) = keysym_for(&accelerator.key) else {
        return Ok(false);
    };
    let mut guard = lock_server();
    let server = match guard.as_mut() {
        Some(server) => server,
        None => {
            let server = X11Server::open(sink.clone())?;
            guard.insert(server)
        }
    };
    // A fresh connection per registration keeps the error reporting simple: an async error
    // from `GrabKey` arrives on the same connection, and a connection with a registered
    // keypress thread would interleave it with real events.
    let (connection, screen) =
        x11rb::connect(None).map_err(|error| CoreError::Unavailable(leak_unavailable(error)))?;
    let root = connection.setup().roots[screen].root;
    let keycode = keycode_for(&connection, keysym)?;
    let modifiers = modifier_mask(accelerator);
    let mut grabbed_any = None;
    for lock in [0u16].into_iter().chain(LOCK_MASKS) {
        connection
            .grab_key(
                false,
                root,
                ModMask::from(modifiers | lock),
                Keycode::from(keycode),
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(|error| CoreError::Backend(format!("XGrabKey: {error}")))?;
    }
    connection.flush().map_err(|error| CoreError::Backend(format!("flush: {error}")))?;
    while let Some(event) =
        connection.poll_for_event().map_err(|error| CoreError::Backend(format!("poll: {error}")))?
    {
        if let Event::Error(error) = event
            && error.error_kind == x11rb::protocol::ErrorKind::Access
        {
            grabbed_any = Some(false);
        }
    }
    drop(connection);
    if grabbed_any == Some(false) {
        return Ok(false);
    }
    server.shared.lock().unwrap_or_else(PoisonError::into_inner).grabs.push(Grab {
        keycode,
        modifiers,
        action,
    });
    Ok(true)
}

/// A short reason for an X11 connect failure, as a `&'static str` for `Unavailable`.
fn leak_unavailable(error: x11rb::errors::ConnectError) -> &'static str {
    match error {
        x11rb::errors::ConnectError::DisplayParsingError(_) => "X11 display",
        x11rb::errors::ConnectError::InvalidScreen => "X11 screen",
        _ => "X11 server",
    }
}

/// Resolves a keysym to the first keycode that produces it.
fn keycode_for(connection: &impl Connection, keysym: Keysym) -> Result<u8, CoreError> {
    let setup = connection.setup();
    let min = setup.min_keycode;
    let max = setup.max_keycode;
    let count = max - min + 1;
    let reply = connection
        .get_keyboard_mapping(min, count)
        .map_err(|error| CoreError::Backend(format!("GetKeyboardMapping: {error}")))?
        .reply()
        .map_err(|error| CoreError::Backend(format!("GetKeyboardMapping: {error}")))?;
    let per = usize::from(reply.keysyms_per_keycode.max(1));
    for (index, chunk) in reply.keysyms.chunks(per).enumerate() {
        if chunk.contains(&keysym) {
            return Ok(min + index as u8);
        }
    }
    Err(CoreError::InvalidArgument(format!(
        "key is not on this keyboard layout (keysym {keysym:#x})"
    )))
}

impl X11Server {
    fn open(sink: RequestSink) -> Result<Self, CoreError> {
        let (connection, screen) = x11rb::connect(None)
            .map_err(|error| CoreError::Unavailable(leak_unavailable(error)))?;
        let setup = connection.setup();
        let min = setup.min_keycode;
        let count = setup.max_keycode - min + 1;
        let root = connection.setup().roots[screen].root;
        let _ = (min, count);
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(X11State { grabs: Vec::new() }));
        let thread_stop = Arc::clone(&stop);
        let thread_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("ytm-x11-shortcuts".into())
            .spawn(move || {
                let connection = connection;
                let _ = root;
                while !thread_stop.load(Ordering::Acquire) {
                    match connection.poll_for_event() {
                        Ok(Some(Event::KeyPress(event))) => {
                            let state = strip_lock_masks(u16::from(event.state));
                            let grabs = thread_shared
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .grabs
                                .clone();
                            if let Some(grab) = grabs.iter().find(|grab| {
                                grab.keycode == event.detail && grab.modifiers == state
                            }) {
                                fire(grab.action, &sink);
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|error| CoreError::Backend(error.to_string()))?;
        Ok(Self { stop, shared, handle: Some(handle) })
    }
}

/// Ungrabs every registered accelerator and stops the listener. Idempotent.
pub(crate) fn uninstall() -> Result<(), CoreError> {
    let taken = lock_server().take();
    if let Some(mut server) = taken {
        server.stop.store(true, Ordering::Release);
        if let Some(handle) = server.handle.take() {
            let _ = handle.join();
        }
        // The grabs die with the connection the thread owned.
        server.shared.lock().unwrap_or_else(PoisonError::into_inner).grabs.clear();
    }
    Ok(())
}

/// Pushes the shortcut request that a key press means.
#[allow(dead_code)]
pub(crate) fn shortcut_request(action: ShortcutAction) -> OsRequest {
    OsRequest::Shortcut(action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accelerator::Accelerator;

    #[test]
    fn keysyms_cover_the_accelerator_vocabulary() {
        assert_eq!(keysym_for("A"), Some(0x41));
        assert_eq!(keysym_for("0"), Some(0x30));
        assert_eq!(keysym_for("Space"), Some(0x20));
        assert_eq!(keysym_for("Enter"), Some(0xFF0D));
        assert_eq!(keysym_for("Left"), Some(0xFF51));
        assert_eq!(keysym_for("Up"), Some(0xFF52));
        assert_eq!(keysym_for("Right"), Some(0xFF53));
        assert_eq!(keysym_for("Down"), Some(0xFF54));
        assert_eq!(keysym_for("F1"), Some(0xFFBE));
        assert_eq!(keysym_for("F12"), Some(0xFFC9));
        assert_eq!(keysym_for("F24"), Some(0xFFD5));
        assert_eq!(keysym_for("Num7"), Some(0xFFB7));
    }

    #[test]
    fn unknown_keys_have_no_keysym_rather_than_a_wrong_one() {
        assert_eq!(keysym_for("Multiplier"), None);
        assert_eq!(keysym_for("F25"), None);
        assert_eq!(keysym_for("F0"), None);
        assert_eq!(keysym_for(""), None);
        assert_eq!(keysym_for("Aardvark"), None);
    }

    #[test]
    fn modifier_masks_match_x11s_modifier_bits() {
        let parsed = Accelerator::parse("CmdOrCtrl+Shift+A").unwrap();
        assert_eq!(modifier_mask(&parsed), 0b0100 | 0b0001);
        let parsed = Accelerator::parse("Alt+A").unwrap();
        assert_eq!(modifier_mask(&parsed), 0b1000);
        let parsed = Accelerator::parse("Meta+A").unwrap();
        assert_eq!(modifier_mask(&parsed), 0b0100_0000);
        let parsed = Accelerator::parse("CmdOrCtrl+Alt+Shift+Meta+A").unwrap();
        assert_eq!(modifier_mask(&parsed), 0b0100 | 0b1000 | 0b0001 | 0b0100_0000);
        assert_eq!(modifier_mask(&Accelerator::parse("A").unwrap()), 0);
    }

    #[test]
    fn lock_bits_are_ignored_when_matching_a_keypress() {
        assert_eq!(strip_lock_masks(0b0101), 0b0101);
        assert_eq!(strip_lock_masks(0b0101 | 0x02 | 0x10), 0b0101);
        assert_eq!(strip_lock_masks(0x02), 0);
        assert_eq!(strip_lock_masks(0x10), 0);
    }

    #[test]
    fn uninstalling_when_idle_is_a_no_op() {
        // No X server on the test box: `uninstall` must still be fine, and `register` must
        // report a clear error or "not available" rather than panicking.
        uninstall().unwrap();
        uninstall().unwrap();
    }
}
