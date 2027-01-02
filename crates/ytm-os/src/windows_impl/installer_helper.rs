//! Windows installer helper commands: per-user Start-menu shortcut with an
//! AppUserModelID and safe detection/closing of our own running app before
//! install/upgrade/uninstall.
//!
//! Kept in this single file so the rest of `ytm-os` is untouched; the CLI entry
//! points are `--ytm-installer-*` in `ytm-app`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use ytm_core::CoreError;

#[cfg(target_os = "windows")]
const APP_NAME: &str = "Vyro";
#[cfg(target_os = "windows")]
const APP_USER_MODEL_ID: &str = ytm_core::identity::WINDOWS_AUMID;

/// Normalises a Windows path for comparison: forward slashes, the `\\?\` prefix
/// canonicalisation adds, trailing separators and case are all insignificant.
#[cfg(any(target_os = "windows", test))]
fn normalize_windows_path(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        text = format!("\\\\{rest}");
    } else if let Some(rest) = text.strip_prefix("\\\\?\\") {
        text = rest.to_string();
    }
    while text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    text.to_lowercase()
}

#[cfg(test)]
fn paths_match(left: &Path, right: &Path) -> bool {
    normalize_windows_path(left) == normalize_windows_path(right)
}

/// The per-user Start-menu shortcut path carrying the app identity.
pub fn shortcut_path() -> Result<PathBuf, CoreError> {
    #[cfg(target_os = "windows")]
    {
        win::start_menu_shortcut_path()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(CoreError::Unsupported("Windows Start-menu shortcut".into()))
    }
}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use crate::windows_shared::{Borrowing, step_error};
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::time::Instant;
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
    use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0_0};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize, IPersistFile,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
        WM_CLOSE,
    };
    use windows::core::BOOL;
    use windows::core::{GUID, Interface, PCWSTR, PWSTR};

    const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
    const PKEY_APP_USER_MODEL_ID: PROPERTYKEY =
        PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 5 };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_os(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn refresh_shortcut_names() {
        let folder = |id: &GUID| {
            // SAFETY: a known folder id; the returned string is copied and freed once.
            unsafe {
                let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
                let path = raw.to_string().ok();
                CoTaskMemFree(Some(raw.0 as *const core::ffi::c_void));
                path.map(PathBuf::from)
            }
        };
        if let (Some(programs), Some(desktop)) =
            (folder(&FOLDERID_Programs), folder(&FOLDERID_Desktop))
        {
            crate::recase::recase_shortcuts(&programs, &desktop, APP_NAME);
        }
    }

    pub fn start_menu_shortcut_path() -> Result<PathBuf, CoreError> {
        // The Known Folder API follows a redirected Start Menu; APPDATA alone does not.
        let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None) }
            .map_err(|error| CoreError::Backend(format!("SHGetKnownFolderPath: {error}")))?;
        if raw.0.is_null() {
            return Err(CoreError::Backend("Start-menu path is empty".into()));
        }
        // SAFETY: SHGetKnownFolderPath returns a NUL-terminated string allocated with
        // CoTaskMem; copy its UTF-16 code units before freeing it.
        let path = unsafe {
            let mut len = 0usize;
            while *raw.0.add(len) != 0 {
                len += 1;
            }
            OsString::from_wide(std::slice::from_raw_parts(raw.0, len))
        };
        // SAFETY: `raw` was allocated by SHGetKnownFolderPath and is freed once here.
        unsafe { CoTaskMemFree(Some(raw.0 as *const core::ffi::c_void)) };
        Ok(PathBuf::from(path).join(APP_NAME).join(format!("{APP_NAME}.lnk")))
    }

    pub fn install_shortcut() -> Result<PathBuf, CoreError> {
        // A thread of its own, so the caller's COM apartment (the UI thread for
        // Settings -> About) cannot make CoInitializeEx fail or be disturbed.
        // Not joined: the caller may be the UI thread, so the wait is bounded.
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("ytm-start-menu-shortcut".into())
            .spawn(move || {
                let _ = sender.send(write_shortcut());
            })
            .map_err(|error| CoreError::Backend(format!("shortcut thread: {error}")))?;
        let limit = std::time::Duration::from_secs(3);
        receiver.recv_timeout(limit).map_err(|error| match error {
            std::sync::mpsc::RecvTimeoutError::Timeout => CoreError::Timeout(limit),
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                CoreError::Backend("the shortcut thread panicked".into())
            }
        })?
    }

    /// Labels a failed call with the step it was.
    fn step<T>(name: &str, result: windows::core::Result<T>) -> Result<T, CoreError> {
        result
            .map_err(|error| CoreError::Backend(step_error(name, error.code().0, &error.message())))
    }

    fn write_shortcut() -> Result<PathBuf, CoreError> {
        let exe = std::env::current_exe()
            .map_err(|error| CoreError::Backend(format!("current exe: {error}")))?;
        let lnk = super::shortcut_path()?;
        if let Some(parent) = lnk.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| CoreError::Backend(format!("create shortcut dir: {error}")))?;
        }
        let workdir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        let icon = workdir.join("vyro.ico");
        let icon_path = if icon.is_file() { icon } else { exe.clone() };
        // Preserve non-ASCII path components as UTF-16 all the way into COM.
        let exe_w = wide_os(exe.as_os_str());
        let work_w = wide_os(workdir.as_os_str());
        let icon_w = wide_os(icon_path.as_os_str());
        let desc_w = wide(APP_NAME);
        let lnk_w = wide_os(lnk.as_os_str());
        let aumid_w = wide(APP_USER_MODEL_ID);
        // SAFETY: initialises COM on this thread, which this function owns.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() {
            return Err(CoreError::Backend(step_error("CoInitializeEx", hr.0, &hr.message())));
        }
        // SAFETY: every pointer passed to COM below points into a live Vec<u16>, and all
        // interfaces are dropped when the closure returns, before CoUninitialize.
        let result = unsafe {
            (|| -> Result<(), CoreError> {
                let link: IShellLinkW = step(
                    "CoCreateInstance(ShellLink)",
                    CoCreateInstance(&CLSID_SHELL_LINK, None, CLSCTX_INPROC_SERVER),
                )?;
                step("IShellLinkW::SetPath", link.SetPath(PCWSTR(exe_w.as_ptr())))?;
                step(
                    "IShellLinkW::SetWorkingDirectory",
                    link.SetWorkingDirectory(PCWSTR(work_w.as_ptr())),
                )?;
                step("IShellLinkW::SetDescription", link.SetDescription(PCWSTR(desc_w.as_ptr())))?;
                step(
                    "IShellLinkW::SetIconLocation",
                    link.SetIconLocation(PCWSTR(icon_w.as_ptr()), 0),
                )?;
                let store: IPropertyStore = step("QueryInterface(IPropertyStore)", link.cast())?;
                // PROPVARIANT's Drop calls PropVariantClear, which would CoTaskMemFree
                // `aumid_w`; `Borrowing` never drops it. SetValue copies the string.
                let aumid = Borrowing::new(&aumid_w, string_propvariant);
                step(
                    "IPropertyStore::SetValue(AppUserModelID)",
                    store.SetValue(&PKEY_APP_USER_MODEL_ID, &*aumid),
                )?;
                step("IPropertyStore::Commit", store.Commit())?;
                let file: IPersistFile = step("QueryInterface(IPersistFile)", link.cast())?;
                step("IPersistFile::Save", file.Save(PCWSTR(lnk_w.as_ptr()), true))?;
                Ok(())
            })()
        };
        // SAFETY: paired with the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
        result.map(|()| lnk)
    }

    /// A `VT_LPWSTR` PROPVARIANT pointing at `text`. It must never be cleared or dropped.
    fn string_propvariant(text: *mut u16) -> PROPVARIANT {
        let mut value = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        // SAFETY: a zeroed PROPVARIANT is VT_EMPTY, and PROPVARIANT_0_0 is its layout; the
        // two plain-data fields are written in place.
        unsafe {
            let raw = (&mut *value as *mut PROPVARIANT).cast::<PROPVARIANT_0_0>();
            (*raw).vt = VT_LPWSTR;
            (*raw).Anonymous.pwszVal = PWSTR(text);
        }
        std::mem::ManuallyDrop::into_inner(value)
    }

    pub fn remove_shortcut() -> Result<bool, CoreError> {
        let lnk = super::shortcut_path()?;
        if !lnk.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&lnk)
            .map_err(|error| CoreError::Backend(format!("remove shortcut: {error}")))?;
        if let Some(parent) = lnk.parent() {
            let _ = std::fs::remove_dir(parent);
        }
        Ok(true)
    }

    fn process_image_path(pid: u32) -> Option<PathBuf> {
        // SAFETY: OpenProcess returns an owned handle closed below; the path buffer is a
        // live Vec<u16> and `size` is updated by QueryFullProcessImageNameW.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buffer = vec![0u16; 32768];
            let mut size = buffer.len() as u32;
            let result = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buffer.as_mut_ptr()),
                &mut size,
            );
            let _ = CloseHandle(handle);
            if result.is_err() || size == 0 {
                return None;
            }
            let path = OsString::from_wide(&buffer[..size as usize]);
            Some(PathBuf::from(path))
        }
    }

    fn session_id(pid: u32) -> Option<u32> {
        let mut session = 0u32;
        // SAFETY: `session` is a valid out pointer.
        unsafe { ProcessIdToSessionId(pid, &mut session) }.ok()?;
        Some(session)
    }

    fn canonical_or_normalized(path: &Path) -> String {
        match std::fs::canonicalize(path) {
            Ok(canonical) => normalize_windows_path(&canonical),
            Err(_) => normalize_windows_path(path),
        }
    }

    fn matches_target(pid: u32, target_norm: &str, self_session: u32) -> bool {
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        // Never touch a process in another user's login session.
        if session_id(pid) != Some(self_session) {
            return false;
        }
        let Some(path) = process_image_path(pid) else {
            return false;
        };
        canonical_or_normalized(&path) == target_norm
    }

    /// All processes in this login session running exactly `target` (full path, not just
    /// the executable name). Includes the hidden player-host child, which runs the same
    /// executable path.
    fn matching_processes(target: &Path) -> Result<BTreeSet<u32>, CoreError> {
        let mut pids = BTreeSet::new();
        let self_session = session_id(std::process::id()).ok_or_else(|| {
            CoreError::Backend("could not determine the current login session".into())
        })?;
        let target_norm = canonical_or_normalized(target);
        // SAFETY: the snapshot handle is closed on every path; PROCESSENTRY32W has dwSize
        // set and the path buffer is owned by this function.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
                .map_err(|error| CoreError::Backend(format!("process snapshot: {error}")))?;
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snapshot, &mut entry).is_err() {
                let _ = CloseHandle(snapshot);
                return Err(CoreError::Backend("could not enumerate processes".into()));
            }
            loop {
                let pid = entry.th32ProcessID;
                if matches_target(pid, &target_norm, self_session) {
                    pids.insert(pid);
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
            let _ = CloseHandle(snapshot);
        }
        Ok(pids)
    }

    struct TargetWindows {
        all: Vec<isize>,
        visible: Vec<isize>,
    }

    struct EnumCtx<'a> {
        pids: &'a BTreeSet<u32>,
        windows: TargetWindows,
    }

    unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut EnumCtx<'_>);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != 0 && ctx.pids.contains(&pid) {
                ctx.windows.all.push(hwnd.0 as isize);
                let mut class = [0u16; 64];
                let len = GetClassNameW(hwnd, &mut class);
                let len = usize::try_from(len).unwrap_or(0).min(class.len());
                let class_name = String::from_utf16_lossy(&class[..len]);
                // Hidden OS-layer windows must receive the custom quit message, never
                // WM_CLOSE (which would destroy the tray/shortcut message window).
                if IsWindowVisible(hwnd).as_bool() && class_name != "VYROOsLayer" {
                    ctx.windows.visible.push(hwnd.0 as isize);
                }
            }
        }
        BOOL(1)
    }

    fn windows_for(pids: &BTreeSet<u32>) -> TargetWindows {
        let mut ctx =
            EnumCtx { pids, windows: TargetWindows { all: Vec::new(), visible: Vec::new() } };
        // SAFETY: `ctx` is alive for the synchronous EnumWindows call; the callback only
        // mutates `ctx`.
        unsafe {
            let _ = EnumWindows(Some(enum_window), LPARAM(&mut ctx as *mut EnumCtx<'_> as isize));
        }
        ctx.windows
    }

    pub fn running_at(target: &Path) -> Result<bool, CoreError> {
        Ok(!matching_processes(target)?.is_empty())
    }

    pub fn close_running_at(target: &Path, timeout: Duration) -> Result<bool, CoreError> {
        let quit_message = super::super::raw::installer_quit_message();
        if quit_message == 0 {
            return Err(CoreError::Backend("could not register the installer quit message".into()));
        }
        let start = Instant::now();
        let mut sent_close = false;
        loop {
            let pids = matching_processes(target)?;
            if pids.is_empty() {
                return Ok(true);
            }
            let windows = windows_for(&pids);
            for raw in &windows.all {
                // SAFETY: posting a registered message to a window owned by a process we
                // just matched by full path and login session; PostMessageW is safe for
                // any HWND and simply fails if the window is gone.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(*raw as *mut core::ffi::c_void)),
                        quit_message,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            // Older builds did not understand the custom quit message. After a short
            // grace period, fall back to WM_CLOSE on visible top-level windows only, so
            // the hidden tray message window is never destroyed by the fallback.
            if !sent_close && start.elapsed() >= Duration::from_millis(750) {
                for raw in &windows.visible {
                    // SAFETY: as above; visible top-level windows only.
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(*raw as *mut core::ffi::c_void)),
                            WM_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                sent_close = true;
            }
            if start.elapsed() >= timeout {
                return Ok(matching_processes(target)?.is_empty());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}

#[cfg(target_os = "windows")]
pub fn install_start_menu_shortcut() -> Result<PathBuf, CoreError> {
    win::install_shortcut()
}
#[cfg(not(target_os = "windows"))]
pub fn install_start_menu_shortcut() -> Result<PathBuf, CoreError> {
    Err(CoreError::Unsupported("Windows Start-menu shortcut".into()))
}

#[cfg(target_os = "windows")]
pub fn remove_start_menu_shortcut() -> Result<bool, CoreError> {
    win::remove_shortcut()
}
#[cfg(not(target_os = "windows"))]
pub fn remove_start_menu_shortcut() -> Result<bool, CoreError> {
    Err(CoreError::Unsupported("Windows Start-menu shortcut".into()))
}

/// After an update that swapped the files only: shortcuts keep their old spelling.
pub fn refresh_shortcut_names() {
    #[cfg(target_os = "windows")]
    win::refresh_shortcut_names();
}

#[cfg(target_os = "windows")]
pub fn running_instances() -> Result<bool, CoreError> {
    let target = std::env::current_exe()
        .map_err(|error| CoreError::Backend(format!("current exe: {error}")))?;
    running_instances_at(&target)
}
#[cfg(not(target_os = "windows"))]
pub fn running_instances() -> Result<bool, CoreError> {
    Ok(false)
}

#[cfg(target_os = "windows")]
pub fn running_instances_at(target: &Path) -> Result<bool, CoreError> {
    win::running_at(target)
}
#[cfg(not(target_os = "windows"))]
pub fn running_instances_at(_target: &Path) -> Result<bool, CoreError> {
    Ok(false)
}

#[cfg(target_os = "windows")]
pub fn close_running_instances(timeout: Duration) -> Result<bool, CoreError> {
    let target = std::env::current_exe()
        .map_err(|error| CoreError::Backend(format!("current exe: {error}")))?;
    close_running_instances_at(&target, timeout)
}
#[cfg(not(target_os = "windows"))]
pub fn close_running_instances(_timeout: Duration) -> Result<bool, CoreError> {
    Ok(true)
}

#[cfg(target_os = "windows")]
pub fn close_running_instances_at(target: &Path, timeout: Duration) -> Result<bool, CoreError> {
    win::close_running_at(target, timeout)
}
#[cfg(not(target_os = "windows"))]
pub fn close_running_instances_at(_target: &Path, _timeout: Duration) -> Result<bool, CoreError> {
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_path_comparison_uses_the_full_path() {
        assert!(paths_match(
            Path::new(r"\\?\C:\Users\A\App\vyro.exe"),
            Path::new(r"c:/users/a/app/vyro.exe")
        ));
        assert!(!paths_match(
            Path::new(r"C:\Users\A\App\vyro.exe"),
            Path::new(r"C:\Users\B\App\vyro.exe")
        ));
        assert!(!paths_match(
            Path::new(r"C:\Users\A\App\vyro.exe"),
            Path::new(r"C:\Users\A\Other\vyro.exe")
        ));
        assert!(paths_match(
            Path::new(r"\\?\UNC\server\share\vyro.exe"),
            Path::new(r"\\SERVER\share\vyro.exe\")
        ));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn shortcut_path_is_windows_only() {
        assert!(matches!(shortcut_path(), Err(CoreError::Unsupported(_))));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn shortcut_path_is_per_user_start_menu_and_named_after_the_app() {
        let path = shortcut_path().expect("Programs known folder is available on Windows");
        let text = path.to_string_lossy().replace('\\', "/");
        assert!(text.ends_with("Start Menu/Programs/Vyro/Vyro.lnk"), "{text}");
    }
}
