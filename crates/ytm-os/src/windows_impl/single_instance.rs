//! Single instance on Windows: a named mutex plus a named pipe.
//!
//! The mutex (`Local\vyro`) is the lock; the pipe (`\\.\pipe\vyro-<session>`)
//! is the hand-off, carrying the same newline-terminated JSON the Unix channel uses. The
//! mutex is per-session via `Local\`, and because named pipes live in the global namespace
//! the pipe name also carries the session id: two users logged in at once each get their own
//! lock and pipe.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenSessionId};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, NAMED_PIPE_MODE, PIPE_READMODE_BYTE,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentThreadId, OpenProcessToken, OpenThread,
    THREAD_TERMINATE,
};
use windows::core::{HRESULT, PCWSTR};

use ytm_core::CoreError;

use crate::single_instance::channel::{MAX_MESSAGE_BYTES, decode, encode};
use crate::windows_impl::raw::wide;
use crate::{Launch, OsRequest, RequestSink};

/// The mutex name (`Local\` = per login session).
pub const MUTEX_NAME: &str = ytm_core::identity::WINDOWS_MUTEX_NAME;
/// The pipe name prefix; named pipes are global, so the runtime name adds the session id.
pub const PIPE_NAME: &str = ytm_core::identity::WINDOWS_PIPE_NAME;

/// Builds the pipe name for one Windows login session.
///
/// Unlike `Local\` mutex names, `\\.\pipe\...` names live in the global pipe namespace,
/// so two users logged in at once would otherwise fight over the same pipe and the second
/// user's app would fail to start. The session id keeps each login's hand-off separate.
pub(crate) fn pipe_name_for_session(session: u32) -> String {
    format!("{PIPE_NAME}-{session}")
}

fn current_session_id() -> u32 {
    let mut token = HANDLE::default();
    // SAFETY: OpenProcessToken only writes the out-parameter; the handle is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return 0;
    }
    let mut session = 0u32;
    let mut needed = 0u32;
    // SAFETY: `session` is a live DWORD and the size matches; TokenSessionId writes a DWORD.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            Some((&mut session as *mut u32).cast::<core::ffi::c_void>()),
            std::mem::size_of::<u32>() as u32,
            &mut needed,
        )
    };
    // SAFETY: the token came from OpenProcessToken and is closed exactly once here.
    unsafe {
        let _ = CloseHandle(token);
    }
    if ok.is_ok() { session } else { 0 }
}

fn pipe_name() -> String {
    pipe_name_for_session(current_session_id())
}

/// The pipe server while this process is the primary.
pub(crate) struct PipeServer {
    handle: HANDLE,
}

// SAFETY: the handle is only used from the thread that owns the server, and HANDLE is a
// process-wide kernel handle.
unsafe impl Send for PipeServer {}

impl PipeServer {
    fn open() -> Result<Self, CoreError> {
        let name = wide(&pipe_name());
        // Owner-only DACL naming the current user's explicit SID (works for a
        // non-elevated client even when the primary runs elevated), plus remote-client
        // rejection. Fail closed if the descriptor cannot be built.
        let security = crate::windows_impl::pipe::PipeSecurity::owner_only()
            .map_err(|_| CoreError::Unavailable("the single-instance pipe security descriptor"))?;
        // SAFETY: `name` is a live wide string; `security` is a live guard whose
        // descriptor is valid for the call and freed afterwards.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                FILE_FLAGS,
                PIPE_TYPE_BYTE
                    | PIPE_READMODE_BYTE
                    | PIPE_WAIT
                    | NAMED_PIPE_MODE(crate::windows_shared::PIPE_REJECT_REMOTE_CLIENTS),
                PIPE_UNLIMITED_INSTANCES,
                MAX_MESSAGE_BYTES as u32,
                MAX_MESSAGE_BYTES as u32,
                0,
                Some(security.attributes()),
            )
        };
        if handle == HANDLE::default() || handle.is_invalid() {
            return Err(CoreError::Unavailable("the single-instance named pipe"));
        }
        Ok(Self { handle })
    }

    /// Waits for one client to connect.
    fn connect(&self) -> bool {
        // SAFETY: `handle` is a live pipe server handle.
        match unsafe { ConnectNamedPipe(self.handle, None) } {
            Ok(()) => true,
            // A client connected between CreateNamedPipe and ConnectNamedPipe.
            Err(error) if error.code() == HRESULT::from_win32(ERROR_PIPE_CONNECTED.0) => true,
            Err(_) => false,
        }
    }

    /// Reads one newline-terminated message, tolerating partial reads up to the size cap.
    fn read_message(&self, stop: &AtomicBool) -> Option<Vec<u8>> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            let mut read = 0u32;
            // SAFETY: `chunk` is a live buffer and `read` a valid out-param.
            let ok = unsafe { ReadFile(self.handle, Some(&mut chunk[..]), Some(&mut read), None) };
            if ok.is_err() || read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read as usize]);
            if buffer.len() > MAX_MESSAGE_BYTES {
                return None;
            }
            if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
                buffer.truncate(newline);
                break;
            }
        }
        (!buffer.is_empty()).then_some(buffer)
    }

    /// Ends the current client connection so the handle can wait for the next client.
    fn disconnect(&self) {
        // SAFETY: disconnecting our own pipe instance.
        unsafe {
            let _ = DisconnectNamedPipe(self.handle);
        }
    }
}

impl Drop for PipeServer {
    fn drop(&mut self) {
        // SAFETY: the handle came from `CreateNamedPipeW` and is closed exactly once here.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// `PIPE_ACCESS_DUPLEX` as a flag value; the `windows` crate names it as a constant, which
/// is imported here to keep the call readable.
const FILE_FLAGS: windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES =
    PIPE_ACCESS_DUPLEX;

/// The lock and the listener thread.
pub(crate) struct WindowsChannel {
    mutex: HANDLE,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    thread_id: u32,
}

// SAFETY: the mutex handle is a kernel handle valid process-wide; the pipe is owned by the
// listener thread and only touched there.
unsafe impl Send for WindowsChannel {}

impl std::fmt::Debug for WindowsChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsChannel").field("held", &true).finish()
    }
}

impl WindowsChannel {
    /// Claims the mutex and starts the pipe listener.
    pub(crate) fn open(sink: RequestSink) -> Result<Self, CoreError> {
        let name = wide(MUTEX_NAME);
        // SAFETY: `name` is a live wide string; `None` security and `false` ownership are
        // the documented defaults for a named mutex.
        let mutex = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
            .map_err(|_| CoreError::Unavailable("the single-instance mutex"))?;
        // `CreateMutexW` succeeds when the name exists; `GetLastError` tells us who got it.
        let already =
            std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS.0 as i32);
        if already {
            // SAFETY: the handle we just opened is not needed.
            unsafe {
                let _ = CloseHandle(mutex);
            }
            return Err(CoreError::Unavailable("another instance is already running"));
        }
        let pipe = match PipeServer::open() {
            Ok(pipe) => pipe,
            Err(error) => {
                // SAFETY: release the mutex we just acquired before failing.
                unsafe {
                    let _ = CloseHandle(mutex);
                }
                return Err(error);
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_sink = sink;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        // The listener thread owns the single pipe handle for its whole lifetime.
        let handle = match std::thread::Builder::new()
            .name("ytm-single-instance".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                // SAFETY: no pointers; returns the current OS thread id.
                let thread_id = unsafe { GetCurrentThreadId() };
                let _ = ready_tx.send(thread_id);
                serve_loop(pipe, &thread_stop, &thread_sink);
            }) {
            Ok(handle) => handle,
            Err(error) => {
                // SAFETY: the pipe was dropped with the failed closure; release the mutex.
                unsafe {
                    let _ = CloseHandle(mutex);
                }
                return Err(CoreError::Backend(error.to_string()));
            }
        };
        let thread_id = match ready_rx.recv() {
            Ok(thread_id) => thread_id,
            Err(error) => {
                let _ = handle.join();
                // SAFETY: the listener never started; release the mutex.
                unsafe {
                    let _ = CloseHandle(mutex);
                }
                return Err(CoreError::Backend(error.to_string()));
            }
        };
        Ok(Self { mutex, stop, handle: Some(handle), thread_id })
    }

    /// Releases the mutex and stops the listener.
    pub(crate) fn shutdown(mut self) {
        self.stop.store(true, Ordering::Release);
        // Cancel whichever blocking synchronous call the listener is in (`ConnectNamedPipe`
        // or `ReadFile`) so it can observe `stop` and exit.
        let mut cancelled = false;
        // SAFETY: `OpenThread` returns a handle we close below; `CancelSynchronousIo` only
        // cancels I/O on that thread.
        if let Ok(thread) = unsafe { OpenThread(THREAD_TERMINATE, false, self.thread_id) } {
            cancelled = unsafe { CancelSynchronousIo(thread) }.is_ok();
            unsafe {
                let _ = CloseHandle(thread);
            }
        }
        // Fallback when the listener was not yet in a cancelable wait (or cancel failed):
        // connect once with an empty argument list. The listener ignores empty hand-offs.
        if !cancelled {
            let _ = forward(&[]);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        // SAFETY: `mutex` is the handle from `CreateMutexW`, closed exactly once here.
        unsafe {
            let _ = CloseHandle(self.mutex);
        }
    }
}

/// Serves one owned pipe instance repeatedly until `stop` is set.
fn serve_loop(pipe: PipeServer, stop: &AtomicBool, sink: &RequestSink) {
    while !stop.load(Ordering::Acquire) {
        if !pipe.connect() {
            if stop.load(Ordering::Acquire) {
                break;
            }
            pipe.disconnect();
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        if stop.load(Ordering::Acquire) {
            pipe.disconnect();
            break;
        }
        if let Some(message) = pipe.read_message(stop)
            && !stop.load(Ordering::Acquire)
            && let Some(args) = decode(&message)
            && !args.is_empty()
        {
            let launch = Launch::from_args(args);
            let mut requests = launch.requests();
            requests.insert(0, OsRequest::SecondInstance(launch));
            for request in requests {
                sink.push(request);
            }
        }
        pipe.disconnect();
    }
}

/// Sends `args` to the running instance.
pub(crate) fn forward(args: &[String]) -> Result<(), CoreError> {
    let name = wide(&pipe_name());
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let handle = loop {
        // SAFETY: `name` is a live wide string; the handle is a plain out-param.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match opened {
            Ok(handle) => break handle,
            Err(_) => {
                // The primary may still be creating the pipe right after taking the mutex.
                if std::time::Instant::now() >= deadline {
                    return Err(CoreError::Unavailable("the primary instance is not listening"));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    };
    let message = encode(args);
    if message.len() > MAX_MESSAGE_BYTES {
        // SAFETY: closing the handle opened above, once.
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(CoreError::InvalidArgument("the second-instance message is too large".into()));
    }
    let mut written = 0u32;
    // SAFETY: `handle` is open for writing and `message` outlives the call.
    let ok = unsafe { WriteFile(handle, Some(&message), Some(&mut written), None) };
    // SAFETY: closing the handle opened above, once.
    unsafe {
        let _ = CloseHandle(handle);
    }
    ok.map_err(|error| CoreError::Backend(format!("WriteFile: {error}")))?;
    if written as usize != message.len() {
        return Err(CoreError::Backend("the second-instance pipe wrote a partial message".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_are_the_ones_the_shell_uses() {
        assert_eq!(MUTEX_NAME, "Local\\vyro");
        assert_eq!(PIPE_NAME, "\\\\.\\pipe\\vyro");
        // The mutex must not leak across users, so it has to stay in the Local namespace.
        assert!(MUTEX_NAME.starts_with("Local\\"));
        // Named pipes are global; each session gets its own suffix so two logged-in users
        // (or fast user switching) do not collide on one pipe name.
        assert_eq!(pipe_name_for_session(1), "\\\\.\\pipe\\vyro-1");
        assert_eq!(pipe_name(), pipe_name_for_session(current_session_id()));
        assert_ne!(pipe_name_for_session(1), pipe_name_for_session(2));
    }

    #[test]
    fn the_wire_format_is_shared_with_the_unix_channel() {
        let args = vec!["vyro".to_string(), "ytmd://play/abc".to_string()];
        assert_eq!(decode(&encode(&args)), Some(args));
    }
}
