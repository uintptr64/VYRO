//! Windows taskbar thumbnail buttons and progress bar (spec §21, F325, F326).
//!
//! `ITaskbarList3::ThumbBarAddButtons` and `SetProgressValue`, which is what Electron's
//! `setThumbarButtons`/`setProgressBar` wrap. The button model (tooltips, icon files, the
//! `disabled` flag, the play/pause icon switch) is decided in [`crate::taskbar`] and only
//! handed to the shell here.
//!
//! No shell call is made on the window thread: Explorer answering slowly, or not at all,
//! must not freeze the window. The window subclass only records events (and handles
//! clicks); one `ytm-taskbar` thread, with its own single-threaded apartment and message
//! pump, owns the `ITaskbarList3` object and follows [`crate::taskbar_worker`]. Nothing is
//! called before `TaskbarButtonCreated`, so the window must be attached before it is
//! first shown.

use std::ffi::c_void;
use std::path::Path;
use std::sync::{Mutex, Once, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WAIT_FAILED, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows::Win32::UI::Shell::{
    DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, TBPF_ERROR,
    TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, THB_FLAGS, THB_ICON, THB_TOOLTIP, THBF_DISABLED,
    THBF_ENABLED, THBF_HIDDEN, THBN_CLICKED, THUMBBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, HICON, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    RegisterWindowMessageW, TranslateMessage, WM_COMMAND,
};
use windows::core::{GUID, PCWSTR};
use ytm_core::CoreError;

use crate::NativeWindow;
use crate::media::MediaControl;
use crate::taskbar::{ProgressState, TaskbarProgress, ThumbarButton};
use crate::taskbar_worker::{Mailbox, Shell};
use crate::windows_impl::raw;
use crate::windows_impl::window_handle;
use crate::{OsRequest, RequestSink};

static MAILBOX: Mailbox = Mailbox::new();

/// State shared with the window subclass that handles thumbnail-button clicks.
struct ClickState {
    sink: Option<RequestSink>,
    commands: Vec<ytm_core::Command>,
}

static CLICK: Mutex<ClickState> = Mutex::new(ClickState { sink: None, commands: Vec::new() });

fn click_lock() -> std::sync::MutexGuard<'static, ClickState> {
    CLICK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registers the request sink used by thumbnail-button clicks.
pub(crate) fn set_sink(sink: &RequestSink) {
    let mut state = click_lock();
    state.sink = Some(sink.clone());
}

const THUMBBAR_SUBCLASS_ID: usize = 0x5954_4d42; // 'YTMB'
const THUMBBAR_FIRST_ID: u32 = 1;
const THUMBBAR_LAST_ID: u32 = 3;
const WM_NCDESTROY: u32 = 0x0082;

static BUTTON_CREATED_MESSAGE: OnceLock<u32> = OnceLock::new();
static TASKBAR_CREATED_MESSAGE: OnceLock<u32> = OnceLock::new();

fn register_message(cell: &OnceLock<u32>, name: &str) -> u32 {
    *cell.get_or_init(|| {
        let name = raw::wide(name);
        // SAFETY: `name` is a live NUL-terminated wide string.
        unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) }
    })
}

fn button_created_message() -> u32 {
    register_message(&BUTTON_CREATED_MESSAGE, "TaskbarButtonCreated")
}
fn taskbar_created_message() -> u32 {
    register_message(&TASKBAR_CREATED_MESSAGE, "TaskbarCreated")
}
const WM_DISPLAYCHANGE: u32 = 0x007E;
const WM_DPICHANGED: u32 = 0x02E0;
const WM_THEMECHANGED: u32 = 0x031A;

/// Subclasses the main window to catch `TaskbarButtonCreated`, Explorer restarts, DPI and
/// theme changes and `WM_COMMAND` from the thumbnail buttons, forwarding every other
/// message to the original window procedure. It never calls the shell.
unsafe extern "system" fn taskbar_subclass_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uidsubclass: usize,
    _dwrefdata: usize,
) -> LRESULT {
    let id = hwnd.0 as isize;
    // Explorer (re)started: no call until the new TaskbarButtonCreated.
    let lost = message == taskbar_created_message();
    if lost || message == button_created_message() {
        MAILBOX.change(|wanted| {
            if wanted.hwnd != id {
                return false;
            }
            wanted.ready = !lost;
            wanted.button += 1;
            true
        });
    }
    if matches!(message, WM_DPICHANGED | WM_THEMECHANGED | WM_DISPLAYCHANGE) {
        MAILBOX.change(|wanted| {
            wanted.icons += 1;
            true
        });
    }
    if message == WM_COMMAND {
        let id = (wparam.0 as u32) & 0xffff;
        let notification = ((wparam.0 as u32) >> 16) & 0xffff;
        if notification == THBN_CLICKED && (THUMBBAR_FIRST_ID..=THUMBBAR_LAST_ID).contains(&id) {
            let request = {
                let state = click_lock();
                state.commands.get((id - 1) as usize).and_then(|command| {
                    let control =
                        MediaControl::from_command(command).unwrap_or(MediaControl::PlayPause);
                    state.sink.clone().map(|sink| (sink, control))
                })
            };
            if let Some((sink, control)) = request {
                let _watch = crate::ui_watch("taskbar click");
                sink.push(OsRequest::Media(control));
                return LRESULT(0);
            }
        }
    }
    if message == WM_NCDESTROY {
        MAILBOX.change(|wanted| {
            if wanted.hwnd != id {
                return false;
            }
            wanted.hwnd = 0;
            wanted.ready = false;
            true
        });
        // SAFETY: removing our own subclass as the window is being destroyed; the message
        // is then forwarded to the original procedure below.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(taskbar_subclass_proc), THUMBBAR_SUBCLASS_ID);
        }
    }
    // SAFETY: forwards to the next subclass / the window's original procedure.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

/// Builds the `THUMBBUTTON` array for the shell.
///
/// The command id is 1-based and follows the button order, so a click maps back to a
/// [`ytm_core::Command`] without a second table.
pub(crate) fn thumb_buttons(buttons: &[ThumbarButton], icons: &[HICON]) -> Vec<THUMBBUTTON> {
    buttons
        .iter()
        .enumerate()
        .map(|(index, button)| {
            let mut thumb = THUMBBUTTON {
                iId: (index + 1) as u32,
                dwMask: THB_FLAGS | THB_ICON | THB_TOOLTIP,
                dwFlags: if button.disabled { THBF_DISABLED } else { THBF_ENABLED },
                hIcon: icons.get(index).copied().unwrap_or_default(),
                ..Default::default()
            };
            raw::copy_tip(&mut thumb.szTip, button.tooltip);
            thumb
        })
        .collect()
}

/// The real shell. Lives on the `ytm-taskbar` thread only.
#[derive(Default)]
struct ShellList {
    list: Option<ITaskbarList3>,
}

impl ShellList {
    fn list(&mut self) -> Result<ITaskbarList3, String> {
        if let Some(list) = &self.list {
            return Ok(list.clone());
        }
        let list = new_list()?;
        self.list = Some(list.clone());
        Ok(list)
    }
}

impl Shell for ShellList {
    type Icon = HICON;

    fn load_icon(&mut self, path: &Path) -> Result<HICON, String> {
        raw::load_icon(path).map_err(|error| error.to_string())
    }

    fn destroy_icon(&mut self, icon: HICON) {
        raw::destroy_icon(icon);
    }

    fn buttons(
        &mut self,
        hwnd: isize,
        add: bool,
        hidden: bool,
        buttons: &[ThumbarButton],
        icons: &[HICON],
    ) -> Result<(), String> {
        let list = self.list()?;
        let hwnd = HWND(hwnd as *mut c_void);
        let mut thumbs = thumb_buttons(buttons, icons);
        if hidden {
            for thumb in &mut thumbs {
                thumb.dwFlags.0 |= THBF_HIDDEN.0;
            }
        }
        // SAFETY: a live shell object of this thread; the shell rejects a dead window.
        let result = unsafe {
            if add {
                // A second add for the same button fails; updating then works.
                list.ThumbBarAddButtons(hwnd, &thumbs)
                    .or_else(|_| list.ThumbBarUpdateButtons(hwnd, &thumbs))
            } else {
                list.ThumbBarUpdateButtons(hwnd, &thumbs)
            }
        };
        result.map_err(|error| format!("thumbnail buttons: {error}"))
    }

    fn progress(&mut self, hwnd: isize, progress: &TaskbarProgress) -> Result<(), String> {
        let list = self.list()?;
        apply_progress_with(&list, HWND(hwnd as *mut c_void), progress)
    }

    fn release(&mut self) {
        self.list = None;
    }
}

/// Starts the shell thread once.
fn start_worker() -> Result<(), CoreError> {
    static START: Once = Once::new();
    let mut failed = None;
    START.call_once(|| {
        // SAFETY: an unnamed auto-reset event; it lives as long as the process.
        let event = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
            Ok(event) => event.0 as isize,
            Err(error) => {
                failed = Some(format!("taskbar event: {error}"));
                return;
            }
        };
        MAILBOX.set_waker(move || {
            // SAFETY: the event is never closed.
            let _ = unsafe { SetEvent(HANDLE(event as *mut c_void)) };
        });
        // Never joined: exit must not wait for the shell.
        let spawned = std::thread::Builder::new().name("ytm-taskbar".into()).spawn(move || {
            // SAFETY: the first COM call of this thread, which keeps it until it ends.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            crate::taskbar_worker::run(&MAILBOX, ShellList::default(), |retry| {
                pump_wait(HANDLE(event as *mut c_void), retry);
                true
            });
        });
        if let Err(error) = spawned {
            failed = Some(format!("taskbar thread: {error}"));
        }
    });
    failed.map_or(Ok(()), |error| Err(CoreError::Backend(error)))
}

/// Waits for the event, a message or the time, then dispatches what is queued.
fn pump_wait(event: HANDLE, retry: Option<Duration>) {
    let millis =
        retry.map_or(INFINITE, |time| u32::try_from(time.as_millis() + 1).unwrap_or(INFINITE));
    // SAFETY: `event` is a live handle; `message` is a live stack value.
    unsafe {
        if MsgWaitForMultipleObjects(Some(&[event]), false, millis, QS_ALLINPUT) == WAIT_FAILED {
            std::thread::sleep(Duration::from_secs(1));
        }
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Creates the initialised taskbar list, on the shell thread.
fn new_list() -> Result<ITaskbarList3, String> {
    // SAFETY: plain in-process COM activation on an initialised apartment.
    let list: ITaskbarList3 = unsafe {
        CoCreateInstance(
            &GUID::from_u128(0x56FD_F344_FD6D_11D0_958A_0060_97C9_A090),
            None::<&windows::core::IUnknown>,
            CLSCTX_ALL,
        )
    }
    .map_err(|error| format!("TaskbarList activation: {error}"))?;
    // SAFETY: initialising the shell list object; it takes no pointers.
    unsafe {
        list.HrInit().map_err(|error| format!("TaskbarList HrInit: {error}"))?;
    }
    Ok(list)
}

fn apply_progress_with(
    list: &ITaskbarList3,
    hwnd: HWND,
    progress: &TaskbarProgress,
) -> Result<(), String> {
    // SAFETY: the list is a live object of this thread.
    unsafe {
        match progress {
            TaskbarProgress::Bar { fraction, state } => {
                let value = (fraction.clamp(0.0, 1.0) * 1000.0).round() as u64;
                list.SetProgressState(hwnd, progress_flags(*state))
                    .map_err(|error| format!("SetProgressState: {error}"))?;
                list.SetProgressValue(hwnd, value, 1000)
                    .map_err(|error| format!("SetProgressValue: {error}"))?;
            }
            TaskbarProgress::None | TaskbarProgress::Unsupported => {
                list.SetProgressState(hwnd, TBPF_NOPROGRESS)
                    .map_err(|error| format!("SetProgressState: {error}"))?;
            }
        }
    }
    Ok(())
}

/// Attaches the taskbar subclass to a newly available main window. Only the window's own
/// thread can do this; call it before the window is first shown.
pub(crate) fn attach_window(window: Option<NativeWindow>) -> Result<(), CoreError> {
    let Some(window) = window else { return Ok(()) };
    if crate::switches::get().no_taskbar {
        return Ok(());
    }
    let hwnd = window_handle(Some(window))?;
    let id = hwnd.0 as isize;
    let old = MAILBOX.snapshot().hwnd;
    if old == id {
        return Ok(());
    }
    // Registered before the window can receive them.
    button_created_message();
    taskbar_created_message();
    start_worker()?;
    // SAFETY: `hwnd` is the front end's window; the subclass id is unique to this module.
    let subclassed =
        unsafe { SetWindowSubclass(hwnd, Some(taskbar_subclass_proc), THUMBBAR_SUBCLASS_ID, 0) };
    if !subclassed.as_bool() {
        return Err(CoreError::Backend("SetWindowSubclass for taskbar thumbnail buttons".into()));
    }
    if old != 0 {
        // SAFETY: removes only our own subclass; fails harmlessly on a dead window.
        unsafe {
            let _ = RemoveWindowSubclass(
                HWND(old as *mut c_void),
                Some(taskbar_subclass_proc),
                THUMBBAR_SUBCLASS_ID,
            );
        }
    }
    MAILBOX.change(|wanted| {
        wanted.hwnd = id;
        wanted.ready = false;
        true
    });
    Ok(())
}

/// Applies to an explicit window and icon directory, used by [`crate::OsLayer`]. Returns
/// without waiting for the shell.
pub(crate) fn update_for_window(
    window: Option<NativeWindow>,
    buttons: &[ThumbarButton],
    progress: &TaskbarProgress,
    icons_dir: &Path,
) -> Result<(), CoreError> {
    let Some(window) = window else { return Ok(()) };
    let id = window_handle(Some(window))?.0 as isize;
    if MAILBOX.snapshot().hwnd != id {
        attach_window(Some(window))?;
    }
    click_lock().commands = buttons.iter().map(|button| button.command.clone()).collect();
    MAILBOX.change(|wanted| {
        // The bar moves in whole percents; anything finer is not seen.
        if wanted.enabled
            && wanted.buttons == buttons
            && wanted.icons_dir.as_deref() == Some(icons_dir)
            && crate::taskbar::same_on_screen(&wanted.progress, progress)
        {
            return false;
        }
        wanted.enabled = true;
        wanted.buttons = buttons.to_vec();
        wanted.progress = *progress;
        wanted.icons_dir = Some(icons_dir.to_path_buf());
        true
    });
    Ok(())
}

/// Sends the cached buttons/progress again after the window is shown (spec §4.1 quirk).
pub(crate) fn reapply_for_window(
    window: Option<NativeWindow>,
    icons_dir: &Path,
) -> Result<(), CoreError> {
    let wanted = MAILBOX.snapshot();
    if !wanted.enabled || wanted.buttons.is_empty() {
        return Ok(());
    }
    MAILBOX.change(|wanted| {
        wanted.refresh += 1;
        true
    });
    update_for_window(window, &wanted.buttons, &wanted.progress, icons_dir)
}

/// The `TBPF_*` flag for a progress style.
fn progress_flags(state: ProgressState) -> windows::Win32::UI::Shell::TBPFLAG {
    match state {
        ProgressState::Normal => TBPF_NORMAL,
        ProgressState::Paused => TBPF_PAUSED,
        ProgressState::Error => TBPF_ERROR,
    }
}

/// The tint the shell draws, for the tests (the original used `normal`/`paused`).
#[cfg(test)]
pub(crate) fn flag_value(state: ProgressState) -> u32 {
    progress_flags(state).0 as u32
}

/// Which command a click id means.
#[cfg(test)]
pub(crate) fn command_for_id(buttons: &[ThumbarButton], id: u32) -> Option<ytm_core::Command> {
    buttons.get((id as usize).checked_sub(1)?).map(|button| button.command.clone())
}

/// Turns a thumbnail-button click into a request.
#[cfg(test)]
pub(crate) fn click_request(buttons: &[ThumbarButton], id: u32) -> Option<OsRequest> {
    command_for_id(buttons, id).map(|command| {
        OsRequest::Media(
            crate::media::MediaControl::from_command(&command)
                .unwrap_or(crate::media::MediaControl::PlayPause),
        )
    })
}

/// Removes the progress bar and hides the buttons. Idempotent, and never waits: the shell
/// thread does the work. The subclass stays, so that enabling again still works.
pub(crate) fn uninstall() -> Result<(), CoreError> {
    click_lock().commands.clear();
    MAILBOX.change(|wanted| std::mem::replace(&mut wanted.enabled, false));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskbar;
    use ytm_core::{PlayerState, Track, VideoState};

    fn state() -> PlayerState {
        let mut track = Track::placeholder("vid1");
        track.title = "Song".into();
        track.duration_seconds = 100;
        track.metadata_filled = true;
        PlayerState {
            track_state: VideoState::Playing,
            video_progress: 25.0,
            track: Some(track),
            ..PlayerState::default()
        }
    }

    #[test]
    fn the_three_buttons_reach_the_shell_with_the_originals_tooltips() {
        let buttons = taskbar::buttons(&state(), Path::new("C:\\icons"));
        let icons = [HICON::default(), HICON::default(), HICON::default()];
        let thumbs = thumb_buttons(&buttons, &icons);
        assert_eq!(thumbs.len(), 3);
        assert_eq!(thumbs[0].iId, 1);
        assert_eq!(thumbs[1].iId, 2);
        assert_eq!(thumbs[2].iId, 3);
        assert_eq!(wide_to_string(&thumbs[0].szTip), "Previous");
        assert_eq!(wide_to_string(&thumbs[1].szTip), "Play/Pause");
        assert_eq!(wide_to_string(&thumbs[2].szTip), "Next");
    }

    #[test]
    fn buttons_are_disabled_without_a_track() {
        let buttons = taskbar::buttons(&PlayerState::default(), Path::new("C:\\icons"));
        let icons = [HICON::default(), HICON::default(), HICON::default()];
        let thumbs = thumb_buttons(&buttons, &icons);
        assert!(thumbs.iter().all(|thumb| thumb.dwFlags.0 & THBF_DISABLED.0 != 0));
        // `dwMask` must mark the flags field valid or the shell ignores disabled state.
        assert!(thumbs.iter().all(|thumb| thumb.dwMask.0 & THB_FLAGS.0 != 0));
    }

    #[test]
    fn progress_flags_are_the_shell_constants() {
        assert_eq!(flag_value(ProgressState::Normal), 0x2);
        assert_eq!(flag_value(ProgressState::Paused), 0x8);
        assert_eq!(flag_value(ProgressState::Error), 0x4);
    }

    #[test]
    fn a_click_id_maps_back_to_its_command() {
        let buttons = taskbar::buttons(&state(), Path::new("C:\\icons"));
        assert_eq!(command_for_id(&buttons, 1), Some(ytm_core::Command::Previous));
        assert_eq!(command_for_id(&buttons, 2), Some(ytm_core::Command::PlayPause));
        assert_eq!(command_for_id(&buttons, 3), Some(ytm_core::Command::Next));
        assert_eq!(command_for_id(&buttons, 0), None);
        assert_eq!(command_for_id(&buttons, 4), None);
        assert_eq!(
            click_request(&buttons, 2),
            Some(OsRequest::Media(crate::media::MediaControl::PlayPause))
        );
    }

    fn wide_to_string(buffer: &[u16]) -> String {
        let end = buffer.iter().position(|code| *code == 0).unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..end])
    }
}
