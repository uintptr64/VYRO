//! Lifecycle of the companion server: the separate runtime thread, its resources and
//! the idempotent enable/disable state machine (F238, F269, F278).
//!
//! `enable` starts one dedicated multi-threaded Tokio runtime on a helper thread and
//! returns immediately; startup (the HTTP listener `0.0.0.0:9863` by default, the
//! framed IPC socket, Socket.IO, the event bridge and mDNS) is reported through
//! [`CompanionServer::status`]. `disable` signals the runtime, cancels a startup in
//! progress, closes Socket.IO and the listeners, joins the thread and only then
//! returns, so the port and the IPC path are free again for the next `enable`. Both
//! are serialised by a mutex and are no-ops when already in the requested state.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use axum::serve::ListenerExt;
use serde::Serialize;
use socketioxide::SocketIo;
use socketioxide::extract::{SocketRef, TryData};
use socketioxide::handler::ConnectHandler;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot, watch};
use ytm_core::backend::SharedBackend;
use ytm_core::{BoxFuture, CoreError, Event, Integration, Subscription};
use ytm_store::{Secrets, SettingsStore};

use crate::auth::{Authorizer, CodeStore, DenyAllAuthorizer, valid_token_ids, validate_token};
use crate::config::CompanionConfig;
use crate::errors::ApiError;
use crate::ipc::IpcHub;
use crate::ratelimit::RateLimiter;
use crate::state::{Playlist, transform_player_state};

/// Supplies the playlists for `GET /api/v1/playlists`.
///
/// The original asked the YouTube Music page (`getPlaylists` invoke on the
/// `RemoteControl` ProtectedAPI), which the core backend contract does not expose, so
/// the app injects this instead. Errors are rendered as `YOUTUBE_MUSIC_TIME_OUT`
/// (504) exactly like a failed or timed-out page invoke.
pub trait PlaylistSource: Send + Sync {
    /// Fetches the user's playlists.
    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, CoreError>>;
}

/// Default playlist source: always unavailable (`504 YOUTUBE_MUSIC_TIME_OUT`).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct UnavailablePlaylists;

impl PlaylistSource for UnavailablePlaylists {
    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, CoreError>> {
        Box::pin(async { Err(CoreError::Unavailable("YouTube Music playlists")) })
    }
}

/// The authorization window state (`memoryStore.companionServerAuthWindowEnabled`)
/// plus its 5 minute auto-disable timer (F263).
pub(crate) struct AuthWindow {
    flags: Arc<AuthFlags>,
    tx: std_mpsc::Sender<TimerMessage>,
    receiver: Mutex<Option<std_mpsc::Receiver<TimerMessage>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

struct AuthFlags {
    enabled: AtomicBool,
    generation: AtomicU64,
}

enum TimerMessage {
    Arm(Duration, u64),
    Disarm,
    Shutdown,
}

impl AuthWindow {
    pub(crate) fn new() -> Arc<Self> {
        let flags =
            Arc::new(AuthFlags { enabled: AtomicBool::new(false), generation: AtomicU64::new(0) });
        let (tx, rx) = std_mpsc::channel::<TimerMessage>();
        Arc::new(Self { flags, tx, receiver: Mutex::new(Some(rx)), thread: Mutex::new(None) })
    }

    /// Starts the timer thread on first use; the window is disabled by default,
    /// so the common launch path keeps no extra thread.
    fn ensure_timer(&self) {
        let mut thread = self.thread.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if thread.is_some() {
            return;
        }
        let Some(rx) = self.receiver.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
        else {
            return;
        };
        let flags = Arc::clone(&self.flags);
        if let Ok(handle) = std::thread::Builder::new()
            .name("ytm-companion-auth-timer".into())
            .stack_size(256 * 1024)
            .spawn(move || timer_loop(flags, rx))
        {
            *thread = Some(handle);
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.flags.enabled.load(Ordering::SeqCst)
    }

    /// Sets the flag; enabling arms the auto-disable timer, disabling cancels it.
    pub(crate) fn set(&self, enabled: bool, auto_disable: Duration) {
        if enabled {
            self.ensure_timer();
            let generation = self.flags.generation.fetch_add(1, Ordering::SeqCst) + 1;
            self.flags.enabled.store(true, Ordering::SeqCst);
            let _ = self.tx.send(TimerMessage::Arm(auto_disable, generation));
        } else {
            self.flags.generation.fetch_add(1, Ordering::SeqCst);
            self.flags.enabled.store(false, Ordering::SeqCst);
            let _ = self.tx.send(TimerMessage::Disarm);
        }
    }

    /// Arms the timer for the current enabled state (used when the server starts).
    pub(crate) fn arm_if_enabled(&self, auto_disable: Duration) {
        if self.flags.enabled.load(Ordering::SeqCst) {
            self.ensure_timer();
            let generation = self.flags.generation.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.tx.send(TimerMessage::Arm(auto_disable, generation));
        }
    }
}

impl Drop for AuthWindow {
    fn drop(&mut self) {
        let _ = self.tx.send(TimerMessage::Shutdown);
        if let Ok(mut guard) = self.thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

fn timer_loop(flags: Arc<AuthFlags>, rx: std_mpsc::Receiver<TimerMessage>) {
    let mut deadline: Option<(Instant, u64)> = None;
    loop {
        let message = match deadline {
            Some((at, _)) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(message) => Ok(message),
                Err(std_mpsc::RecvTimeoutError::Timeout) => Err(()),
                Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(message) => Ok(message),
                Err(_) => break,
            },
        };
        match message {
            Ok(TimerMessage::Arm(duration, generation)) => {
                deadline = Some((Instant::now() + duration, generation));
            }
            Ok(TimerMessage::Disarm) => deadline = None,
            Ok(TimerMessage::Shutdown) => break,
            Err(()) => {
                if let Some((_, generation)) = deadline.take()
                    && flags.generation.load(Ordering::SeqCst) == generation
                    && flags.enabled.load(Ordering::SeqCst)
                {
                    flags.enabled.store(false, Ordering::SeqCst);
                }
            }
        }
    }
}

/// Everything shared between the HTTP handlers, the Socket.IO middleware, the IPC
/// connection tasks and the event bridge.
pub(crate) struct Core {
    pub config: CompanionConfig,
    pub store: SettingsStore,
    pub backend: SharedBackend,
    pub playlists: Arc<dyn PlaylistSource>,
    pub authorizer: Arc<dyn Authorizer>,
    pub auth_window: Arc<AuthWindow>,
    pub codes: Mutex<CodeStore>,
    pub in_flight: AtomicUsize,
    pub limiter: Mutex<RateLimiter>,
    pub ipc: Arc<IpcHub>,
    /// Whether the server is currently running (mirrors `CompanionServer::enabled`).
    pub enabled: AtomicBool,
}

/// The Socket.IO extension recording which token authenticated a socket (F264).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenId(pub String);

/// Messages from the player event bus into the runtime.
pub(crate) enum Broadcast {
    State(Box<ytm_core::PlayerState>),
    PlaylistCreated { title: String, id: String },
    PlaylistDeleted(String),
}

/// Commands from outside into the runtime thread.
pub(crate) enum RuntimeCommand {
    /// Re-read the stored tokens and disconnect sockets whose token is gone.
    SweepTokens,
}

/// State of the mDNS advertisement reported while the server is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdnsStatus {
    /// Advertising was turned off in configuration.
    Disabled,
    /// The multicast socket is bound and the responder is running.
    Running,
    /// The multicast socket could not be bound; HTTP and IPC still run. Discovery is
    /// unavailable and the reason is carried here rather than only in a log line.
    Failed {
        /// Why mDNS could not start.
        error: String,
    },
}

/// Observable lifecycle state of a [`CompanionServer`].
///
/// `enable` only requests startup and returns; callers poll [`CompanionServer::status`]
/// (or watch it from their event loop) to learn when the server is ready or why it
/// failed. A failed attempt is reported as [`CompanionStatus::Failed`] and clears
/// `is_enabled`; calling `enable` again retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionStatus {
    /// Disabled, either never enabled or cleanly stopped.
    Disabled,
    /// Startup is in progress on the background runtime thread.
    Starting,
    /// The HTTP/Socket.IO and IPC listeners are serving.
    Running {
        /// The bound HTTP address.
        http_addr: SocketAddr,
        /// Whether mDNS advertisement is available, disabled or failed.
        mdns: MdnsStatus,
    },
    /// Startup failed or the runtime could not be created; nothing is left listening.
    Failed {
        /// Human-readable reason, suitable for the integration error dialog.
        error: String,
    },
}

impl CompanionStatus {
    /// The bound HTTP address when the server is running.
    pub fn http_addr(&self) -> Option<SocketAddr> {
        match self {
            CompanionStatus::Running { http_addr, .. } => Some(*http_addr),
            _ => None,
        }
    }

    /// The failure message when startup failed.
    pub fn error(&self) -> Option<&str> {
        match self {
            CompanionStatus::Failed { error } => Some(error),
            _ => None,
        }
    }
}

struct Running {
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    cmd_tx: mpsc::UnboundedSender<RuntimeCommand>,
    _subscription: Subscription<Event>,
}

/// Refuses to enable the integration without secret storage (F270, D-005).
pub(crate) fn check_secrets(secrets: &Secrets) -> Result<(), CoreError> {
    if secrets.is_available() { Ok(()) } else { Err(CoreError::Unavailable("safeStorage")) }
}

/// Builder for [`CompanionServer`].
pub struct CompanionServerBuilder {
    backend: SharedBackend,
    store: SettingsStore,
    config: CompanionConfig,
    authorizer: Arc<dyn Authorizer>,
    playlists: Arc<dyn PlaylistSource>,
}

impl CompanionServerBuilder {
    /// Replaces the configuration.
    pub fn config(mut self, config: CompanionConfig) -> Self {
        self.config = config;
        self
    }

    /// Supplies the user-approval implementation (required for approving a client;
    /// without one every authorization is denied).
    pub fn authorizer(mut self, authorizer: Arc<dyn Authorizer>) -> Self {
        self.authorizer = authorizer;
        self
    }

    /// Supplies the playlist provider for `GET /api/v1/playlists`.
    pub fn playlists(mut self, source: Arc<dyn PlaylistSource>) -> Self {
        self.playlists = source;
        self
    }

    /// Builds the server (still disabled; call [`Integration::enable`]).
    pub fn build(self) -> CompanionServer {
        let auth_window = AuthWindow::new();
        let core = Arc::new(Core {
            config: self.config,
            store: self.store,
            backend: self.backend,
            playlists: self.playlists,
            authorizer: self.authorizer,
            auth_window,
            codes: Mutex::new(CodeStore::default()),
            in_flight: AtomicUsize::new(0),
            limiter: Mutex::new(RateLimiter::default()),
            ipc: Arc::new(IpcHub::default()),
            enabled: AtomicBool::new(false),
        });
        CompanionServer {
            core,
            status: Arc::new(Mutex::new(CompanionStatus::Disabled)),
            op: Mutex::new(()),
            running: Mutex::new(None),
        }
    }
}

/// The companion server integration (spec §13).
///
/// Enable/disable follow [`Integration`]'s contract: idempotent, all-or-nothing, safe
/// to call from several threads. Enabling fails with [`CoreError::Unavailable`] when
/// secret storage is missing, matching the original's refusal. The HTTP server binds
/// `0.0.0.0:9863` unless a test configuration overrides the address/port.
pub struct CompanionServer {
    core: Arc<Core>,
    status: Arc<Mutex<CompanionStatus>>,
    op: Mutex<()>,
    running: Mutex<Option<Running>>,
}

impl std::fmt::Debug for CompanionServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompanionServer")
            .field("status", &self.status())
            .field("addr", &self.http_addr())
            .finish()
    }
}

impl Drop for CompanionServer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl CompanionServer {
    /// Creates a server with the default configuration (`0.0.0.0:9863`), the default
    /// deny-all authorizer and no playlist source.
    pub fn new(backend: SharedBackend, store: SettingsStore) -> Self {
        Self::builder(backend, store).build()
    }

    /// Starts building a server with explicit collaborators.
    pub fn builder(backend: SharedBackend, store: SettingsStore) -> CompanionServerBuilder {
        CompanionServerBuilder {
            backend,
            store,
            config: CompanionConfig::default(),
            authorizer: Arc::new(DenyAllAuthorizer),
            playlists: Arc::new(UnavailablePlaylists),
        }
    }

    /// The configuration in use.
    pub fn config(&self) -> &CompanionConfig {
        &self.core.config
    }

    /// The current lifecycle state, including startup failure and mDNS availability.
    pub fn status(&self) -> CompanionStatus {
        self.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// The address HTTP/AXUM-style clients can reach once enabled.
    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.status().http_addr()
    }

    /// The framed IPC socket path in use.
    pub fn ipc_path(&self) -> std::path::PathBuf {
        self.core.config.ipc_path.clone()
    }

    /// Whether the authorization window is currently armed
    /// (`memoryStore.companionServerAuthWindowEnabled`).
    pub fn is_auth_window_enabled(&self) -> bool {
        self.core.auth_window.is_enabled()
    }

    /// Sets the authorization window flag. Enabling arms the 5 minute auto-disable
    /// timer; disabling cancels it. The settings UI calls this when the user ticks
    /// "Enable companion authorization".
    pub fn set_auth_window_enabled(&self, enabled: bool) {
        self.core.auth_window.set(enabled, self.core.config.auth_window_auto_disable);
    }

    /// Call after the stored token list was changed outside the server (for example
    /// the delete button in the settings window) so sockets with revoked tokens are
    /// disconnected (F261). Creating a token through `/auth/request` triggers the
    /// same sweep automatically.
    pub fn tokens_changed(&self) {
        if let Ok(guard) = self.running.lock()
            && let Some(running) = guard.as_ref()
        {
            let _ = running.cmd_tx.send(RuntimeCommand::SweepTokens);
        }
    }

    fn start(&self) -> Result<(), CoreError> {
        let _guard = self.op.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(self.status(), CompanionStatus::Starting | CompanionStatus::Running { .. }) {
            return Ok(());
        }
        // Join a previous failed attempt's thread before replacing its handle. A failed
        // bind has already exited, so this is immediate.
        let previous = self.running.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(mut previous) = previous {
            if let Some(shutdown) = previous.shutdown.take() {
                let _ = shutdown.send(());
            }
            if let Some(thread) = previous.thread.take() {
                let _ = thread.join();
            }
        }
        if let Err(error) = check_secrets(self.core.store.secrets()) {
            *self.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                CompanionStatus::Failed { error: error.to_string() };
            return Err(error);
        }
        *self.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            CompanionStatus::Starting;
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<RuntimeCommand>();
        let (bcast_tx, bcast_rx) = mpsc::unbounded_channel::<Broadcast>();
        let core = Arc::clone(&self.core);
        let subscription = core.backend.state_events().subscribe(move |event| {
            if let Some(message) = map_event(event) {
                let _ = bcast_tx.send(message);
            }
        });
        let thread_core = Arc::clone(&core);
        let status = Arc::clone(&self.status);
        let handle =
            match std::thread::Builder::new().name("ytm-companion".into()).spawn(move || {
                run_server(thread_core, cmd_rx, bcast_rx, shutdown_rx, status);
            }) {
                Ok(handle) => handle,
                Err(error) => {
                    let message = format!("cannot spawn companion runtime thread: {error}");
                    *self.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        CompanionStatus::Failed { error: message.clone() };
                    return Err(CoreError::integration(message));
                }
            };
        *self.running.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Running {
            shutdown: Some(shutdown_tx),
            thread: Some(handle),
            cmd_tx,
            _subscription: subscription,
        });
        Ok(())
    }

    fn stop(&self) -> Result<(), CoreError> {
        let _guard = self.op.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let running = self.running.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(mut running) = running {
            if let Some(shutdown) = running.shutdown.take() {
                let _ = shutdown.send(());
            }
            if let Some(thread) = running.thread.take() {
                let _ = thread.join();
            }
        }
        *self.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            CompanionStatus::Disabled;
        self.core.enabled.store(false, Ordering::SeqCst);
        // F278: disabling clears the authorization flag.
        self.core.auth_window.set(false, self.core.config.auth_window_auto_disable);
        Ok(())
    }
}

impl Integration for CompanionServer {
    fn name(&self) -> &'static str {
        "companion-server"
    }

    fn display_name(&self) -> &'static str {
        "Companion Server"
    }

    fn is_enabled(&self) -> bool {
        matches!(self.status(), CompanionStatus::Starting | CompanionStatus::Running { .. })
    }

    fn enable(&self) -> Result<(), CoreError> {
        self.start()
    }

    fn disable(&self) -> Result<(), CoreError> {
        self.stop()
    }
}

fn map_event(event: &Event) -> Option<Broadcast> {
    match event {
        Event::PlayerState(state) => Some(Broadcast::State(state.clone())),
        Event::PlaylistCreated { title, id } => {
            Some(Broadcast::PlaylistCreated { title: title.clone(), id: id.clone() })
        }
        Event::PlaylistDeleted { playlist_id } => {
            Some(Broadcast::PlaylistDeleted(playlist_id.clone()))
        }
        _ => None,
    }
}

/// Wraps a `TcpListener` so at most `max_connections` sockets are kept open.
///
/// Connections beyond the cap are accepted and closed immediately instead of holding a
/// descriptor and a hyper task; this keeps a local client from exhausting descriptors.
struct LimitedListener {
    inner: tokio::net::TcpListener,
    permits: Arc<tokio::sync::Semaphore>,
}

struct LimitedStream {
    inner: tokio::net::TcpStream,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl AsyncRead for LimitedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for LimitedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl axum::serve::Listener for LimitedListener {
    type Io = LimitedStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => match self.permits.clone().try_acquire_owned() {
                    Ok(permit) => {
                        return (LimitedStream { inner: stream, _permit: permit }, addr);
                    }
                    Err(_) => {
                        drop(stream);
                    }
                },
                Err(error) => {
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                    ) {
                        continue;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

fn report_startup_failure(status: &Mutex<CompanionStatus>, error: String) {
    let mut guard = status.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if matches!(*guard, CompanionStatus::Starting) {
        *guard = CompanionStatus::Failed { error };
    }
}

fn startup_cancelled(shutdown_rx: &mut oneshot::Receiver<()>) -> bool {
    matches!(
        shutdown_rx.try_recv(),
        Ok(()) | Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    )
}

/// The body of the runtime thread: builds the runtime, binds everything and serves
/// until the shutdown signal arrives, then releases every resource.
fn run_server(
    core: Arc<Core>,
    cmd_rx: mpsc::UnboundedReceiver<RuntimeCommand>,
    bcast_rx: mpsc::UnboundedReceiver<Broadcast>,
    shutdown_rx: oneshot::Receiver<()>,
    status: Arc<Mutex<CompanionStatus>>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("ytm-companion-io")
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            report_startup_failure(&status, format!("cannot start runtime: {error}"));
            return;
        }
    };
    runtime.block_on(async move {
        serve_runtime(core, cmd_rx, bcast_rx, shutdown_rx, status).await;
    });
}

async fn serve_runtime(
    core: Arc<Core>,
    mut cmd_rx: mpsc::UnboundedReceiver<RuntimeCommand>,
    mut bcast_rx: mpsc::UnboundedReceiver<Broadcast>,
    mut shutdown_rx: oneshot::Receiver<()>,
    startup_status: Arc<Mutex<CompanionStatus>>,
) {
    let listen_addr = SocketAddr::new(core.config.bind_address, core.config.port);
    let listener = tokio::select! {
        _ = &mut shutdown_rx => return,
        result = tokio::net::TcpListener::bind(listen_addr) => match result {
            Ok(listener) => listener,
            Err(error) => {
                report_startup_failure(
                    &startup_status,
                    format!("cannot bind {listen_addr}: {error}"),
                );
                return;
            }
        },
    };
    let addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(error) => {
            report_startup_failure(&startup_status, format!("cannot read local address: {error}"));
            return;
        }
    };
    if startup_cancelled(&mut shutdown_rx) {
        return;
    }

    #[cfg(unix)]
    let ipc_listener = match crate::ipc::bind_unix(&core.config.ipc_path) {
        Ok(listener) => listener,
        Err(error) => {
            report_startup_failure(
                &startup_status,
                format!("cannot bind IPC socket {}: {error}", core.config.ipc_path.display()),
            );
            return;
        }
    };
    #[cfg(windows)]
    let ipc_listener = match crate::ipc::bind_pipe(&core.config.ipc_path) {
        Ok(listener) => listener,
        Err(error) => {
            report_startup_failure(
                &startup_status,
                format!("cannot bind IPC pipe {}: {error}", core.config.ipc_path.display()),
            );
            return;
        }
    };
    if startup_cancelled(&mut shutdown_rx) {
        #[cfg(unix)]
        crate::ipc::remove_unix(&core.config.ipc_path);
        return;
    }

    let mut mdns_task = None;
    let mdns_status = if core.config.advertise_mdns {
        let records = Arc::new(crate::mdns::Records::from_system(addr.port()));
        match crate::mdns::bind(records).await {
            Ok(socket) => {
                if startup_cancelled(&mut shutdown_rx) {
                    #[cfg(unix)]
                    crate::ipc::remove_unix(&core.config.ipc_path);
                    return;
                }
                mdns_task = Some(tokio::spawn(async move {
                    let _ = socket.serve().await;
                }));
                MdnsStatus::Running
            }
            Err(error) => MdnsStatus::Failed { error: error.to_string() },
        }
    } else {
        MdnsStatus::Disabled
    };

    let (io_layer, io) = SocketIo::builder()
        .transports([socketioxide::TransportType::Websocket])
        .req_path("/socket.io")
        .build_layer();

    // F240: any socket that connects to the default namespace is disconnected.
    async fn disconnect_default(socket: SocketRef) {
        let _ = socket.disconnect();
    }
    io.ns("/", disconnect_default);

    // F264: authenticated realtime namespace.
    let auth_core = Arc::clone(&core);
    let middleware = move |socket: SocketRef, data: TryData<serde_json::Value>| {
        let core = Arc::clone(&auth_core);
        async move { realtime_auth(&core, socket, data).await }
    };
    async fn realtime_connected(_socket: SocketRef) {}
    io.ns("/api/v1/realtime", realtime_connected.with(middleware));

    let request_limit =
        Arc::new(tokio::sync::Semaphore::new(core.config.max_concurrent_requests.max(1)));
    let state =
        Arc::new(crate::http::HttpState { core: Arc::clone(&core), io: io.clone(), request_limit });
    let app = axum::Router::new()
        .fallback(crate::http::dispatch)
        .with_state(Arc::clone(&state))
        .layer(io_layer)
        .layer(axum::middleware::from_fn_with_state(Arc::clone(&state), crate::http::guard_request))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            crate::http::add_cors_header,
        ));

    let (stop_tx, stop_rx) = watch::channel(());
    let limited = LimitedListener {
        inner: listener,
        permits: Arc::new(tokio::sync::Semaphore::new(core.config.max_connections.max(1))),
    }
    .tap_io(|_| {});
    let serve_task = tokio::spawn(async move {
        let mut stop_rx = stop_rx;
        axum::serve(limited, app.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                let _ = stop_rx.changed().await;
            })
            .await
    });

    let ipc_hub = Arc::clone(&core.ipc);
    let ipc_core = Arc::clone(&core);
    let ipc_task = tokio::spawn(async move {
        let _ = crate::ipc::serve(ipc_listener, ipc_hub, ipc_core).await;
    });

    let broadcast_io = io.clone();
    let broadcast_core = Arc::clone(&core);
    let bcast_task = tokio::spawn(async move {
        while let Some(message) = bcast_rx.recv().await {
            match message {
                Broadcast::State(state) => {
                    let wire = transform_player_state(&state);
                    if let Some(operator) = broadcast_io.of("/api/v1/realtime") {
                        let _ = operator.emit("state-update", &wire).await;
                    }
                    if let Ok(payload) = serde_json::to_string(&wire) {
                        broadcast_core.ipc.broadcast_state(&payload);
                    }
                }
                Broadcast::PlaylistCreated { title, id } => {
                    #[derive(Serialize)]
                    struct PlaylistCreatedEvent {
                        title: String,
                        id: String,
                    }
                    if let Some(operator) = broadcast_io.of("/api/v1/realtime") {
                        let event = PlaylistCreatedEvent { title, id };
                        let _ = operator.emit("playlist-created", &event).await;
                    }
                }
                Broadcast::PlaylistDeleted(playlist_id) => {
                    if let Some(operator) = broadcast_io.of("/api/v1/realtime") {
                        let _ = operator.emit("playlist-deleted", &playlist_id).await;
                    }
                }
            }
        }
    });

    core.auth_window.arm_if_enabled(core.config.auth_window_auto_disable);
    {
        let mut guard = startup_status.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*guard, CompanionStatus::Starting) {
            *guard = CompanionStatus::Running { http_addr: addr, mdns: mdns_status };
        }
    }
    core.enabled.store(true, Ordering::SeqCst);

    loop {
        tokio::select! {
            _ = &mut shutdown_rx => break,
            command = cmd_rx.recv() => match command {
                Some(RuntimeCommand::SweepTokens) => sweep_tokens(&core, &io).await,
                None => break,
            },
        }
    }

    let _ = stop_tx.send(());
    // `close` waits for every socket's transport channel. A client that drops at the
    // same moment leaves one that is never closed (socketioxide 0.18 / engineioxide
    // 0.17), so the wait needs a limit or `disable` never returns. Whatever is left
    // goes with the runtime.
    let _ = tokio::time::timeout(Duration::from_millis(500), io.close()).await;
    let mut serve_task = serve_task;
    if tokio::time::timeout(Duration::from_millis(500), &mut serve_task).await.is_err() {
        serve_task.abort();
        let _ = serve_task.await;
    }
    ipc_task.abort();
    let _ = ipc_task.await;
    if let Some(task) = mdns_task.take() {
        task.abort();
        let _ = task.await;
    }
    bcast_task.abort();
    let _ = bcast_task.await;
    core.enabled.store(false, Ordering::SeqCst);
    #[cfg(unix)]
    crate::ipc::remove_unix(&core.config.ipc_path);
}

/// Socket.IO namespace `/api/v1/realtime` connect middleware: validates
/// `handshake.auth.token` and rejects with `UNAUTHENTICATED` (F264).
async fn realtime_auth(
    core: &Core,
    socket: SocketRef,
    data: TryData<serde_json::Value>,
) -> Result<(), ApiError> {
    let token = data
        .0
        .ok()
        .and_then(|value| value.get("token").and_then(|token| token.as_str()).map(str::to_string));
    let Some(token) = token else {
        return Err(ApiError::unauthenticated());
    };
    match validate_token(core.store.secrets(), &token) {
        Some(token_id) => {
            socket.extensions.insert(TokenId(token_id));
            Ok(())
        }
        None => Err(ApiError::unauthenticated()),
    }
}

/// Disconnects every realtime socket whose token id is no longer in the stored list
/// (F261).
pub(crate) async fn sweep_tokens(core: &Core, io: &SocketIo) {
    let valid = valid_token_ids(core.store.secrets());
    let Some(operator) = io.of("/api/v1/realtime") else {
        return;
    };
    for socket in operator.sockets() {
        let keep = socket.extensions.get::<TokenId>().is_some_and(|token| valid.contains(&token.0));
        if !keep {
            let _ = socket.disconnect();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_gate_reports_unavailable() {
        assert!(check_secrets(&Secrets::in_memory()).is_ok());
        let unavailable = Secrets::disabled("no keyring");
        let error = check_secrets(&unavailable).unwrap_err();
        assert!(matches!(error, CoreError::Unavailable("safeStorage")));
        assert_eq!(error.to_string(), "safeStorage is unavailable");
    }

    #[test]
    fn auth_window_auto_disables_after_the_timeout() {
        let window = AuthWindow::new();
        assert!(!window.is_enabled());
        window.set(true, Duration::from_millis(40));
        assert!(window.is_enabled());
        std::thread::sleep(Duration::from_millis(150));
        assert!(!window.is_enabled());

        // Disabling manually cancels the timer.
        window.set(true, Duration::from_millis(60));
        window.set(false, Duration::from_millis(60));
        assert!(!window.is_enabled());
        std::thread::sleep(Duration::from_millis(120));
        assert!(!window.is_enabled());
    }
}
