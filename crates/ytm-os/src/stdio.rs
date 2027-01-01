//! Keeps Windows GUI-subsystem stdio handles valid.

/// Replaces invalid (NULL) stdout/stderr handles with the NUL device.
///
/// Release builds are GUI-subsystem programs: started from Explorer they have no
/// console, and `eprintln!` panics on the invalid handle. Valid discard handles
/// make it harmless; terminal and pipe handles are left untouched. No-op on
/// other platforms.
pub fn ensure_stdio_handles() {
    #[cfg(target_os = "windows")]
    windows_stdio::ensure();
}

#[cfg(target_os = "windows")]
mod windows_stdio {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };

    #[allow(unsafe_code)]
    pub(super) fn ensure() {
        static NUL: OnceLock<Option<std::fs::File>> = OnceLock::new();
        let nul_handle = || -> Option<HANDLE> {
            NUL.get_or_init(|| std::fs::OpenOptions::new().read(true).write(true).open("NUL").ok())
                .as_ref()
                .map(|file| HANDLE(file.as_raw_handle()))
        };
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: both calls take a standard handle id and a handle that
            // stays open for the life of the process (held by `NUL`).
            if unsafe { GetStdHandle(which) }.is_err()
                && let Some(handle) = nul_handle()
            {
                let _ = unsafe { SetStdHandle(which, handle) };
            }
        }
    }
}
