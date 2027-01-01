//! Owner-only Windows named pipes.
//!
//! The DACL names the current user's explicit SID rather than the Owner Rights SID
//! (`OW`), so a normal non-elevated client of the same user can connect even when the
//! server process is elevated (an elevated token's default owner is Administrators).

use std::ffi::OsStr;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, FALSE, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcessToken, SetEvent, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use crate::windows_shared::pipe_security_sddl;

fn current_user_sid_string() -> io::Result<String> {
    // SAFETY: OpenProcessToken returns an owned token handle that is closed below; the
    // TokenUser buffer is aligned and sized as reported by GetTokenInformation.
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(|error| {
        io::Error::new(io::ErrorKind::PermissionDenied, format!("OpenProcessToken: {error}"))
    })?;
    let result = (|| -> io::Result<String> {
        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::other("GetTokenInformation(TokenUser) returned no size"));
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
        let mut buffer: Vec<u64> = vec![0; words];
        // SAFETY: `buffer` is u64-aligned and has at least `needed` bytes.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                (words * std::mem::size_of::<u64>()) as u32,
                &mut needed,
            )
        }
        .map_err(|error| io::Error::other(format!("GetTokenInformation(TokenUser): {error}")))?;
        // SAFETY: the buffer holds a TOKEN_USER; read_unaligned handles any alignment.
        let user = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<TOKEN_USER>()) };
        let mut raw = PWSTR::null();
        // SAFETY: `user.User.Sid` is valid inside the token buffer; ConvertSidToStringSidW
        // allocates the returned string with LocalAlloc, freed below.
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut raw) }
            .map_err(|error| io::Error::other(format!("ConvertSidToStringSidW: {error}")))?;
        // SAFETY: `raw` is a NUL-terminated string owned by LocalAlloc.
        let sid = unsafe { raw.to_string() }
            .map_err(|error| io::Error::other(format!("format user SID: {error}")));
        // SAFETY: `raw` came from ConvertSidToStringSidW and is freed once here.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(raw.0 as _)));
        }
        sid
    })();
    // SAFETY: `token` was returned by OpenProcessToken and is closed exactly once here.
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

/// A live `SECURITY_ATTRIBUTES` whose protected DACL grants access only to the current
/// user's explicit SID. The descriptor is freed when this guard is dropped.
pub(crate) struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    attributes: SECURITY_ATTRIBUTES,
}

impl PipeSecurity {
    /// Builds the owner-only descriptor, failing closed if the SID or SDDL cannot be
    /// resolved.
    pub(crate) fn owner_only() -> io::Result<Self> {
        let sid = current_user_sid_string()?;
        let sddl = pipe_security_sddl(&sid)
            .map_err(|message| io::Error::new(io::ErrorKind::PermissionDenied, message))?;
        let sddl = crate::windows_impl::raw::wide(&sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is a live NUL-terminated wide string and `descriptor` is a valid
        // out-parameter; SDDL_REVISION_1 is 1.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                1,
                &mut descriptor,
                None,
            )
        }
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("pipe security descriptor: {error}"),
            )
        })?;
        if descriptor.0.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pipe security descriptor is empty",
            ));
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: FALSE,
        };
        Ok(Self { descriptor, attributes })
    }

    pub(crate) fn attributes(&self) -> &SECURITY_ATTRIBUTES {
        &self.attributes
    }

    /// Raw pointer for Tokio's `create_with_security_attributes_raw`. Tokio forwards it
    /// directly to `CreateNamedPipeW`, which copies the security descriptor during the
    /// call; the guard outlives that call.
    pub(crate) fn raw_attributes(&mut self) -> *mut core::ffi::c_void {
        (&mut self.attributes as *mut SECURITY_ATTRIBUTES).cast()
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: `descriptor` came from ConvertStringSecurityDescriptorToSecurityDescriptorW
        // and is freed exactly once here.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.descriptor.0)));
        }
    }
}

/// Creates a named-pipe server instance with an owner-only explicit-user-SID DACL and
/// `PIPE_REJECT_REMOTE_CLIENTS`. Every instance (first and subsequent) must come through
/// this helper; it fails closed if the current SID or descriptor cannot be built.
pub fn create_private_named_pipe_server(
    path: &OsStr,
    first_instance: bool,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    let mut security = PipeSecurity::owner_only()?;
    let mut options = tokio::net::windows::named_pipe::ServerOptions::new();
    options.first_pipe_instance(first_instance).reject_remote_clients(true);
    // SAFETY: `raw_attributes` points at a live SECURITY_ATTRIBUTES (identical layout to
    // windows-sys) for the duration of this synchronous CreateNamedPipeW call; Tokio
    // copies the descriptor into the pipe object before returning.
    unsafe { options.create_with_security_attributes_raw(path, security.raw_attributes()) }
}

/// A Windows Discord-IPC style named-pipe client with bounded overlapped I/O.
///
/// The handle is opened with `FILE_FLAG_OVERLAPPED`. Reads wait for completion or for
/// [`NamedPipeClientStream::cancel`]; writes wait at most the configured write timeout
/// and cancel the pending operation on expiry. Clones share the same handle, so cancel
/// wakes both the reader and any pending writer without relying on closing a duplicated
/// handle.
#[derive(Clone)]
pub struct NamedPipeClientStream {
    inner: Arc<PipeInner>,
}

struct PipeInner {
    handle: HANDLE,
    cancel_event: HANDLE,
    write_timeout: Mutex<Duration>,
}

// SAFETY: HANDLE values are kernel handles valid process-wide; overlapped operations use
// their own OVERLAPPED/event per call and the timeout is protected by a Mutex.
unsafe impl Send for PipeInner {}
unsafe impl Sync for PipeInner {}

impl Drop for PipeInner {
    fn drop(&mut self) {
        // SAFETY: both handles are owned by this value and closed exactly once here.
        unsafe {
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.cancel_event);
        }
    }
}

impl NamedPipeClientStream {
    /// Opens `path` as an overlapped bidirectional named-pipe client.
    pub fn connect(path: &std::path::Path) -> io::Result<Self> {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        };
        use windows::Win32::System::Threading::CreateEventW;

        let path_w: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // Bounded retry when Discord's pipe exists but all instances are momentarily busy.
        let busy_deadline = Instant::now() + Duration::from_millis(500);
        // SAFETY: `path_w` is a live NUL-terminated wide string; no template file is used.
        // SECURITY_SQOS_PRESENT with SECURITY_IDENTIFICATION limits a pipe server to
        // identifying the client, so a fake Discord server cannot impersonate this user.
        let handle = loop {
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(path_w.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL
                        | FILE_FLAG_OVERLAPPED
                        | SECURITY_SQOS_PRESENT
                        | SECURITY_IDENTIFICATION,
                    None,
                )
            };
            match opened {
                Ok(handle) => break handle,
                Err(error)
                    if error.code() == windows::core::HRESULT::from_win32(ERROR_PIPE_BUSY.0) =>
                {
                    let remaining = busy_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!("CreateFileW({}): pipe is busy", path.display()),
                        ));
                    }
                    // Bounded retry: CreateFileW returns ERROR_PIPE_BUSY immediately
                    // when all pipe instances are busy, and the deadline keeps connect
                    // from waiting indefinitely.
                    std::thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "CreateFileW({}): {error}",
                        path.display()
                    )));
                }
            }
        };
        // SAFETY: a private manual-reset event with no name; closed in PipeInner::drop.
        let cancel_event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(event) => event,
            Err(error) => {
                // SAFETY: `handle` was opened above and is closed once on this error path.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(io::Error::other(format!("CreateEventW: {error}")));
            }
        };
        Ok(Self {
            inner: Arc::new(PipeInner {
                handle,
                cancel_event,
                write_timeout: Mutex::new(Duration::from_secs(5)),
            }),
        })
    }

    /// Sets the maximum time a single write may remain pending before it is cancelled.
    pub fn set_write_timeout(&self, timeout: Duration) {
        *self.inner.write_timeout.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = timeout;
    }

    /// Wakes pending reads/writes and cancels all outstanding I/O on the shared handle.
    pub fn cancel(&self) {
        // SAFETY: both handles belong to `PipeInner`; SetEvent is idempotent and
        // CancelIoEx cancels pending overlapped operations on our handle.
        unsafe {
            let _ = SetEvent(self.inner.cancel_event);
            let _ = CancelIoEx(self.inner.handle, None);
        }
    }
}

fn create_event() -> io::Result<HANDLE> {
    use windows::Win32::System::Threading::CreateEventW;
    // SAFETY: a private manual-reset event with no name.
    unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .map_err(|error| io::Error::other(format!("CreateEventW: {error}")))
}

fn is_pending(error: &windows::core::Error) -> bool {
    error.code() == windows::core::HRESULT::from_win32(ERROR_IO_PENDING.0)
}

fn pipe_error(error: windows::core::Error) -> io::Error {
    let code = error.code();
    if code == windows::core::HRESULT::from_win32(ERROR_BROKEN_PIPE.0)
        || code == windows::core::HRESULT::from_win32(ERROR_PIPE_NOT_CONNECTED.0)
        || code == windows::core::HRESULT::from_win32(ERROR_NO_DATA.0)
    {
        io::Error::new(io::ErrorKind::BrokenPipe, error.to_string())
    } else {
        io::Error::other(error.to_string())
    }
}

fn cancel_overlapped(handle: HANDLE, overlapped: &OVERLAPPED) -> windows::core::Result<()> {
    // SAFETY: `overlapped` is the live OVERLAPPED of the pending operation on `handle`;
    // CancelIoEx only requests cancellation, so wait for the real completion before the
    // stack OVERLAPPED/event/buffer can go away. GetOverlappedResult's wait also handles
    // ERROR_NOT_FOUND (completion raced with the cancel) and ERROR_OPERATION_ABORTED.
    unsafe {
        let _ = CancelIoEx(handle, Some(overlapped));
        let mut transferred = 0u32;
        GetOverlappedResult(handle, overlapped, &mut transferred, true)
    }
}

fn is_cancelled(inner: &PipeInner) -> bool {
    // SAFETY: `cancel_event` is a live manual-reset event owned by PipeInner.
    unsafe { WaitForSingleObject(inner.cancel_event, 0) == WAIT_OBJECT_0 }
}

fn wait_overlapped(
    inner: &PipeInner,
    event: HANDLE,
    overlapped: &OVERLAPPED,
    timeout: Option<Duration>,
) -> io::Result<()> {
    use windows::Win32::System::Threading::{INFINITE, WaitForMultipleObjects};
    let wait_ms = match timeout {
        Some(duration) => duration.as_millis().min(u128::from(u32::MAX - 1)) as u32,
        None => INFINITE,
    };
    // SAFETY: both handles are live; WaitForMultipleObjects only waits on them.
    let wait = unsafe { WaitForMultipleObjects(&[event, inner.cancel_event], false, wait_ms) };
    match wait.0 {
        0 => Ok(()),
        1 => {
            let _ = cancel_overlapped(inner.handle, overlapped);
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "named pipe I/O cancelled"))
        }
        value if value == WAIT_TIMEOUT.0 => match cancel_overlapped(inner.handle, overlapped) {
            // The operation completed successfully while racing the timeout; finish it
            // normally so the caller gets the real byte count (including partial writes).
            Ok(()) => Ok(()),
            Err(error)
                if error.code()
                    == windows::core::HRESULT::from_win32(ERROR_OPERATION_ABORTED.0) =>
            {
                Err(io::Error::new(io::ErrorKind::TimedOut, "named pipe write timed out"))
            }
            Err(error) => Err(pipe_error(error)),
        },
        _ => {
            let _ = cancel_overlapped(inner.handle, overlapped);
            Err(io::Error::other("WaitForMultipleObjects failed for named pipe I/O"))
        }
    }
}

fn finish_overlapped(handle: HANDLE, overlapped: &OVERLAPPED) -> io::Result<usize> {
    let mut transferred = 0u32;
    // SAFETY: the operation completed (the event was signaled) and `overlapped` is live.
    unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, false) }
        .map_err(pipe_error)?;
    Ok(transferred as usize)
}

impl io::Read for NamedPipeClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if is_cancelled(&self.inner) {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize);
        let event = create_event()?;
        let mut overlapped = OVERLAPPED { hEvent: event, ..Default::default() };
        let mut immediate = 0u32;
        // SAFETY: `buf` and `overlapped` are live for the duration of the operation;
        // pending I/O is awaited or cancelled before returning. ReadFile takes a DWORD
        // length, so a larger slice is capped and may return a partial read.
        let result = unsafe {
            ReadFile(
                self.inner.handle,
                Some(&mut buf[..len]),
                Some(&mut immediate),
                Some(&mut overlapped),
            )
        };
        let outcome = match result {
            Ok(()) => Ok(immediate as usize),
            Err(error) if is_pending(&error) => {
                wait_overlapped(&self.inner, event, &overlapped, None)
                    .and_then(|()| finish_overlapped(self.inner.handle, &overlapped))
            }
            Err(error) => Err(pipe_error(error)),
        };
        // SAFETY: no operation is pending on `event` after the branches above.
        unsafe {
            let _ = CloseHandle(event);
        }
        match outcome {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(0),
            other => other,
        }
    }
}

impl io::Write for NamedPipeClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if is_cancelled(&self.inner) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "named pipe client cancelled"));
        }
        let len = buf.len().min(u32::MAX as usize);
        let event = create_event()?;
        let mut overlapped = OVERLAPPED { hEvent: event, ..Default::default() };
        let timeout =
            *self.inner.write_timeout.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut immediate = 0u32;
        // SAFETY: `buf` and `overlapped` are live for the duration of the operation;
        // pending I/O is awaited or cancelled before returning. WriteFile takes a DWORD
        // length, so a larger slice is capped and returns a partial write.
        let result = unsafe {
            WriteFile(
                self.inner.handle,
                Some(&buf[..len]),
                Some(&mut immediate),
                Some(&mut overlapped),
            )
        };
        let outcome = match result {
            Ok(()) => Ok(immediate as usize),
            Err(error) if is_pending(&error) => {
                wait_overlapped(&self.inner, event, &overlapped, Some(timeout))
                    .and_then(|()| finish_overlapped(self.inner.handle, &overlapped))
            }
            Err(error) => Err(pipe_error(error)),
        };
        // SAFETY: no operation is pending on `event` after the branches above.
        unsafe {
            let _ = CloseHandle(event);
        }
        outcome
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
