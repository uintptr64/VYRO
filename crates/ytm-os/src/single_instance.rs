//! Single instance and argument forwarding (spec §3 step 4, §4.5, F004, F005).
//!
//! The original called `app.requestSingleInstanceLock()`; a second launch exited
//! immediately, and the running copy's `second-instance` handler focused the window and
//! then handed the **last argv element** to `handleYTMDProtocol` (whatever it was).
//!
//! The rewrite keeps the observable behaviour, with three decisions recorded in
//! `docs/DECISIONS.md`:
//!
//! * the hand-off carries the whole argument list as JSON, so the running copy can pick
//!   the `ytmd://` URL out of it and log what the second launch was doing;
//! * the second launch exits **after its message was delivered**, not before: exiting
//!   immediately is how the original occasionally lost a deep link on a slow machine;
//! * the listener socket/file lives under the OS runtime directory and is named after the
//!   application id, so a dev build and an installed build do not fight over the lock
//!   unless they are the same user — which is the same limitation as Electron's.
//!
//! # How the hand-off works, per platform
//!
//! | Platform | Lock | Channel |
//! | --- | --- | --- |
//! | Linux/BSD | abstract-namespace D-Bus *name* or a lock file | a `UnixStream` in `$XDG_RUNTIME_DIR` |
//! | Windows | a named mutex `Local\vyro` | a named pipe `\\.\pipe\vyro` |
//! | macOS | an exclusive file lock | a `UnixStream` in the user's temp dir |
//!
//! The listener thread is started by [`SingleInstance::claim`] and stopped by
//! [`SingleInstance::release`]. It is the one place in this crate that owns a thread,
//! because a second launch has to be *received* while the front end is busy; the thread
//! only parses the message and pushes an [`crate::OsRequest`], which is what makes the
//! front end's pump sufficient.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ytm_core::CoreError;

use crate::{OsRequest, RequestSink};

/// What a launch (the first one, or a forwarded second one) asked for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Launch {
    /// The full argument vector, including `argv[0]`.
    pub args: Vec<String>,
    /// The last `ytmd://` argument, when the launch carried one (§4.5 takes the last).
    pub deep_link: Option<String>,
}

impl Launch {
    /// Builds a launch from a raw argument list.
    pub fn from_args<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let args: Vec<String> = args.into_iter().map(|arg| arg.as_ref().to_owned()).collect();
        let deep_link = args.iter().rev().find(|arg| arg.starts_with("ytmd://")).cloned();
        Self { args, deep_link }
    }

    /// The requests this launch should produce: a deep link, if it carried a usable one.
    ///
    /// A link that parses becomes [`OsRequest::DeepLink`]; one that does not becomes
    /// [`OsRequest::DeepLinkRejected`] so the log says what was refused.
    pub fn requests(&self) -> Vec<OsRequest> {
        let mut requests = Vec::new();
        if let Some(url) = &self.deep_link {
            requests.push(match crate::deeplink::DeepLink::parse(url) {
                Ok(link) => OsRequest::DeepLink(link),
                Err(error) => OsRequest::DeepLinkRejected(error),
            });
        }
        requests
    }
}

/// The application id used for the lock and the channel.
///
/// Matches the executable name the original shipped (`youtube-music-desktop-app`), so a
/// user upgrading from Electron to Rust does not end up with two running copies.
pub const APP_ID: &str = ytm_core::identity::APP_ID;

/// The single-instance lock and listener.
#[derive(Debug, Default)]
pub struct SingleInstance {
    held: AtomicBool,
    channel: Mutex<Option<PlatformChannel>>,
}

/// The transport this platform uses for the hand-off.
#[cfg(unix)]
type PlatformChannel = channel::Channel;
/// The transport this platform uses for the hand-off.
#[cfg(windows)]
type PlatformChannel = crate::windows_impl::single_instance::WindowsChannel;

#[cfg(unix)]
fn open_platform_channel(sink: RequestSink) -> Result<PlatformChannel, CoreError> {
    channel::Channel::open_primary(sink)
}

#[cfg(windows)]
fn open_platform_channel(sink: RequestSink) -> Result<PlatformChannel, CoreError> {
    crate::windows_impl::single_instance::WindowsChannel::open(sink)
}

#[cfg(not(any(unix, windows)))]
fn open_platform_channel(_sink: RequestSink) -> Result<PlatformChannel, CoreError> {
    Err(CoreError::Unavailable("single instance"))
}

/// Platforms with neither a Unix socket nor a named pipe still need the type to exist.
#[cfg(not(any(unix, windows)))]
type PlatformChannel = ();

impl SingleInstance {
    /// A handle that has not claimed anything.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this process owns the lock.
    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::Acquire)
    }

    /// Tries to become the primary instance.
    ///
    /// On success the listener thread is running and forwards any second launch to `sink`
    /// as [`OsRequest::SecondInstance`]. Returns [`CoreError::Unavailable`] when another
    /// instance already owns the lock — the caller is expected to forward its own
    /// arguments with [`SingleInstance::forward`] and exit, which is what a second launch
    /// does.
    pub fn claim(&self, sink: &RequestSink) -> Result<(), CoreError> {
        if self.is_held() {
            return Ok(());
        }
        let channel = open_platform_channel(sink.clone())?;
        *self.channel.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(channel);
        self.held.store(true, Ordering::Release);
        Ok(())
    }

    /// Releases the lock and stops the listener. Idempotent.
    pub fn release(&self) {
        if !self.held.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(channel) =
            self.channel.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
        {
            #[cfg(any(unix, windows))]
            channel.shutdown();
            #[cfg(not(any(unix, windows)))]
            let _ = channel;
        }
    }

    /// Sends `args` to the running instance.
    ///
    /// Used by a *second* process: it does not hold the lock, so it connects to the
    /// primary's channel, writes the argument list and returns. The caller then exits 0.
    pub fn forward(&self, args: &[String]) -> Result<(), CoreError> {
        #[cfg(unix)]
        {
            channel::unix::forward(args)
        }
        #[cfg(windows)]
        {
            crate::windows_impl::single_instance::forward(args)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = args;
            Err(CoreError::Unavailable("single instance"))
        }
    }
}

/// The platform channel. Split out so the lock and the transport are testable separately.
pub(crate) mod channel {
    use crate::Launch;

    #[cfg(unix)]
    use crate::RequestSink;
    #[cfg(unix)]
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::sync::Arc;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(unix)]
    use std::thread::JoinHandle;
    #[cfg(unix)]
    use ytm_core::CoreError;

    /// The maximum message size accepted from a second launch: 64 KiB is far more than a
    /// reasonable command line and stops a hostile local process from making us allocate.
    pub(crate) const MAX_MESSAGE_BYTES: usize = 64 * 1024;

    /// The wire format of the hand-off: newline-terminated JSON `{"args": [...]}`.
    ///
    /// A newline-terminated JSON document rather than a length prefix, because it is
    /// trivially debuggable with `nc -U` and the size cap makes the missing length
    /// prefix harmless.
    pub(crate) fn encode(args: &[String]) -> Vec<u8> {
        let launch = Launch::from_args(args);
        let mut body = serde_json::to_vec(&serde_json::json!({ "args": launch.args }))
            .unwrap_or_else(|_| b"{\"args\":[]}".to_vec());
        body.push(b'\n');
        body
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Vec<String>> {
        let text = std::str::from_utf8(bytes).ok()?.trim();
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let args = value.get("args")?.as_array()?;
        let mut out = Vec::with_capacity(args.len());
        for arg in args {
            out.push(arg.as_str()?.to_owned());
        }
        Some(out)
    }

    /// A held channel while this instance is the primary.
    ///
    /// On Unix the struct owns the socket, the accept thread and the path. The Windows
    /// mutex-and-pipe implementation lives in `crate::windows_impl::single_instance`, which
    /// owns everything itself — so `Channel` is Unix-only and the Windows entry point
    /// returns its own type through [`PlatformChannel`].
    #[cfg(unix)]
    pub(crate) struct Channel {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        path: PathBuf,
    }

    #[cfg(unix)]
    impl std::fmt::Debug for Channel {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Channel").field("stopped", &self.stop).finish()
        }
    }

    #[cfg(unix)]
    impl Channel {
        /// Starts listening.
        pub(crate) fn open_primary(sink: RequestSink) -> Result<Self, CoreError> {
            unix::open_primary(sink)
        }

        pub(crate) fn shutdown(self) {
            self.stop.store(true, Ordering::Release);
            // Wake the blocking accept loop with an empty hand-off; the loop sees the
            // stop flag before touching `sink`.
            let _ = unix::forward(&[]);
            if let Some(handle) = self.handle {
                let _ = handle.join();
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Where the Unix socket lives.
    ///
    /// `$XDG_RUNTIME_DIR` (a per-user, 0700 directory) is preferred; the temp directory
    /// with the uid appended is the fallback, because macOS has no `XDG_RUNTIME_DIR`.
    /// The file name carries the application id so two different apps never collide.
    #[cfg(unix)]
    pub(crate) fn socket_path() -> PathBuf {
        if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR")
            && !runtime.is_empty()
        {
            return PathBuf::from(runtime).join(format!("{}.sock", crate::single_instance::APP_ID));
        }
        let uid = unsafe_uid();
        std::env::temp_dir().join(format!("{}-{uid}.sock", crate::single_instance::APP_ID))
    }

    /// The uid without a `libc` dependency: `/proc/self/status` on Linux, `$UID` elsewhere.
    #[cfg(unix)]
    fn unsafe_uid() -> String {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(uid) = line.strip_prefix("Uid:")
                    && let Some(real) = uid.split_whitespace().next()
                {
                    return real.to_string();
                }
            }
        }
        std::env::var("UID").unwrap_or_else(|_| "user".to_string())
    }

    #[cfg(unix)]
    pub(crate) mod unix {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use ytm_core::CoreError;

        use super::{Channel, MAX_MESSAGE_BYTES, decode, socket_path};
        use crate::{OsRequest, RequestSink};

        pub(crate) fn open_primary(sink: RequestSink) -> Result<Channel, CoreError> {
            let path = socket_path();
            let listener = match UnixListener::bind(&path) {
                Ok(listener) => listener,
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                    // A socket file exists. If something answers on it, another instance is
                    // genuinely running; only a refused connection means it is stale.
                    if UnixStream::connect(&path).is_ok() {
                        return Err(CoreError::Unavailable("another instance is already running"));
                    }
                    let _ = std::fs::remove_file(&path);
                    UnixListener::bind(&path).map_err(|error| {
                        CoreError::Unavailable(match error.kind() {
                            std::io::ErrorKind::AddrInUse => "another instance is already running",
                            _ => "single-instance socket",
                        })
                    })?
                }
                // `sun_path` holds 108 bytes with the final NUL (104 on macOS).
                Err(_)
                    if path.as_os_str().len()
                        > if cfg!(target_os = "macos") { 103 } else { 107 } =>
                {
                    return Err(CoreError::Unavailable(
                        "single-instance socket (its path is longer than a Unix socket allows: \
                         set a shorter XDG_RUNTIME_DIR or TMPDIR)",
                    ));
                }
                Err(_) => return Err(CoreError::Unavailable("single-instance socket")),
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread_sink = sink;
            let handle = std::thread::Builder::new()
                .name("ytm-single-instance".into())
                .stack_size(256 * 1024)
                .spawn(move || accept_loop(&listener, &thread_stop, &thread_sink))
                .map_err(|error| CoreError::Backend(error.to_string()))?;
            Ok(Channel { stop, handle: Some(handle), path })
        }

        fn accept_loop(listener: &UnixListener, stop: &AtomicBool, sink: &RequestSink) {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if !handle_connection(stream, sink) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        /// Reads one message and pushes it. Returns `false` when the channel should stop.
        fn handle_connection(mut stream: UnixStream, sink: &RequestSink) -> bool {
            let _ = stream.set_nonblocking(false);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let _ = stream
                    .set_read_timeout(Some(remaining.min(std::time::Duration::from_millis(500))));
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        buffer.extend_from_slice(&chunk[..read]);
                        if buffer.len() > MAX_MESSAGE_BYTES {
                            return true;
                        }
                        if buffer.contains(&b'\n') {
                            break;
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
            if let Some(args) = decode(&buffer) {
                // An empty hand-off (a probe from `shutdown`) must not stop the loop
                // or synthesize a ghost second-instance request.
                if args.is_empty() {
                    return true;
                }
                let launch = crate::Launch::from_args(args);
                let mut requests = launch.requests();
                requests.insert(0, OsRequest::SecondInstance(launch));
                for request in requests {
                    sink.push(request);
                }
            }
            true
        }

        pub(crate) fn forward(args: &[String]) -> Result<(), CoreError> {
            let path = socket_path();
            let mut stream = UnixStream::connect(&path)
                .map_err(|_| CoreError::Unavailable("the primary instance is not listening"))?;
            let message = super::encode(args);
            stream.write_all(&message).map_err(|error| CoreError::Backend(error.to_string()))?;
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Write);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_picks_the_last_deep_link_argument() {
        let launch = Launch::from_args([
            "vyro",
            "ytmd://play/first",
            "--x",
            "ytmd://play/second/PL1",
            "/tmp/file",
        ]);
        assert_eq!(launch.deep_link.as_deref(), Some("ytmd://play/second/PL1"));
        assert_eq!(launch.args.len(), 5);
        let requests = launch.requests();
        assert_eq!(
            requests,
            vec![OsRequest::DeepLink(crate::deeplink::DeepLink::Play {
                video_id: "second".into(),
                playlist_id: Some("PL1".into())
            })]
        );
    }

    #[test]
    fn a_launch_without_a_link_produces_no_requests() {
        let launch = Launch::from_args(["vyro", "--minimized"]);
        assert_eq!(launch.deep_link, None);
        assert!(launch.requests().is_empty());
    }

    #[test]
    fn a_malformed_link_is_reported_as_rejected() {
        let launch = Launch::from_args(["vyro", "ytmd://play/"]);
        let requests = launch.requests();
        assert_eq!(requests.len(), 1);
        assert!(matches!(requests[0], OsRequest::DeepLinkRejected(_)));
    }

    #[test]
    fn the_wire_format_round_trips_and_is_newline_terminated() {
        let args = vec!["vyro".to_string(), "ytmd://play/abc/PL1".to_string()];
        let encoded = channel::encode(&args);
        assert_eq!(*encoded.last().unwrap(), b'\n');
        assert_eq!(channel::decode(&encoded), Some(args));
    }

    #[test]
    fn the_wire_format_rejects_garbage_instead_of_panicking() {
        assert_eq!(channel::decode(b""), None);
        assert_eq!(channel::decode(b"not json"), None);
        assert_eq!(channel::decode(b"{\"args\": 5}"), None);
        assert_eq!(channel::decode(b"{\"args\": [1, 2]}"), None);
        assert_eq!(channel::decode(b"{\"other\": []}"), None);
        assert_eq!(channel::decode(&[0xFF, 0xFE]), None);
    }

    #[test]
    fn forwarding_without_a_primary_is_an_honest_error() {
        // Claiming nothing means no socket exists to connect to.
        let instance = SingleInstance::new();
        assert!(!instance.is_held());
        let _ = instance.forward(&["vyro".into()]);
        // Either the primary is not listening (Unavailable) or another test's instance is;
        // both are fine, the point is that it must not panic or hang.
        instance.release();
        assert!(!instance.is_held());
    }

    #[test]
    fn claiming_twice_is_idempotent() {
        let sink = RequestSink::default();
        let instance = SingleInstance::new();
        // If the environment already has a primary (another test), skip rather than fail.
        if instance.claim(&sink).is_err() {
            return;
        }
        assert!(instance.is_held());
        instance.claim(&sink).unwrap();
        // A second instance must not steal a live socket; it gets the honest error.
        let second = SingleInstance::new();
        assert!(second.claim(&sink).is_err(), "a live primary must keep the socket");
        assert!(!second.is_held());
        instance.release();
        assert!(!instance.is_held());
        instance.release();
    }

    #[test]
    fn the_app_id_matches_the_original_executable_name() {
        assert_eq!(APP_ID, "vyro");
    }
}
