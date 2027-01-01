//! The framed local IPC socket used by native companions (spec §13.6, F271–F275).
//!
//! Wire format (little-endian `int32`):
//!
//! ```text
//! SELECT_VERSION  [op=1][versionLen][utf8 version]
//! EVENT           [op=2][eventNameLen][payloadLen][eventName][payload]
//! PING            [op=3]
//! PONG            [op=4]
//! HELLO           [op=0]   (declared, unhandled by the original; ignored here)
//! ```
//!
//! The only accepted version is `v1`; selecting it pushes the current state as an
//! `EVENT` frame named `state-update` immediately, and every later player-state change
//! is written to every client that selected a version. A client that does not send
//! `PING` within one heartbeat interval of the next tick is disconnected.
//!
//! The original treated each `data` chunk as exactly one frame. This implementation
//! buffers and parses a proper byte stream (partial frames wait for more bytes and
//! several frames in one read are all handled); anything it cannot frame — a
//! non-positive or oversized version length, invalid UTF-8, an inbound `EVENT`, an
//! unknown opcode, a truncated frame or a buffer over [`IPC_MAX_BUFFER`](crate::config)
//! — is malformed and closes the connection; the old server likewise destroyed
//! the socket when parsing threw an exception.
//!
//! On Unix the socket lives at [`default_ipc_path`](crate::default_ipc_path) (overridable
//! through [`CompanionConfig::ipc_path`](crate::CompanionConfig::ipc_path)); a stale
//! file is unlinked first. On Windows it is the named pipe `\\?\pipe\ytmdesktop-ipc`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::config::{
    IPC_CLIENT_QUEUE_CAPACITY, IPC_MAX_BUFFER, IPC_MAX_CLIENTS, IPC_SOCKET_NAME, IPC_VERSIONS,
    IPC_WRITE_TIMEOUT,
};
use crate::server::Core;
use crate::state::transform_player_state;

/// `IpcOpcode.HELLO`: declared by the original, never handled.
pub const OPCODE_HELLO: i32 = 0;
/// `IpcOpcode.SELECT_VERSION`.
pub const OPCODE_SELECT_VERSION: i32 = 1;
/// `IpcOpcode.EVENT`.
pub const OPCODE_EVENT: i32 = 2;
/// `IpcOpcode.PING`.
pub const OPCODE_PING: i32 = 3;
/// `IpcOpcode.PONG`.
pub const OPCODE_PONG: i32 = 4;

/// The only event name the IPC socket ever carries.
pub const EVENT_STATE_UPDATE: &str = "state-update";

/// Builds an `EVENT` frame: `[2][nameLen][payloadLen][name][payload]`.
pub fn event_frame(event_name: &str, payload: &str) -> Vec<u8> {
    let name = event_name.as_bytes();
    let payload = payload.as_bytes();
    let mut frame = Vec::with_capacity(12 + name.len() + payload.len());
    frame.extend_from_slice(&OPCODE_EVENT.to_le_bytes());
    frame.extend_from_slice(&(name.len() as i32).to_le_bytes());
    frame.extend_from_slice(&(payload.len() as i32).to_le_bytes());
    frame.extend_from_slice(name);
    frame.extend_from_slice(payload);
    frame
}

/// Builds a four-byte `PONG` frame.
pub fn pong_frame() -> Vec<u8> {
    OPCODE_PONG.to_le_bytes().to_vec()
}

/// Builds a `SELECT_VERSION` frame (clients use this; tests use it too).
pub fn select_version_frame(version: &str) -> Vec<u8> {
    let bytes = version.as_bytes();
    let mut frame = Vec::with_capacity(8 + bytes.len());
    frame.extend_from_slice(&OPCODE_SELECT_VERSION.to_le_bytes());
    frame.extend_from_slice(&(bytes.len() as i32).to_le_bytes());
    frame.extend_from_slice(bytes);
    frame
}

/// Builds a `PING` frame.
pub fn ping_frame() -> Vec<u8> {
    OPCODE_PING.to_le_bytes().to_vec()
}

/// One parsed inbound frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Inbound {
    /// `HELLO` (ignored).
    Hello,
    /// `SELECT_VERSION` with the requested version.
    SelectVersion(String),
    /// `PING` (answer with `PONG`).
    Ping,
}

/// Result of parsing one frame out of the read buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Parsed {
    /// A complete frame; the number of bytes it occupied.
    Frame(Inbound, usize),
    /// More bytes are needed.
    Incomplete,
    /// The bytes cannot be framed; the connection must be destroyed.
    Malformed,
}

/// Parses at most one inbound frame from `buffer`.
pub(crate) fn parse_inbound(buffer: &[u8]) -> Parsed {
    if buffer.len() > IPC_MAX_BUFFER {
        return Parsed::Malformed;
    }
    if buffer.len() < 4 {
        return Parsed::Incomplete;
    }
    let op = i32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
    match op {
        OPCODE_HELLO => Parsed::Frame(Inbound::Hello, 4),
        OPCODE_PING => Parsed::Frame(Inbound::Ping, 4),
        OPCODE_SELECT_VERSION => {
            if buffer.len() < 8 {
                return Parsed::Incomplete;
            }
            let length = i32::from_le_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]);
            if !(0..=255).contains(&length) {
                return Parsed::Malformed;
            }
            let length = length as usize;
            let end = 8 + length;
            if buffer.len() < end {
                return Parsed::Incomplete;
            }
            let Ok(version) = std::str::from_utf8(&buffer[8..end]) else {
                return Parsed::Malformed;
            };
            Parsed::Frame(Inbound::SelectVersion(version.to_string()), end)
        }
        // Inbound EVENT frames and unknown opcodes have no length prefix we can trust.
        _ => Parsed::Malformed,
    }
}

/// Shared registry of connected IPC clients.
#[derive(Debug, Default)]
pub(crate) struct IpcHub {
    next_id: AtomicU64,
    clients: Mutex<Vec<ClientHandle>>,
}

#[derive(Debug)]
struct ClientHandle {
    id: u64,
    version: Arc<Mutex<Option<String>>>,
    tx: mpsc::Sender<Vec<u8>>,
}

impl IpcHub {
    /// Registers a connected client; returns its id and version slot, or `None` when
    /// the connection limit is already reached.
    fn register(&self, tx: mpsc::Sender<Vec<u8>>) -> Option<(u64, Arc<Mutex<Option<String>>>)> {
        let mut clients = self.clients.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if clients.len() >= IPC_MAX_CLIENTS {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let version = Arc::new(Mutex::new(None));
        clients.push(ClientHandle { id, version: Arc::clone(&version), tx });
        Some((id, version))
    }

    fn unregister(&self, id: u64) {
        self.clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|client| client.id != id);
    }

    /// Sends one `state-update` frame to every client that selected a version.
    ///
    /// A client whose bounded queue is full (a slow reader) is removed and disconnected;
    /// the queue is never allowed to grow without bound.
    pub(crate) fn broadcast_state(&self, payload: &str) {
        let frame = event_frame(EVENT_STATE_UPDATE, payload);
        let mut clients = self.clients.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        clients.retain(|client| {
            let selected =
                client.version.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_some();
            if selected { client.tx.try_send(frame.clone()).is_ok() } else { true }
        });
    }
}

/// Accepts framed IPC connections until the task is aborted.
#[cfg(unix)]
pub(crate) async fn serve(
    listener: tokio::net::UnixListener,
    hub: Arc<IpcHub>,
    core: Arc<Core>,
) -> std::io::Result<()> {
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            result = listener.accept() => {
                let (stream, _addr) = result?;
                let hub = Arc::clone(&hub);
                let core = Arc::clone(&core);
                tasks.spawn(async move {
                    handle_connection(stream, hub, core).await;
                });
            }
            // Reap finished connections even when no new connection arrives.
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
}

/// Binds the Unix domain socket, unlinking a stale file first (F271).
#[cfg(unix)]
pub(crate) fn bind_unix(path: &std::path::Path) -> std::io::Result<tokio::net::UnixListener> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("IPC socket directory {} does not exist", parent.display()),
        ));
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
    }
    Ok(listener)
}

/// Removes the Unix socket file on shutdown.
#[cfg(unix)]
pub(crate) fn remove_unix(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
}

/// Windows: binds the named pipe server and returns the first instance.
#[cfg(windows)]
pub(crate) struct PipeListener {
    path: std::path::PathBuf,
    first: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(windows)]
pub(crate) fn bind_pipe(path: &std::path::Path) -> std::io::Result<PipeListener> {
    // Every instance, including this first one, must use the owner-only explicit-user-SID
    // DACL with remote-client rejection; `first_pipe_instance` keeps a second server from
    // racing for the same pipe name.
    let first = ytm_os::create_private_named_pipe_server(path.as_os_str(), true)?;
    Ok(PipeListener { path: path.to_path_buf(), first })
}

/// Windows: accepts framed IPC connections until the task is aborted.
#[cfg(windows)]
pub(crate) async fn serve(
    listener: PipeListener,
    hub: Arc<IpcHub>,
    core: Arc<Core>,
) -> std::io::Result<()> {
    let mut tasks = tokio::task::JoinSet::new();
    let mut instance = listener.first;
    loop {
        tokio::select! {
            result = instance.connect() => {
                result?;
                let connected = instance;
                instance = ytm_os::create_private_named_pipe_server(
                    listener.path.as_os_str(),
                    false,
                )?;
                let hub = Arc::clone(&hub);
                let core = Arc::clone(&core);
                tasks.spawn(async move {
                    handle_connection(connected, hub, core).await;
                });
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
}

/// One framed IPC connection: frame in, frame out, plus the 30 s heartbeat.
async fn handle_connection<S>(stream: S, hub: Arc<IpcHub>, core: Arc<Core>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(IPC_CLIENT_QUEUE_CAPACITY);
    let Some((id, version)) = hub.register(tx.clone()) else {
        // Connection limit reached: close immediately rather than growing descriptors.
        let _ = writer.shutdown().await;
        return;
    };
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            match tokio::time::timeout(IPC_WRITE_TIMEOUT, writer.write_all(&frame)).await {
                Ok(Ok(())) => {}
                _ => break,
            }
        }
        let _ = writer.shutdown().await;
    });

    let heartbeat = core.config.ipc_heartbeat_interval;
    let mut tick = Box::pin(tokio::time::sleep_until(tokio::time::Instant::now() + heartbeat));
    let mut heartbeated = true;
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 512];
    let mut selected: Option<String> = None;
    let mut alive = true;

    while alive {
        let read = tokio::select! {
            result = reader.read(&mut chunk) => result,
            _ = &mut tick => {
                if !heartbeated {
                    break;
                }
                heartbeated = false;
                tick.as_mut().reset(tokio::time::Instant::now() + heartbeat);
                continue;
            }
        };
        let Ok(read) = read else { break };
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        while alive {
            match parse_inbound(&buffer) {
                Parsed::Incomplete => break,
                Parsed::Malformed => {
                    alive = false;
                }
                Parsed::Frame(input, consumed) => {
                    buffer.drain(..consumed);
                    match input {
                        Inbound::Hello => {}
                        Inbound::Ping => {
                            heartbeated = true;
                            if tx.try_send(pong_frame()).is_err() {
                                alive = false;
                            }
                        }
                        Inbound::SelectVersion(requested) => {
                            if selected.is_some() || !IPC_VERSIONS.contains(&requested.as_str()) {
                                alive = false;
                                break;
                            }
                            selected = Some(requested.clone());
                            *version.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                Some(requested);
                            let payload = {
                                let state = core.backend.state();
                                serde_json::to_string(&transform_player_state(&state))
                                    .unwrap_or_else(|_| "null".to_string())
                            };
                            if tx.try_send(event_frame(EVENT_STATE_UPDATE, &payload)).is_err() {
                                alive = false;
                            }
                        }
                    }
                }
            }
        }
    }

    drop(tx);
    hub.unregister(id);
    writer_task.abort();
    let _ = writer_task.await;
}

/// The Unix socket file name used when only a directory is known.
pub fn socket_path_in(directory: &std::path::Path) -> std::path::PathBuf {
    directory.join(IPC_SOCKET_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opcodes_are_pinned() {
        assert_eq!(OPCODE_HELLO, 0);
        assert_eq!(OPCODE_SELECT_VERSION, 1);
        assert_eq!(OPCODE_EVENT, 2);
        assert_eq!(OPCODE_PING, 3);
        assert_eq!(OPCODE_PONG, 4);
        assert_eq!(EVENT_STATE_UPDATE, "state-update");
    }

    #[test]
    fn event_frame_layout() {
        let frame = event_frame("state-update", "{\"a\":1}");
        assert_eq!(&frame[0..4], &2i32.to_le_bytes());
        assert_eq!(&frame[4..8], &12i32.to_le_bytes());
        assert_eq!(&frame[8..12], &7i32.to_le_bytes());
        assert_eq!(&frame[12..24], b"state-update");
        assert_eq!(&frame[24..], b"{\"a\":1}");
        assert_eq!(pong_frame(), 4i32.to_le_bytes());
        assert_eq!(ping_frame(), 3i32.to_le_bytes());
        assert_eq!(&select_version_frame("v1")[0..4], &1i32.to_le_bytes());
        assert_eq!(&select_version_frame("v1")[4..8], &2i32.to_le_bytes());
        assert_eq!(&select_version_frame("v1")[8..], b"v1");
    }

    #[test]
    fn inbound_parsing_handles_partial_and_multiple_frames() {
        assert_eq!(parse_inbound(&[]), Parsed::Incomplete);
        assert_eq!(parse_inbound(&[1, 0]), Parsed::Incomplete);
        assert_eq!(parse_inbound(&ping_frame()), Parsed::Frame(Inbound::Ping, 4));
        assert_eq!(parse_inbound(&[0, 0, 0, 0]), Parsed::Frame(Inbound::Hello, 4));

        let frame = select_version_frame("v1");
        assert_eq!(parse_inbound(&frame[..7]), Parsed::Incomplete);
        assert_eq!(
            parse_inbound(&frame),
            Parsed::Frame(Inbound::SelectVersion("v1".into()), frame.len())
        );
        // Extra bytes after the version frame are not part of this frame.
        let mut two = select_version_frame("v1");
        two.extend_from_slice(&ping_frame());
        assert_eq!(
            parse_inbound(&two),
            Parsed::Frame(Inbound::SelectVersion("v1".into()), frame.len())
        );
    }

    #[test]
    fn malformed_frames_are_rejected() {
        // Version length above 255 is the oversized frame case.
        let mut oversized = OPCODE_SELECT_VERSION.to_le_bytes().to_vec();
        oversized.extend_from_slice(&256i32.to_le_bytes());
        assert_eq!(parse_inbound(&oversized), Parsed::Malformed);
        let mut huge = OPCODE_SELECT_VERSION.to_le_bytes().to_vec();
        huge.extend_from_slice(&i32::MAX.to_le_bytes());
        assert_eq!(parse_inbound(&huge), Parsed::Malformed);
        let mut negative = OPCODE_SELECT_VERSION.to_le_bytes().to_vec();
        negative.extend_from_slice(&(-1i32).to_le_bytes());
        assert_eq!(parse_inbound(&negative), Parsed::Malformed);
        // Inbound EVENT frames are not part of the client-to-server direction.
        assert_eq!(parse_inbound(&event_frame("state-update", "{}")), Parsed::Malformed);
        assert_eq!(parse_inbound(&[9, 0, 0, 0]), Parsed::Malformed);
        // Invalid UTF-8 in the version.
        let mut invalid = OPCODE_SELECT_VERSION.to_le_bytes().to_vec();
        invalid.extend_from_slice(&2i32.to_le_bytes());
        invalid.extend_from_slice(&[0xff, 0xfe]);
        assert_eq!(parse_inbound(&invalid), Parsed::Malformed);
        // A buffer past the cap is malformed rather than buffered forever.
        assert_eq!(parse_inbound(&vec![1u8; IPC_MAX_BUFFER + 1]), Parsed::Malformed);
    }
}
