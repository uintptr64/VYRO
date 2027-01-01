//! Windows session-end and power-event hooks (WM_QUERYENDSESSION / WM_ENDSESSION /
//! WM_POWERBROADCAST).
//!
//! The hook is a window subclass on the main window. It queues [`OsRequest`]s for the UI
//! lifecycle and, on `WM_ENDSESSION` with wParam TRUE, runs the registered save callback
//! synchronously before returning, bounded by a short budget. Microsoft Learn
//! `WM_QUERYENDSESSION` says to return TRUE/FALSE immediately and defer cleanup to
//! `WM_ENDSESSION`; `WM_ENDSESSION` says applications should save their data. The bound
//! stays well below the five-second point where Windows reports blocking applications.
//! No dialog can appear from this path.

use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use ytm_core::CoreError;

use crate::windows_impl::window_handle;
use crate::{NativeWindow, OsRequest, RequestSink};

// Numeric constants so the module does not depend on a particular windows-crate
// re-export set; the values are stable Win32 ABI constants.
const WM_QUERYENDSESSION: u32 = 0x0011;
const WM_ENDSESSION: u32 = 0x0016;
const WM_POWERBROADCAST: u32 = 0x0218;
const WM_NCDESTROY: u32 = 0x0082;
const PBT_APMSUSPEND: usize = 4;
const PBT_APMRESUMECRITICAL: usize = 6;
const PBT_APMRESUMESUSPEND: usize = 7;
const PBT_APMRESUMEAUTOMATIC: usize = 0x12;

/// A unique subclass id so this subclass cannot collide with the taskbar one ('YTMS').
const SESSION_SUBCLASS_ID: usize = 0x5954_4d53;

/// Shared state between the safe side and the window subclass procedure.
///
/// The HWND is stored as its raw `isize` value so the mutex stays `Send`; it is converted
/// back to `HWND` only for the documented Win32 subclass calls.
/// Budget for the synchronous session save in `WM_ENDSESSION` (Windows warns after 5 s).
const SESSION_SAVE_BUDGET: std::time::Duration = std::time::Duration::from_millis(2500);

type SaveHook = Arc<dyn Fn() + Send + Sync + 'static>;

struct SessionHook {
    hwnd: Option<isize>,
    sink: Option<RequestSink>,
    save: Option<SaveHook>,
}

static SESSION: Mutex<SessionHook> = Mutex::new(SessionHook { hwnd: None, sink: None, save: None });

fn lock() -> std::sync::MutexGuard<'static, SessionHook> {
    SESSION.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registers the synchronous save callback used by `WM_ENDSESSION`.
pub(crate) fn set_save_hook(hook: SaveHook) {
    lock().save = Some(hook);
}

/// Runs the registered save callback on a helper thread and waits at most the budget.
pub(crate) fn save_bounded(budget: std::time::Duration) {
    let hook = { lock().save.clone() };
    if let Some(hook) = hook {
        crate::run_bounded_session_save(move || hook(), budget);
    }
}

fn push_request(request: OsRequest) {
    let sink = { lock().sink.clone() };
    if let Some(sink) = sink {
        sink.push(request);
    }
}

/// Subclasses the main window for shutdown/power notifications.
///
/// Idempotent for the same window; when the window handle changed it removes the old
/// subclass first. The subclass forwards every message it does not own.
pub(crate) fn install(window: NativeWindow, sink: &RequestSink) -> Result<(), CoreError> {
    let hwnd = window_handle(Some(window))?;
    let raw_hwnd = hwnd.0 as isize;
    let mut guard = lock();
    if let Some(previous) = guard.hwnd {
        guard.sink = Some(sink.clone());
        if previous == raw_hwnd {
            return Ok(());
        }
        let previous_hwnd = HWND(previous as *mut core::ffi::c_void);
        // SAFETY: `previous_hwnd` was the live window we subclassed; if it has already
        // been destroyed the call simply fails and the kernel drops the dead subclass.
        unsafe {
            let _ = RemoveWindowSubclass(
                previous_hwnd,
                Some(session_subclass_proc),
                SESSION_SUBCLASS_ID,
            );
        }
        guard.hwnd = None;
    }
    // SAFETY: `hwnd` is the front end's main window; the subclass id is unique to this
    // module and the callback only forwards messages it does not handle.
    let subclassed =
        unsafe { SetWindowSubclass(hwnd, Some(session_subclass_proc), SESSION_SUBCLASS_ID, 0) };
    if !subclassed.as_bool() {
        return Err(CoreError::Backend("SetWindowSubclass for session/power notifications".into()));
    }
    guard.hwnd = Some(raw_hwnd);
    guard.sink = Some(sink.clone());
    Ok(())
}

/// Removes the session subclass. Idempotent.
pub(crate) fn uninstall() {
    let previous = {
        let mut guard = lock();
        guard.sink = None;
        guard.hwnd.take()
    };
    if let Some(raw_hwnd) = previous {
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        // SAFETY: `hwnd` is the window we previously subclassed; if it is gone the call
        // is a harmless no-op.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(session_subclass_proc), SESSION_SUBCLASS_ID);
        }
    }
}

/// The window subclass procedure: never blocks, never shows a dialog, always forwards
/// unrelated messages.
unsafe extern "system" fn session_subclass_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uidsubclass: usize,
    _dwrefdata: usize,
) -> LRESULT {
    match message {
        WM_QUERYENDSESSION => {
            // Microsoft recommends returning immediately and deferring cleanup to
            // WM_ENDSESSION; the queued request only suppresses dialogs/updates state.
            push_request(OsRequest::SessionEnding);
            return LRESULT(1);
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                // Save state, settings and logger synchronously but strictly bounded so
                // the data is not lost if the queued request is never pumped.
                save_bounded(SESSION_SAVE_BUDGET);
                push_request(OsRequest::SessionEnd);
            } else {
                // wParam FALSE means the shutdown was cancelled; let the app clear its
                // terminating state so normal dialogs and shutdown work again.
                push_request(OsRequest::SessionEndingCancelled);
            }
            return LRESULT(0);
        }
        WM_POWERBROADCAST => match wparam.0 {
            PBT_APMSUSPEND => {
                push_request(OsRequest::SystemSuspend);
                return LRESULT(1);
            }
            PBT_APMRESUMECRITICAL | PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC => {
                push_request(OsRequest::SystemResume);
                return LRESULT(1);
            }
            _ => {}
        },
        WM_NCDESTROY => {
            let raw_hwnd = hwnd.0 as isize;
            {
                let mut guard = lock();
                if guard.hwnd == Some(raw_hwnd) {
                    guard.hwnd = None;
                    guard.sink = None;
                }
            }
            // SAFETY: removing our own subclass while the window is being destroyed; the
            // message is then forwarded to the original window procedure below.
            unsafe {
                let _ =
                    RemoveWindowSubclass(hwnd, Some(session_subclass_proc), SESSION_SUBCLASS_ID);
            }
        }
        _ => {}
    }
    // SAFETY: forwards to the next subclass or the window's original procedure, as every
    // SetWindowSubclass callback must.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}
