//! Socket transport and the background worker thread.
//!
//! The worker owns the Discord IPC connection and a [`PresenceMachine`]. Commands
//! (player state, playback signals, shutdown) and socket events (PING, connection
//! closed) arrive on one channel; timers wake it through `recv_timeout`. A reader thread
//! per connection parses incoming frames and reports them back on the same channel, so
//! all writes to the socket happen on the worker thread and can never interleave.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use ytm_core::{PlaybackSignal, PlayerState};

use crate::CLIENT_ID;
use crate::activity::Activity;
use crate::discovery::candidate_paths;
use crate::frame::{
    OPCODE_FRAME, OPCODE_HANDSHAKE, OPCODE_PONG, encode_frame, encode_json_frame, read_frame,
};
use crate::machine::{Action, PresenceMachine, Timings};
use transport::Stream;

/// A clock returning milliseconds since the Unix epoch.
pub(crate) type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Default bound for a single socket/pipe write in production.
pub(crate) const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time `close_connection` waits for a cancelled reader thread to finish before
/// detaching it; normal transports cancel promptly, so this is only a last-resort bound.
const READER_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Transport abstraction so the connection lifecycle (bounded close, reconnect and exit)
/// can be tested with an in-memory peer that never reads or closes on every platform.
trait Connector {
    type Stream: Read + Write + Send + 'static;

    fn connect(path: &Path) -> io::Result<Self::Stream>;
    fn try_clone(stream: &Self::Stream) -> io::Result<Self::Stream>;
    fn shutdown(stream: &Self::Stream);
    fn set_write_timeout(stream: &Self::Stream, timeout: Duration);
}

/// Production transport: Unix domain socket or Windows named pipe.
struct SystemConnector;

impl Connector for SystemConnector {
    type Stream = Stream;

    fn connect(path: &Path) -> io::Result<Self::Stream> {
        transport::connect(path)
    }

    fn try_clone(stream: &Self::Stream) -> io::Result<Self::Stream> {
        transport::try_clone(stream)
    }

    fn shutdown(stream: &Self::Stream) {
        transport::shutdown(stream);
    }

    fn set_write_timeout(stream: &Self::Stream, timeout: Duration) {
        transport::set_write_timeout(stream, timeout);
    }
}

#[cfg(test)]
static LIVE_READER_THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn live_reader_threads() -> usize {
    LIVE_READER_THREADS.load(Ordering::SeqCst)
}

/// Options for one integration instance. Production uses [`RuntimeOptions::default`]'s
/// equivalents from [`crate::DiscordOptions`]; tests shorten the timings, point the
/// discovery at a temporary directory and pin the clock.
#[derive(Clone)]
pub(crate) struct RuntimeOptions {
    pub timings: Timings,
    pub socket_prefix: Option<String>,
    pub pid: u32,
    pub now_ms: Option<Clock>,
    pub write_timeout: Duration,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            timings: Timings::default(),
            socket_prefix: None,
            pid: std::process::id(),
            now_ms: None,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
        }
    }
}

/// Messages handled by the worker thread.
pub(crate) enum Message {
    State(Box<PlayerState>),
    Signal(PlaybackSignal),
    Ping(u64, Value),
    Closed(u64),
    Shutdown,
}

/// A running worker. Dropping the handle without [`WorkerHandle::join`] leaves the worker
/// to finish on its own; [`crate::DiscordPresence`] always shuts down and joins in `disable`.
pub(crate) struct WorkerHandle {
    pub sender: Sender<Message>,
    pub join: JoinHandle<()>,
}

impl WorkerHandle {
    /// Stops the worker and waits for it to release the socket.
    pub fn shutdown(self) {
        let _ = self.sender.send(Message::Shutdown);
        let _ = self.join.join();
    }
}

/// Spawns the worker thread that keeps the Discord presence alive until shutdown.
pub(crate) fn spawn_worker(
    options: RuntimeOptions,
    failed_flag: Arc<AtomicBool>,
) -> io::Result<WorkerHandle> {
    spawn_worker_with::<SystemConnector>(options, failed_flag)
}

fn spawn_worker_with<C: Connector + 'static>(
    options: RuntimeOptions,
    failed_flag: Arc<AtomicBool>,
) -> io::Result<WorkerHandle> {
    let (sender, receiver) = mpsc::channel();
    let thread_sender = sender.clone();
    let join = std::thread::Builder::new()
        .name("ytm-discord".to_string())
        .spawn(move || worker_loop::<C>(options, receiver, thread_sender, failed_flag))?;
    Ok(WorkerHandle { sender, join })
}

fn worker_loop<C: Connector>(
    options: RuntimeOptions,
    receiver: Receiver<Message>,
    sender: Sender<Message>,
    failed_flag: Arc<AtomicBool>,
) {
    let clock: Clock = options.now_ms.clone().unwrap_or_else(|| Arc::new(system_now_ms));
    let mut machine = PresenceMachine::new(options.timings);
    let mut pending: VecDeque<Action> = machine.start().into();
    let mut connection: Option<ActiveConnection<C::Stream>> = None;
    let mut generation: u64 = 0;
    let mut running = true;

    while running {
        while let Some(action) = pending.pop_front() {
            match action {
                Action::Connect => {
                    close_connection::<C>(&mut connection);
                    generation += 1;
                    match open_connection::<C>(&options, &sender, generation) {
                        Ok(conn) => {
                            connection = Some(conn);
                            machine.on_connected();
                        }
                        Err(_) => machine.on_connection_failed(current_ms(&clock)),
                    }
                }
                Action::SetActivity(activity) => {
                    let sent = send_activity::<C>(&options, &mut connection, &activity);
                    if !sent && connection.is_some() {
                        close_connection::<C>(&mut connection);
                        machine.on_connection_failed(current_ms(&clock));
                    }
                }
                Action::ClearActivity => {
                    let sent = send_clear::<C>(&options, &mut connection);
                    if !sent && connection.is_some() {
                        close_connection::<C>(&mut connection);
                        machine.on_connection_failed(current_ms(&clock));
                    }
                }
            }
        }

        let now = current_ms(&clock);
        let fired = machine.on_tick(now);
        if !fired.is_empty() {
            pending.extend(fired);
            failed_flag.store(machine.connection_failed(), Ordering::SeqCst);
            continue;
        }
        failed_flag.store(machine.connection_failed(), Ordering::SeqCst);

        let wait = match machine.next_deadline() {
            Some(deadline) => Duration::from_millis(deadline.saturating_sub(now)),
            None => Duration::from_secs(60),
        };

        match receiver.recv_timeout(wait) {
            Ok(Message::State(state)) => {
                let actions = machine.on_state(current_ms(&clock), &state);
                pending.extend(actions);
            }
            Ok(Message::Signal(signal)) => {
                let actions = machine.on_signal(signal);
                pending.extend(actions);
            }
            Ok(Message::Ping(connection_generation, value)) => {
                if connection.as_ref().is_some_and(|conn| conn.generation == connection_generation)
                    && let Ok(payload) = serde_json::to_vec(&value)
                    && send_frame(&mut connection, OPCODE_PONG, &payload).is_err()
                {
                    close_connection::<C>(&mut connection);
                    machine.on_connection_failed(current_ms(&clock));
                }
            }
            Ok(Message::Closed(connection_generation)) => {
                if connection.as_ref().is_some_and(|conn| conn.generation == connection_generation)
                {
                    close_connection::<C>(&mut connection);
                    machine.on_connection_failed(current_ms(&clock));
                }
            }
            Ok(Message::Shutdown) => running = false,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => running = false,
        }
    }

    close_connection::<C>(&mut connection);
    machine.on_disabled();
    failed_flag.store(false, Ordering::SeqCst);
}

fn current_ms(clock: &Clock) -> u64 {
    clock()
}

fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

struct ActiveConnection<S> {
    generation: u64,
    writer: S,
    reader: Option<JoinHandle<()>>,
    reader_done: Receiver<()>,
}

fn close_connection<C: Connector>(connection: &mut Option<ActiveConnection<C::Stream>>) {
    if let Some(conn) = connection.take() {
        C::shutdown(&conn.writer);
        let ActiveConnection { writer, reader, reader_done, .. } = conn;
        // Drop the writer before joining the reader; on Windows the shared handle stays
        // open through the reader clone, but shutdown/cancel wakes the pending read.
        drop(writer);
        if let Some(reader) = reader {
            let finished = match reader_done.recv_timeout(READER_JOIN_TIMEOUT) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
                Err(RecvTimeoutError::Timeout) => false,
            };
            if finished {
                let _ = reader.join();
            }
        }
    }
}

fn open_connection<C: Connector>(
    options: &RuntimeOptions,
    sender: &Sender<Message>,
    generation: u64,
) -> io::Result<ActiveConnection<C::Stream>> {
    let paths: Vec<PathBuf> = match &options.socket_prefix {
        Some(prefix) => candidate_paths(Some(prefix)),
        None => candidate_paths(None),
    };
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "no Discord IPC socket was found");
    for path in paths {
        match C::connect(&path) {
            Ok(writer) => {
                C::set_write_timeout(&writer, options.write_timeout);
                let handshake = handshake_frame();
                let mut writer = writer;
                if let Err(error) = writer.write_all(&handshake) {
                    last_error = error;
                    continue;
                }
                let _ = writer.flush();
                let reader_stream = match C::try_clone(&writer) {
                    Ok(stream) => stream,
                    Err(error) => {
                        last_error = error;
                        continue;
                    }
                };
                let reader_sender = sender.clone();
                let (done_tx, done_rx) = mpsc::channel();
                match std::thread::Builder::new()
                    .name("ytm-discord-reader".to_string())
                    .spawn(move || reader_loop(reader_stream, reader_sender, generation, done_tx))
                {
                    Ok(join) => {
                        return Ok(ActiveConnection {
                            generation,
                            writer,
                            reader: Some(join),
                            reader_done: done_rx,
                        });
                    }
                    Err(error) => {
                        last_error = io::Error::other(error.to_string());
                        continue;
                    }
                }
            }
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn reader_loop<S: Read>(mut stream: S, sender: Sender<Message>, generation: u64, done: Sender<()>) {
    #[cfg(test)]
    LIVE_READER_THREADS.fetch_add(1, Ordering::SeqCst);
    loop {
        match read_frame(&mut stream) {
            Ok(Some((opcode, payload))) => {
                let Ok(value) = serde_json::from_slice::<Value>(&payload) else {
                    // Invalid JSON is ignored, like the original.
                    continue;
                };
                if opcode == crate::frame::OPCODE_PING {
                    let _ = sender.send(Message::Ping(generation, value));
                }
            }
            Ok(None) | Err(_) => {
                let _ = sender.send(Message::Closed(generation));
                break;
            }
        }
    }
    #[cfg(test)]
    LIVE_READER_THREADS.fetch_sub(1, Ordering::SeqCst);
    let _ = done.send(());
}

fn send_frame<S: Write>(
    connection: &mut Option<ActiveConnection<S>>,
    opcode: i32,
    payload: &[u8],
) -> io::Result<()> {
    let Some(conn) = connection.as_mut() else {
        return Err(io::Error::new(io::ErrorKind::NotConnected, "not connected"));
    };
    conn.writer.write_all(&encode_frame(opcode, payload))?;
    conn.writer.flush()
}

fn send_activity<C: Connector>(
    options: &RuntimeOptions,
    connection: &mut Option<ActiveConnection<C::Stream>>,
    activity: &Activity,
) -> bool {
    if connection.is_none() {
        return true;
    }
    let nonce = random_uuid();
    let payload = activity_payload(options.pid, activity, &nonce);
    send_frame(connection, OPCODE_FRAME, payload.as_bytes()).is_ok()
}

fn send_clear<C: Connector>(
    options: &RuntimeOptions,
    connection: &mut Option<ActiveConnection<C::Stream>>,
) -> bool {
    if connection.is_none() {
        return true;
    }
    let nonce = random_uuid();
    let payload = clear_payload(options.pid, &nonce);
    send_frame(connection, OPCODE_FRAME, payload.as_bytes()).is_ok()
}

fn handshake_frame() -> Vec<u8> {
    #[derive(Serialize)]
    struct Handshake<'a> {
        v: u8,
        client_id: &'a str,
    }
    let json = serde_json::to_string(&Handshake { v: 1, client_id: CLIENT_ID })
        .expect("handshake serialises");
    encode_json_frame(OPCODE_HANDSHAKE, &json)
}

fn activity_payload(pid: u32, activity: &Activity, nonce: &str) -> String {
    #[derive(Serialize)]
    struct Args<'a> {
        pid: u32,
        activity: &'a Activity,
    }
    #[derive(Serialize)]
    struct Frame<'a> {
        cmd: &'static str,
        args: Args<'a>,
        nonce: &'a str,
    }
    serde_json::to_string(&Frame { cmd: "SET_ACTIVITY", args: Args { pid, activity }, nonce })
        .expect("activity frame serialises")
}

fn clear_payload(pid: u32, nonce: &str) -> String {
    #[derive(Serialize)]
    struct Args {
        pid: u32,
    }
    #[derive(Serialize)]
    struct Frame<'a> {
        cmd: &'static str,
        args: Args,
        nonce: &'a str,
    }
    serde_json::to_string(&Frame { cmd: "SET_ACTIVITY", args: Args { pid }, nonce })
        .expect("clear frame serialises")
}

/// A random UUID v4, matching `crypto.randomUUID()` for Discord's `nonce` field.
pub(crate) fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS entropy for Discord nonce");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(unix)]
mod transport {
    use std::io;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Duration;

    pub type Stream = UnixStream;

    pub fn connect(path: &Path) -> io::Result<Stream> {
        UnixStream::connect(path)
    }

    pub fn try_clone(stream: &Stream) -> io::Result<Stream> {
        stream.try_clone()
    }

    pub fn shutdown(stream: &Stream) {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    pub fn set_write_timeout(stream: &Stream, timeout: Duration) {
        let _ = stream.set_write_timeout(Some(timeout));
    }
}

#[cfg(windows)]
mod transport {
    use std::io;
    use std::path::Path;
    use std::time::Duration;

    /// On Windows the Discord IPC endpoint is the named pipe `\\?\pipe\discord-ipc-<n>`.
    /// `NamedPipeClientStream` uses overlapped I/O so reads can be cancelled and writes
    /// have a bounded timeout instead of blocking the worker forever.
    pub type Stream = ytm_os::NamedPipeClientStream;

    pub fn connect(path: &Path) -> io::Result<Stream> {
        Stream::connect(path)
    }

    pub fn try_clone(stream: &Stream) -> io::Result<Stream> {
        Ok(stream.clone())
    }

    pub fn shutdown(stream: &Stream) {
        stream.cancel();
    }

    pub fn set_write_timeout(stream: &Stream, timeout: Duration) {
        stream.set_write_timeout(timeout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_uuids_are_v4_shaped_and_unique() {
        let a = random_uuid();
        let b = random_uuid();
        assert_ne!(a, b);
        let bytes = a.as_bytes();
        assert_eq!(bytes.len(), 36);
        assert_eq!(bytes[8], b'-');
        assert_eq!(bytes[13], b'-');
        assert_eq!(bytes[18], b'-');
        assert_eq!(bytes[23], b'-');
        assert_eq!(bytes[14], b'4');
        assert!(matches!(bytes[19], b'8' | b'9' | b'a' | b'b'));
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
    }

    #[test]
    fn handshake_frame_bytes_are_pinned() {
        let payload = format!("{{\"v\":1,\"client_id\":\"{CLIENT_ID}\"}}");
        let mut expected = Vec::new();
        expected.extend_from_slice(&0i32.to_le_bytes());
        expected.extend_from_slice(&(payload.len() as i32).to_le_bytes());
        expected.extend_from_slice(payload.as_bytes());
        assert_eq!(handshake_frame(), expected);
    }

    #[test]
    fn clear_payload_has_the_original_key_order() {
        let payload = clear_payload(4242, "abc");
        assert_eq!(payload, r#"{"cmd":"SET_ACTIVITY","args":{"pid":4242},"nonce":"abc"}"#);
    }
}

#[cfg(test)]
mod blocked_peer_tests {
    use super::*;
    use std::sync::{Condvar, Mutex};
    use std::time::Instant;
    use ytm_core::{PlayerState, Thumbnail, Track, VideoState};

    static ACCEPTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[derive(Default)]
    struct PeerState {
        writer_dropped: bool,
        buffered: usize,
        write_timeout: Duration,
    }

    struct Shared {
        state: Mutex<PeerState>,
        wake: Condvar,
    }

    #[derive(Clone)]
    struct FakeStream {
        shared: Arc<Shared>,
        is_writer: bool,
    }

    impl FakeStream {
        fn pair() -> (Self, Self) {
            let shared = Arc::new(Shared {
                state: Mutex::new(PeerState {
                    writer_dropped: false,
                    buffered: 0,
                    write_timeout: Duration::from_secs(5),
                }),
                wake: Condvar::new(),
            });
            (
                Self { shared: Arc::clone(&shared), is_writer: true },
                Self { shared, is_writer: false },
            )
        }
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            if self.is_writer {
                let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                state.writer_dropped = true;
                self.shared.wake.notify_all();
            }
        }
    }

    impl Read for FakeStream {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            while !state.writer_dropped {
                state = self.shared.wake.wait(state).unwrap_or_else(|p| p.into_inner());
            }
            Ok(0)
        }
    }

    impl Write for FakeStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            // A peer that never reads: only a tiny handshake fits; later frames fill the
            // simulated pipe buffer and must time out instead of blocking forever.
            const CAPACITY: usize = 64;
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.writer_dropped {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "peer closed"));
            }
            if state.buffered + buf.len() <= CAPACITY {
                state.buffered += buf.len();
                return Ok(buf.len());
            }
            let deadline = Instant::now() + state.write_timeout;
            loop {
                if state.writer_dropped {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "peer closed"));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "peer never reads"));
                }
                let (guard, _) = self
                    .shared
                    .wake
                    .wait_timeout(state, deadline - now)
                    .unwrap_or_else(|p| p.into_inner());
                state = guard;
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FakeConnector;

    impl Connector for FakeConnector {
        type Stream = FakeStream;

        fn connect(_path: &Path) -> io::Result<Self::Stream> {
            ACCEPTED.fetch_add(1, Ordering::SeqCst);
            Ok(FakeStream::pair().0)
        }

        fn try_clone(stream: &Self::Stream) -> io::Result<Self::Stream> {
            Ok(FakeStream { shared: Arc::clone(&stream.shared), is_writer: false })
        }

        fn shutdown(_stream: &Self::Stream) {
            // Deliberately a no-op, like the old Windows transport: close_connection must
            // still be bounded and must not join before dropping the writer.
        }

        fn set_write_timeout(stream: &Self::Stream, timeout: Duration) {
            stream.shared.state.lock().unwrap_or_else(|p| p.into_inner()).write_timeout = timeout;
        }
    }

    fn playing_state(progress: f64) -> PlayerState {
        let mut track = Track::placeholder("vid123");
        track.title = "Song".into();
        track.author = "Artist".into();
        track.channel_id = "UC1".into();
        track.thumbnails = vec![Thumbnail::new("https://img/cover.jpg")];
        track.duration_seconds = 200;
        track.metadata_filled = true;
        PlayerState {
            track_state: VideoState::Playing,
            video_progress: progress,
            track: Some(track),
            ..PlayerState::default()
        }
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        predicate()
    }

    #[test]
    fn peer_that_never_reads_or_closes_keeps_reconnect_and_exit_bounded_without_leaks() {
        let baseline_readers = live_reader_threads();
        let baseline_accepted = ACCEPTED.load(Ordering::SeqCst);
        let failed = Arc::new(AtomicBool::new(false));
        let options = RuntimeOptions {
            timings: Timings {
                debounce: Duration::from_millis(2),
                pause_clear: Duration::from_secs(1),
                retry_delay: Duration::from_millis(5),
                max_retries: 100,
            },
            socket_prefix: Some("blocked-peer".into()),
            pid: 1,
            now_ms: None,
            write_timeout: Duration::from_millis(20),
        };
        let worker = spawn_worker_with::<FakeConnector>(options, Arc::clone(&failed)).unwrap();
        assert!(
            wait_until(
                || ACCEPTED.load(Ordering::SeqCst) > baseline_accepted,
                Duration::from_secs(1)
            ),
            "worker did not connect"
        );

        // Drive enough activity frames to hit the simulated full pipe, trigger a write
        // timeout, close/reconnect and repeat. Old close ordering would hang the worker on
        // the reader join here.
        let mut progress = 0.0;
        let deadline = Instant::now() + Duration::from_secs(3);
        while ACCEPTED.load(Ordering::SeqCst) < baseline_accepted + 3 && Instant::now() < deadline {
            let _ = worker.sender.send(Message::State(Box::new(playing_state(progress))));
            progress += 5.0;
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(
            ACCEPTED.load(Ordering::SeqCst) >= baseline_accepted + 3,
            "worker did not reconnect after timed-out writes"
        );

        // Disable/exit must not block on the peer that never reads or closes.
        let started = Instant::now();
        let (done_tx, done_rx) = mpsc::channel();
        let joiner = std::thread::spawn(move || {
            worker.shutdown();
            let _ = done_tx.send(());
        });
        done_rx.recv_timeout(Duration::from_millis(1500)).expect("shutdown blocked on peer");
        joiner.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(1500), "shutdown took too long");

        // Every connection's reader thread must have exited (no thread leak per reconnect).
        assert!(
            wait_until(|| live_reader_threads() == baseline_readers, Duration::from_millis(500)),
            "reader threads leaked: {} vs baseline {baseline_readers}",
            live_reader_threads()
        );
    }
}
