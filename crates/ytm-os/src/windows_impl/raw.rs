//! The `unsafe` Win32 boundary.
//!
//! Everything above this module is safe Rust. Each function here calls one documented API
//! with pointers derived from values we own on the stack (or from an owned `Vec`/`String`),
//! and every block is annotated with the contract it relies on.
//!
//! Nothing here can be exercised on build-host: the module is compiled only for
//! `target_os = "windows"` and its behaviour has not been run (see `docs/DECISIONS.md`
//! D-018).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, LazyLock, Mutex};

use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NOTIFY_ICON_DATA_FLAGS, NOTIFYICONDATAW,
    SetCurrentProcessExplicitAppUserModelID, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos,
    GetMessageW, HICON, HMENU, IMAGE_ICON, LR_DEFAULTCOLOR, LR_DEFAULTSIZE, LR_LOADFROMFILE,
    LoadImageW, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    WINDOW_EX_STYLE, WM_CANCELMODE, WM_CLOSE, WM_DESTROY, WM_NCDESTROY, WM_NULL, WNDCLASSW,
    WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};
use ytm_core::CoreError;

/// Sets the process-wide explicit AppUserModelID used for taskbar grouping and toasts.
pub(crate) fn set_app_user_model_id(id: &str) -> bool {
    let id = wide(id);
    // SAFETY: `id` is a live, NUL-terminated wide string for the call.
    unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(id.as_ptr())).is_ok() }
}

/// Makes a wide, NUL-terminated copy of `text` for the `*W` APIs.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Copies `text` into a fixed-size NUL-terminated wide buffer, truncating if needed.
pub(crate) fn copy_tip(buffer: &mut [u16], text: &str) {
    if buffer.is_empty() {
        return;
    }
    buffer.fill(0);
    let source = text.encode_utf16().take(buffer.len() - 1);
    for (slot, code) in buffer.iter_mut().zip(source) {
        *slot = code;
    }
}

/// The PNG signature.
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
/// The ICO directory signature (`reserved = 0`, `type = 1`).
const ICO_SIGNATURE: [u8; 4] = [0, 0, 1, 0];

/// Loads an `.ico` or `.png` file as an `HICON`.
///
/// `LoadImageW` is the only API that understands an ICO *container*; `CreateIconFromResourceEx`
/// expects a single icon resource. The tray icon is `tray.ico`, while the taskbar buttons are
/// plain PNG files, so the format is detected from the content first and the extension second.
pub(crate) fn load_icon(path: &std::path::Path) -> Result<HICON, CoreError> {
    let bytes = std::fs::read(path)
        .map_err(|error| CoreError::InvalidArgument(format!("{}: {error}", path.display())))?;
    let is_png = bytes.starts_with(&PNG_SIGNATURE);
    let is_ico = bytes.starts_with(&ICO_SIGNATURE);
    let has_ico_extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ico"));
    if is_png {
        load_png_icon(&bytes, path)
    } else if is_ico || has_ico_extension {
        load_ico_file(path)
    } else {
        Err(CoreError::InvalidArgument(format!(
            "{}: unrecognised icon format (expected .ico or .png)",
            path.display()
        )))
    }
}

/// Loads an `.ico` container from disk with `LoadImageW`.
fn load_ico_file(path: &std::path::Path) -> Result<HICON, CoreError> {
    let path_text = path.to_string_lossy();
    let path_w = wide(&path_text);
    // SAFETY: `path_w` is a live, NUL-terminated wide string and `LR_LOADFROMFILE` makes the
    // API read only that path. The returned HANDLE is an HICON owned by this function until
    // handed to the caller (freed by `destroy_icon`).
    let handle = unsafe {
        LoadImageW(
            None,
            PCWSTR(path_w.as_ptr()),
            IMAGE_ICON,
            0,
            0,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        )
    }
    .map_err(|error| CoreError::InvalidArgument(format!("{}: {error}", path.display())))?;
    Ok(HICON(handle.0))
}

/// Loads a PNG icon, preferring the direct icon-resource call and falling back to wrapping
/// the PNG in an ICO container if the shell rejects the bare PNG bytes.
fn load_png_icon(bytes: &[u8], path: &std::path::Path) -> Result<HICON, CoreError> {
    // SAFETY: `bytes` is a live, fully initialised buffer that outlives the call; the function
    // only reads `bytes.len()` bytes from it and returns an HICON we own.
    let direct = unsafe {
        CreateIconFromResourceEx(
            bytes,
            true,
            0x0003_0000, // MAKELONG(3, 0): an icon resource, version 3
            0,
            0,
            LR_DEFAULTCOLOR,
        )
    };
    let direct_error = match direct {
        Ok(icon) => return Ok(icon),
        Err(error) => error,
    };
    let container = png_as_ico(bytes).map_err(|error| {
        CoreError::InvalidArgument(format!("{}: PNG icon: {direct_error}; {error}", path.display()))
    })?;
    static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = std::env::temp_dir().join(format!(
        "vyro-icon-{}-{}.ico",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&temp, &container)
        .map_err(|error| CoreError::InvalidArgument(format!("{}: {error}", path.display())))?;
    let loaded = load_ico_file(&temp);
    let _ = std::fs::remove_file(&temp);
    loaded.map_err(|error| {
        CoreError::InvalidArgument(format!(
            "{}: PNG icon: {direct_error}; ICO fallback: {error}",
            path.display()
        ))
    })
}

/// Wraps a PNG in a minimal single-entry ICO container so `LoadImageW` can read it.
fn png_as_ico(png: &[u8]) -> Result<Vec<u8>, CoreError> {
    if png.len() < 24 {
        return Err(CoreError::InvalidArgument("truncated PNG icon".into()));
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    let dimension = |value: u32| if value >= 256 { 0 } else { value as u8 };
    let mut ico = Vec::with_capacity(22 + png.len());
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    ico.extend_from_slice(&1u16.to_le_bytes()); // image count
    ico.push(dimension(width));
    ico.push(dimension(height));
    ico.push(0); // palette size
    ico.push(0); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // color planes
    ico.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes()); // offset of image data
    ico.extend_from_slice(png);
    Ok(ico)
}

/// Frees an `HICON` created by [`load_icon`] (`LoadImageW` and `CreateIconFromResourceEx`
/// handles are both released by `DestroyIcon`).
pub(crate) fn destroy_icon(icon: HICON) {
    // SAFETY: `icon` came from `load_icon` and is not used afterwards.
    unsafe {
        let _ = DestroyIcon(icon);
    }
}

/// Registers the hidden message-only window the tray, shortcuts and taskbar use.
pub(crate) fn create_message_window(title: &str, user_data: isize) -> Result<HWND, CoreError> {
    let class_name = wide("VYROOsLayer");
    let title = wide(title);
    let instance = match unsafe { GetModuleHandleW(PCWSTR::null()) } {
        Ok(module) => HINSTANCE(module.0),
        Err(_) => HINSTANCE::default(),
    };
    let wndclass = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: instance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: `wndclass` is fully initialised and its class name string is alive for the
    // whole call. An already-registered class is the expected case for a second window.
    let atom = unsafe { RegisterClassW(&wndclass) };
    if atom == 0 {
        let error = unsafe { GetLastError() };
        if error != ERROR_CLASS_ALREADY_EXISTS {
            return Err(CoreError::Backend(format!("RegisterClassW: error {}", error.0)));
        }
    }
    // SAFETY: the class is registered above; all string pointers are live `Vec<u16>`s.
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            Some(raw_const(user_data)),
        )
    }
    .map_err(|error| CoreError::Backend(format!("CreateWindowExW: {error}")))?;
    // SAFETY: `window` is a valid HWND we just created.
    unsafe {
        SetWindowLongPtrW(window, GWLP_USERDATA, user_data);
    }
    Ok(window)
}

fn raw_const(user_data: isize) -> *const c_void {
    // The pointer is never dereferenced: it is a tagged handle the API only stores.
    user_data as *const c_void
}

/// The single `WndProc` for the message-only window.
///
/// SAFETY-adjacent: it does nothing with `lparam`/`wparam` beyond re-posting the tray and
/// shortcut messages into the layer's own queue, which is what keeps this crate free of
/// callbacks into the front end.
unsafe extern "system" fn wnd_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CLOSE => {
            // SAFETY: destroying a window we own.
            let _ = unsafe { DestroyWindow(window) };
            LRESULT(0)
        }
        WM_NCDESTROY => {
            // SAFETY: `DefWindowProcW` is safe to call for any message on our own window.
            let result = unsafe { DefWindowProcW(window, message, wparam, lparam) };
            if let Ok(mut callbacks) = CALLBACKS.lock() {
                callbacks.remove(&(window.0 as isize));
            }
            result
        }
        WM_DESTROY => LRESULT(0),
        _ => {
            let callback = CALLBACKS
                .lock()
                .ok()
                .and_then(|callbacks| callbacks.get(&(window.0 as isize)).cloned());
            if let Some(callback) = callback {
                callback(window, message, wparam, lparam);
            }
            // SAFETY: `DefWindowProcW` is safe to call for any message on our own window.
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
    }
}

type MessageCallback = Arc<dyn Fn(HWND, u32, WPARAM, LPARAM) + Send + Sync>;

static CALLBACKS: LazyLock<Mutex<HashMap<isize, MessageCallback>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A hidden window plus the message loop thread that dispatches its messages.
pub(crate) struct MessageWindow {
    pub(crate) hwnd: HWND,
    pub(crate) thread_message: u32,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

// The pointers in `HWND` are not `Send`, but the handle is process-wide and only posted to.
unsafe impl Send for MessageWindow {}

impl MessageWindow {
    /// Creates the window and starts the message loop on its own thread.
    ///
    /// The callback runs from the window procedure, so it sees both posted messages
    /// (tray callbacks, `WM_HOTKEY`) and messages sent directly by the shell (the
    /// `TaskbarCreated` broadcast).
    pub(crate) fn open(
        title: &str,
        on_message: impl Fn(HWND, u32, WPARAM, LPARAM) + Send + Sync + 'static,
    ) -> Result<Self, CoreError> {
        // A user-defined message lets other threads ask the loop to stop.
        // SAFETY: a static, NUL-terminated class name.
        let stop_message = unsafe { RegisterWindowMessageW(w!("VYROOsLayerStop")) };
        // The window must be created on the thread that pumps it, so the loop thread owns
        // both. `open` waits for the handle.
        let (sender, receiver) = std::sync::mpsc::channel();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = std::sync::Arc::clone(&stop);
        let title = title.to_string();
        let callback: MessageCallback = Arc::new(on_message);
        let handle = std::thread::Builder::new()
            .name("ytm-win32-messages".into())
            .spawn(move || {
                let window = match create_message_window(&title, 0) {
                    Ok(window) => window,
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        return;
                    }
                };
                if let Ok(mut callbacks) = CALLBACKS.lock() {
                    callbacks.insert(window.0 as isize, callback);
                }
                let _ = sender.send(Ok(window.0 as isize));
                let mut message = MSG::default();
                // SAFETY: a standard Win32 message loop; `message` is a live stack value.
                unsafe {
                    loop {
                        let result = GetMessageW(&mut message, None, 0, 0);
                        if result.0 == 0 || result.0 == -1 {
                            break;
                        }
                        if message.message == stop_message
                            || thread_stop.load(std::sync::atomic::Ordering::Acquire)
                        {
                            break;
                        }
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                    // The window is owned by this thread, so it must be destroyed here
                    // rather than from `close` on another thread.
                    let _ = DestroyWindow(window);
                }
            })
            .map_err(|error| CoreError::Backend(error.to_string()))?;
        let hwnd = match receiver.recv() {
            Ok(Ok(raw)) => HWND(raw as *mut c_void),
            Ok(Err(error)) => return Err(error),
            Err(error) => return Err(CoreError::Backend(error.to_string())),
        };
        Ok(Self { hwnd, thread_message: stop_message, stop, handle: Some(handle) })
    }

    /// Stops the loop and joins its thread.
    pub(crate) fn close(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        // SAFETY: posting to a window we created; `WM_NULL` is a no-op that wakes the loop,
        // and `WM_CANCELMODE` dismisses an open tray context menu so `TrackPopupMenu`
        // returns and the thread can actually stop instead of blocking shutdown.
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(self.hwnd), self.thread_message, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        if let Ok(mut callbacks) = CALLBACKS.lock() {
            callbacks.remove(&(self.hwnd.0 as isize));
        }
    }
}

/// Builds the tray menu from the labels in [`crate::tray::context_menu`].
///
/// Returns the `HMENU` and the command id of each entry, so a `WM_COMMAND` can be mapped
/// back to a [`crate::tray::TrayAction`]. The id is 1-based and follows the order in the
/// model, separators included, so the mapping is the same on every platform.
pub(crate) fn build_menu(
    items: &[crate::tray::TrayMenuItem],
) -> Result<(HMENU, Vec<(u32, crate::tray::TrayAction)>), CoreError> {
    // SAFETY: creates an owned popup menu; every string passed below is a live `Vec<u16>`.
    let menu = unsafe { CreatePopupMenu() }
        .map_err(|error| CoreError::Backend(format!("CreatePopupMenu: {error}")))?;
    let mut actions = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let id = (index + 1) as u32;
        match item {
            crate::tray::TrayMenuItem::Separator => {
                // SAFETY: `menu` is the HMENU we just created.
                unsafe {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
            }
            crate::tray::TrayMenuItem::Heading(label) => {
                let label = wide(label);
                // SAFETY: as above; `label` outlives the call.
                unsafe {
                    let _ = AppendMenuW(
                        menu,
                        MF_STRING | MF_GRAYED,
                        id as usize,
                        PCWSTR(label.as_ptr()),
                    );
                }
            }
            crate::tray::TrayMenuItem::Action { label, action } => {
                let label = wide(label);
                // SAFETY: as above.
                unsafe {
                    let _ = AppendMenuW(menu, MF_STRING, id as usize, PCWSTR(label.as_ptr()));
                }
                actions.push((id, *action));
            }
        }
    }
    Ok((menu, actions))
}

/// Shows the menu at the cursor and returns the chosen action.
///
/// `TrackPopupMenu` is the one call that must run on the thread that owns the window.
pub(crate) fn track_menu(
    window: HWND,
    menu: HMENU,
    actions: &[(u32, crate::tray::TrayAction)],
) -> Option<crate::tray::TrayAction> {
    // SAFETY: `window` is our message window (and this runs on its owning thread) and `menu`
    // an HMENU we built. `TPM_RETURNCMD` makes the return value the chosen command id instead
    // of a BOOL, and `TPM_NONOTIFY` suppresses a redundant WM_COMMAND. The call blocks until
    // the user picks or dismisses, which is why the tray lives on its own thread.
    let chosen = unsafe {
        let _ = SetForegroundWindow(window);
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let chosen = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            point.x,
            point.y,
            Some(0),
            window,
            None,
        );
        // Standard tray quirk: dismiss the menu properly and return focus to the caller.
        let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
        chosen
    };
    let chosen = chosen.0 as u32;
    if chosen == 0 {
        return None;
    }
    actions.iter().find(|(id, _)| *id == chosen).map(|(_, action)| *action)
}

/// Destroys a menu built by [`build_menu`].
pub(crate) fn destroy_menu(menu: HMENU) {
    // SAFETY: `menu` came from `CreatePopupMenu` and is not used afterwards.
    unsafe {
        let _ = DestroyMenu(menu);
    }
}

/// Adds or updates the notification-area icon.
pub(crate) fn notify_icon(
    message: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE,
    data: &NOTIFYICONDATAW,
) -> bool {
    // SAFETY: `data` is a live, fully initialised `NOTIFYICONDATAW` whose `cbSize` the
    // caller set; the API only reads it.
    unsafe { Shell_NotifyIconW(message, data).as_bool() }
}

/// The icon flags used by the tray: icon, callback message and tooltip.
pub(crate) const fn icon_flags() -> NOTIFY_ICON_DATA_FLAGS {
    NOTIFY_ICON_DATA_FLAGS(NIF_ICON.0 | NIF_MESSAGE.0 | NIF_TIP.0)
}

/// Re-exported so the tray module can name the shell's messages without importing `windows`.
pub(crate) mod shell {
    pub(crate) use windows::Win32::UI::Shell::{NIM_ADD, NIM_DELETE, NIM_MODIFY};
}

/// Registers a shell broadcast message (for example `TaskbarCreated`).
pub(crate) fn register_window_message(name: &str) -> u32 {
    let name = wide(name);
    // SAFETY: `name` is a live, NUL-terminated wide string.
    unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) }
}

/// Registered message the installer helper posts to ask the app to quit cleanly.
///
/// Posting this to our hidden tray/shortcut windows bypasses close-to-tray and the
/// player-visible close path, so a hidden app or an active player still shuts down
/// through the normal save-and-exit path instead of ignoring `WM_CLOSE`.
pub(crate) fn installer_quit_message() -> u32 {
    register_window_message("VYROInstallerQuit")
}

/// The first id used for tray command ids, chosen below `WM_APP` by 1 so a click and a
/// command never collide.
pub(crate) const TRAY_MESSAGE: u32 = 0x8001; // WM_APP + 1

/// Reads the low word of `lParam`, where `NOTIFYICONDATA` callbacks carry the mouse message.
pub(crate) fn lparam_low(lparam: LPARAM) -> u32 {
    (lparam.0 as usize & 0xffff) as u32
}

#[allow(dead_code)]
const _: () = {
    let _ = (WM_CLOSE, TRAY_MESSAGE);
};

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONUP, WM_RBUTTONUP};

    #[test]
    fn tray_events_are_read_from_the_low_word_of_lparam() {
        assert_eq!(lparam_low(LPARAM(WM_LBUTTONUP as isize)), WM_LBUTTONUP);
        assert_eq!(lparam_low(LPARAM((WM_RBUTTONUP as isize) | 0x1234_0000)), WM_RBUTTONUP);
    }

    #[test]
    fn tooltip_copy_is_always_nul_terminated() {
        let mut buffer = [0xffffu16; 8];
        copy_tip(&mut buffer, "hello");
        assert_eq!(
            &buffer[..6],
            &[b'h' as u16, b'e' as u16, b'l' as u16, b'l' as u16, b'o' as u16, 0]
        );
        assert!(buffer[6..].iter().all(|code| *code == 0));
        copy_tip(&mut buffer, "a tooltip longer than the buffer");
        assert_eq!(buffer[7], 0);
    }

    #[test]
    fn png_wrapping_builds_a_single_entry_ico_container() {
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(&PNG_SIGNATURE);
        png[16..20].copy_from_slice(&32u32.to_be_bytes());
        png[20..24].copy_from_slice(&32u32.to_be_bytes());
        let ico = png_as_ico(&png).unwrap();
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(ico[6], 32);
        assert_eq!(ico[7], 32);
        assert_eq!(&ico[22..], &png[..]);
    }
}
