//! The single-instance locks of the builds before the rename. VYRO holds them too,
//! so the two never run at once over the same sign-in: the previous app (Magpi 0.7.x)
//! and the build before it (`ytmdesktop-rs`).

use std::time::{Duration, Instant};

/// How long a lock may stay taken while an earlier process of ours ends.
const PATIENCE: Duration = Duration::from_secs(3);

/// The identities whose locks are checked, newest first.
const LEGACY_LOCKS: [&str; 2] = [ytm_core::identity::LEGACY_APP_ID, ytm_core::identity::OLD_APP_ID];

/// Takes the old locks for the life of this process. `false`: an old app runs.
pub fn hold_legacy_instance() -> bool {
    let end = Instant::now() + PATIENCE;
    loop {
        if try_hold() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn try_hold() -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::PCWSTR;

    for id in LEGACY_LOCKS {
        let name = crate::windows_impl::raw::wide(&format!("Local\\{id}"));
        // SAFETY: `name` is a live wide string.
        let Ok(mutex) = (unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }) else {
            continue;
        };
        let taken =
            std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS.0 as i32);
        if taken {
            // SAFETY: a handle we do not keep.
            unsafe {
                let _ = CloseHandle(mutex);
            }
            return false;
        }
        // Otherwise the handle is left open: the system closes it at process end.
    }
    true
}

#[cfg(unix)]
fn try_hold() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .is_none_or(|dir| !listening(std::path::Path::new(&dir)))
}

/// The old apps listen on their sockets in `runtime_dir` while they run.
#[cfg(unix)]
fn listening(runtime_dir: &std::path::Path) -> bool {
    LEGACY_LOCKS.iter().any(|id| {
        let name = format!("{id}.sock");
        std::os::unix::net::UnixStream::connect(runtime_dir.join(name)).is_ok()
    })
}

#[cfg(not(any(unix, windows)))]
fn try_hold() -> bool {
    true
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_running_old_app_is_noticed_and_a_stale_socket_is_not() {
        let dir = std::env::temp_dir().join(format!("vyro-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join(format!("{}.sock", ytm_core::identity::OLD_APP_ID));
        let magpi_socket = dir.join(format!("{}.sock", ytm_core::identity::LEGACY_APP_ID));
        assert!(!listening(&dir), "no old app");
        let old = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(listening(&dir), "old app running");
        drop(old);
        assert!(!listening(&dir), "it quit and left its socket file");
        let magpi = std::os::unix::net::UnixListener::bind(&magpi_socket).unwrap();
        assert!(listening(&dir), "previous app running");
        drop(magpi);
        assert!(!listening(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
