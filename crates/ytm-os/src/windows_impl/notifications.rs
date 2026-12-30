//! Windows toast notifications (spec §18).
//!
//! `UI_Notifications` with a raw XML toast template: title, artist body, silent, low
//! priority, and the artwork as an image source. This is the same information the Linux
//! backend sends to `org.freedesktop.Notifications`, so the two can be compared directly.
//!
//! Desktop toast notifications require a Start-menu shortcut carrying the matching
//! `System.AppUserModel.ID` (Microsoft Learn: "Sending a toast notification from the
//! desktop" and "How to enable desktop toast notifications through an AppUserModelID").
//! A portable copy without that shortcut cannot show a toast; it is detected up front,
//! notifications stay silent, and Settings explains why instead of retrying and logging
//! an error for every track.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    ToastDismissedEventArgs, ToastFailedEventArgs, ToastNotification, ToastNotificationManager,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    GPS_DEFAULT, IPropertyStore, SHGetPropertyStoreFromParsingName,
};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Programs, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::{GUID, HSTRING, IInspectable, PCWSTR};
use ytm_core::CoreError;

use crate::notifications::{Notification, NotificationIcon, is_temp_artwork_name};
use crate::windows_shared::toast_xml;
use crate::{OsRequest, RequestSink};

/// The application id used for toasts. Matches the executable name Electron registered.
pub const AUMID: &str = ytm_core::identity::WINDOWS_AUMID;

/// `PKEY_AppUserModel_ID` (`System.AppUserModel.ID`) from propsys.h.
const PKEY_APP_USER_MODEL_ID: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 5 };

const MAX_SHORTCUTS: usize = 2000;
const MAX_START_MENU_DEPTH: usize = 6;
const KEEP_ARTWORK_ON_START: usize = 16;
const KEEP_ARTWORK_AFTER_SHOW: usize = 8;
const KEEP_ARTWORK_AFTER_USE: usize = 4;
const ARTWORK_MAX_AGE_ON_START: Duration = Duration::from_secs(24 * 60 * 60);

struct ActiveToast {
    id: u64,
    /// Keeps the WinRT toast object alive while the shell owns it so its Activated,
    /// Dismissed and Failed handlers can fire.
    #[allow(dead_code)]
    toast: ToastNotification,
    /// Our own temporary artwork; a caller-provided file is never deleted.
    icon_path: Option<PathBuf>,
}

// SAFETY: ToastNotification is a WinRT agile object (`MarshalingBehavior(Agile)`,
// `ThreadingModel(MTA)` per the Windows.Media/Notifications metadata). The mutex guards the
// list and entries are dropped after removal; handlers only capture the id and sink.
unsafe impl Send for ActiveToast {}

static ACTIVE: Mutex<Vec<ActiveToast>> = Mutex::new(Vec::new());
static NEXT_TOAST: AtomicU64 = AtomicU64::new(1);

fn active_lock() -> std::sync::MutexGuard<'static, Vec<ActiveToast>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One-time setup on start: remove old toast artwork left in `%TEMP%`.
pub(crate) fn prepare() {
    cleanup_temp_artwork(KEEP_ARTWORK_ON_START, Some(ARTWORK_MAX_AGE_ON_START));
}

/// Why desktop toasts cannot work on this copy, if the required Start-menu shortcut is
/// missing. The check runs on a short-lived STA thread with COM initialised because the
/// shell property store API is COM-based and may be called from the services worker.
pub(crate) fn unavailable_reason() -> Option<String> {
    if shortcut_has_app_identity() {
        None
    } else {
        Some(
            "Desktop notifications need the Start-menu shortcut with the app identity. \
             Install VYRO with the installer; a portable copy without that \
             shortcut cannot show notifications."
                .into(),
        )
    }
}

fn shortcut_has_app_identity() -> bool {
    // Not joined: a wait on a channel can give up if the shell never answers.
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let spawned =
        std::thread::Builder::new().name("ytm-toast-shortcut-check".into()).spawn(move || {
            // SAFETY: COM is initialised for this dedicated thread and uninitialised once
            // if initialisation succeeded (including S_FALSE).
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let initialized = hr.is_ok();
            let found = scan_start_menu();
            if initialized {
                // SAFETY: balances the successful CoInitializeEx above on this thread.
                unsafe { CoUninitialize() };
            }
            let _ = sender.send(found);
        });
    spawned.is_ok() && receiver.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or(false)
}

fn scan_start_menu() -> bool {
    for folder in [&FOLDERID_Programs, &FOLDERID_CommonPrograms] {
        // SAFETY: `folder` is a known-folder id and `SHGetKnownFolderPath` returns a
        // CoTaskMem-allocated string that is freed below.
        let Ok(wide_path) =
            (unsafe { SHGetKnownFolderPath(folder as *const GUID, KF_FLAG_DEFAULT, None) })
        else {
            continue;
        };
        // SAFETY: the returned PWSTR is a NUL-terminated string owned by us until freed.
        let path = unsafe { wide_path.to_string() }.ok().map(PathBuf::from);
        // SAFETY: `wide_path` came from SHGetKnownFolderPath (CoTaskMem allocator).
        unsafe { CoTaskMemFree(Some(wide_path.0 as *const core::ffi::c_void)) };
        if let Some(path) = path {
            let mut budget = MAX_SHORTCUTS;
            if scan_dir(&path, 0, &mut budget) {
                return true;
            }
        }
    }
    false
}

fn scan_dir(dir: &Path, depth: usize, budget: &mut usize) -> bool {
    if depth > MAX_START_MENU_DEPTH || *budget == 0 {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if *budget == 0 {
            return false;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if scan_dir(&path, depth + 1, budget) {
                return true;
            }
        } else if file_type.is_file()
            && path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("lnk"))
        {
            *budget = budget.saturating_sub(1);
            if shortcut_has_aumid(&path) {
                return true;
            }
        }
    }
    false
}

fn shortcut_has_aumid(path: &Path) -> bool {
    let path_w: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: the path is a live wide string and the property store is a COM object; this
    // runs on the STA thread created by `shortcut_has_app_identity`.
    let store: windows::core::Result<IPropertyStore> = unsafe {
        SHGetPropertyStoreFromParsingName(PCWSTR(path_w.as_ptr()), None::<&IBindCtx>, GPS_DEFAULT)
    };
    let Ok(store) = store else {
        return false;
    };
    // SAFETY: the property store is live and the key is the documented PROPERTYKEY.
    // `value` owns what GetValue allocated; its Drop calls PropVariantClear.
    let Ok(value) = (unsafe { store.GetValue(&PKEY_APP_USER_MODEL_ID) }) else {
        return false;
    };
    // SAFETY: `value` is a live PROPVARIANT owned by us; the returned string is allocated
    // with CoTaskMem and freed below.
    let converted = unsafe { PropVariantToStringAlloc(&value) };
    let Ok(text) = converted else {
        return false;
    };
    // SAFETY: `text` is a CoTaskMem-allocated NUL-terminated wide string.
    let matches = unsafe { text.to_string() }.is_ok_and(|text| text == AUMID);
    // SAFETY: `text` came from PropVariantToStringAlloc and is freed exactly once.
    unsafe { CoTaskMemFree(Some(text.0 as *const core::ffi::c_void)) };
    matches
}

/// Removes temporary toast artwork beyond `keep` newest files (and, on start, older than
/// `max_age`). Only our own `vyro-notification-*.jpg` files in the temp directory are
/// touched.
fn cleanup_temp_artwork(keep: usize, max_age: Option<Duration>) {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let now = SystemTime::now();
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_temp_artwork_name(name) {
            continue;
        }
        let path = entry.path();
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        files.push((modified, path));
    }
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    for (index, (modified, path)) in files.into_iter().enumerate() {
        let expired = max_age.is_some_and(|age| {
            now.duration_since(modified).map(|elapsed| elapsed > age).unwrap_or(false)
        });
        if index >= keep || expired {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn remove_active_toast(id: u64) {
    let removed = {
        let mut guard = active_lock();
        guard.iter().position(|active| active.id == id).map(|index| guard.remove(index))
    };
    if let Some(path) = removed.and_then(|active| active.icon_path) {
        let _ = std::fs::remove_file(path);
    }
    cleanup_temp_artwork(KEEP_ARTWORK_AFTER_USE, None);
}

/// Shows the notification and wires its activation to bringing the app forward.
pub(crate) fn show(notification: &Notification, sink: &RequestSink) -> Result<(), CoreError> {
    let (icon_path, owned_icon_path) = match &notification.icon {
        NotificationIcon::JpegBase64(data) => {
            let path = write_icon_file(data)?;
            (Some(path.to_string_lossy().into_owned()), Some(path))
        }
        NotificationIcon::FilePath(path) => (Some(path.clone()), None),
        NotificationIcon::None => (None, None),
    };
    let mut effective = notification.clone();
    if let Some(path) = &icon_path {
        effective.icon = NotificationIcon::FilePath(path.clone());
    }
    let xml = toast_xml(&effective);
    let document =
        XmlDocument::new().map_err(|error| CoreError::Backend(format!("XmlDocument: {error}")))?;
    if let Err(error) = document.LoadXml(&HSTRING::from(xml.as_str())) {
        if let Some(path) = &owned_icon_path {
            let _ = std::fs::remove_file(path);
        }
        return Err(CoreError::Backend(format!("toast XML: {error}")));
    }
    let toast = match ToastNotification::CreateToastNotification(&document) {
        Ok(toast) => toast,
        Err(error) => {
            if let Some(path) = &owned_icon_path {
                let _ = std::fs::remove_file(path);
            }
            return Err(CoreError::Backend(format!("CreateToastNotification: {error}")));
        }
    };
    let notifier = match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))
    {
        Ok(notifier) => notifier,
        Err(_) => {
            if let Some(path) = &owned_icon_path {
                let _ = std::fs::remove_file(path);
            }
            return Err(CoreError::Unavailable("toast notifications for this app"));
        }
    };
    let id = NEXT_TOAST.fetch_add(1, Ordering::Relaxed);
    let activated = {
        let sink = sink.clone();
        TypedEventHandler::<ToastNotification, IInspectable>::new(move |_sender, _args| {
            remove_active_toast(id);
            sink.push(OsRequest::NotificationClicked);
            Ok(())
        })
    };
    let dismissed = TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(
        move |_sender, _args| {
            remove_active_toast(id);
            Ok(())
        },
    );
    let failed =
        TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(move |_sender, _args| {
            remove_active_toast(id);
            Ok(())
        });
    let registration = toast
        .Activated(&activated)
        .and_then(|_| toast.Dismissed(&dismissed))
        .and_then(|_| toast.Failed(&failed));
    if let Err(error) = registration {
        if let Some(path) = &owned_icon_path {
            let _ = std::fs::remove_file(path);
        }
        return Err(CoreError::Backend(format!("toast handlers: {error}")));
    }
    active_lock().push(ActiveToast {
        id,
        toast: toast.clone(),
        icon_path: owned_icon_path.clone(),
    });
    if let Err(error) = notifier.Show(&toast) {
        remove_active_toast(id);
        return Err(CoreError::Backend(format!("ToastNotifier::Show: {error}")));
    }
    // Keep the newest few files while older toasts may still be on screen.
    cleanup_temp_artwork(KEEP_ARTWORK_AFTER_SHOW, None);
    // The shell owns the toast lifetime; the original's 5 s `close()` is a courtesy the
    // user can override by hovering. Dismissed/Failed/Activated remove our temp image.
    Ok(())
}

/// Writes base64 JPEG bytes to a unique temp file the shell can read.
///
/// The name carries a process-wide counter so two notifications whose artwork has the same
/// byte length cannot overwrite each other while the first toast is still on screen.
fn write_icon_file(base64: &str) -> Result<PathBuf, CoreError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let bytes = decode_base64(base64)
        .ok_or_else(|| CoreError::InvalidArgument("notification artwork is not base64".into()))?;
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "vyro-notification-{}-{sequence}-{}.jpg",
        std::process::id(),
        bytes.len()
    ));
    std::fs::write(&path, &bytes)
        .map_err(|error| CoreError::Backend(format!("{}: {error}", path.display())))?;
    Ok(path)
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        Some(match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    }
    let bytes: Vec<u8> = input.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|byte| **byte == b'=').count();
        let a = value(chunk[0])?;
        let b = value(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { value(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { value(chunk[3])? };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((triple >> 16) as u8);
        if pad < 2 {
            out.push((triple >> 8) as u8);
        }
        if pad < 1 {
            out.push(triple as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decoding_matches_the_encoder() {
        for data in [b"".as_slice(), b"f", b"fo", b"foo", b"foobar"] {
            let encoded = crate::notifications::base64_encode(data);
            assert_eq!(decode_base64(&encoded).unwrap(), data);
        }
        assert_eq!(decode_base64("!!!!"), None);
    }

    #[test]
    fn the_aumid_matches_the_exe_name() {
        assert_eq!(AUMID, "VYRO.Desktop");
    }
}
