//! Shared helpers for the integration tests: a throwaway server, raw HTTP, a real
//! Socket.IO/Engine.IO websocket client and framed IPC helpers.
//!
//! Every test uses `127.0.0.1:0`, so the OS hands out a random free port, and its own
//! temporary directory for the IPC socket — tests can run in parallel.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::Message;
use ytm_companion::{
    AuthorizationRequest, Authorizer, CompanionConfig, CompanionServer, CompanionServerBuilder,
    CompanionStatus, MdnsStatus, Playlist, PlaylistSource, load_tokens, validate_token,
};
use ytm_core::backend::SharedBackend;
use ytm_core::testing::{FakeBackend, block_on};
use ytm_core::{BoxFuture, CoreError, Integration, PlayerBackend, PlayerState};
use ytm_store::SettingsStore;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A temporary directory removed when dropped.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(name: &str) -> Self {
        let counter = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("ytm-companion-{name}-{}-{counter}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// How the scripted authorizer answers a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Deny,
    /// Never resolves: used for the timeout and the concurrency-cap tests.
    Pending,
}

/// An [`Authorizer`] driven by the test: it records requests and pops decisions.
pub struct ScriptedAuthorizer {
    decisions: Mutex<VecDeque<Decision>>,
    requests: Mutex<Vec<AuthorizationRequest>>,
}

impl ScriptedAuthorizer {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { decisions: Mutex::new(VecDeque::new()), requests: Mutex::new(Vec::new()) })
    }

    pub fn push(&self, decision: Decision) {
        self.decisions.lock().unwrap().push_back(decision);
    }

    pub fn requests(&self) -> Vec<AuthorizationRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn last_request(&self) -> Option<AuthorizationRequest> {
        self.requests.lock().unwrap().last().cloned()
    }
}

impl Authorizer for ScriptedAuthorizer {
    fn authorize(&self, request: AuthorizationRequest) -> BoxFuture<'_, bool> {
        self.requests.lock().unwrap().push(request);
        let decision = self.decisions.lock().unwrap().pop_front().unwrap_or(Decision::Deny);
        Box::pin(async move {
            match decision {
                Decision::Approve => true,
                Decision::Deny => false,
                Decision::Pending => std::future::pending::<bool>().await,
            }
        })
    }
}

/// A [`PlaylistSource`] replying with queued results.
pub struct ScriptedPlaylists {
    queue: Mutex<VecDeque<Result<Vec<Playlist>, CoreError>>>,
    calls: AtomicUsize,
}

impl ScriptedPlaylists {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { queue: Mutex::new(VecDeque::new()), calls: AtomicUsize::new(0) })
    }

    pub fn push(&self, result: Result<Vec<Playlist>, CoreError>) {
        self.queue.lock().unwrap().push_back(result);
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PlaylistSource for ScriptedPlaylists {
    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, CoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let result = self.queue.lock().unwrap().pop_front().unwrap_or_else(|| Ok(Vec::new()));
        Box::pin(async move { result })
    }
}

/// A throwaway companion server with scripted collaborators.
pub struct Fixture {
    pub dir: TempDir,
    pub store: SettingsStore,
    pub backend: Arc<FakeBackend>,
    pub authorizer: Arc<ScriptedAuthorizer>,
    pub playlists: Arc<ScriptedPlaylists>,
    pub server: CompanionServer,
}

type ConfigHook = Box<dyn FnOnce(&mut CompanionConfig)>;

pub struct FixtureBuilder {
    name: String,
    configure: Option<ConfigHook>,
    with_playlists: bool,
}

/// Starts a fixture builder for a named test.
pub fn fixture(name: &str) -> FixtureBuilder {
    FixtureBuilder { name: name.to_string(), configure: None, with_playlists: true }
}

impl FixtureBuilder {
    pub fn config(mut self, configure: impl FnOnce(&mut CompanionConfig) + 'static) -> Self {
        self.configure = Some(Box::new(configure));
        self
    }

    /// Leaves the server's default playlist source in place (504 YOUTUBE_MUSIC_TIME_OUT).
    pub fn without_playlists(mut self) -> Self {
        self.with_playlists = false;
        self
    }

    pub fn build(self) -> Fixture {
        let dir = TempDir::new(&self.name);
        let store = SettingsStore::in_memory("2.1.0");
        let backend = Arc::new(FakeBackend::new());
        block_on(backend.start()).unwrap();
        let authorizer = ScriptedAuthorizer::new();
        let playlists = ScriptedPlaylists::new();
        let mut config = CompanionConfig::for_tests(dir.path().join("ipc-socket"));
        config.auth_timeout = Duration::from_secs(5);
        config.auth_window_auto_disable = Duration::from_secs(10);
        if let Some(configure) = self.configure {
            configure(&mut config);
        }
        let mut builder: CompanionServerBuilder =
            CompanionServer::builder(Arc::clone(&backend) as SharedBackend, store.clone())
                .config(config)
                .authorizer(Arc::clone(&authorizer) as Arc<dyn Authorizer>);
        if self.with_playlists {
            builder = builder.playlists(Arc::clone(&playlists) as Arc<dyn PlaylistSource>);
        }
        Fixture { dir, store, backend, authorizer, playlists, server: builder.build() }
    }

    /// Builds, enables and returns the fixture with the bound address.
    pub fn start(self) -> (Fixture, SocketAddr) {
        let fixture = self.build();
        let addr = fixture.enable_and_wait();
        (fixture, addr)
    }
}

impl Fixture {
    /// Polls `status()` until `predicate` matches, returning the status or panicking
    /// after a generous timeout.
    pub fn wait_for_status(
        &self,
        what: &str,
        predicate: impl Fn(&CompanionStatus) -> bool,
    ) -> CompanionStatus {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let status = self.server.status();
            if predicate(&status) {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}; status is {status:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits until startup finishes successfully and returns the bound address.
    pub fn wait_running(&self) -> SocketAddr {
        match self.wait_for_status("companion server running", |status| {
            matches!(status, CompanionStatus::Running { .. } | CompanionStatus::Failed { .. })
        }) {
            CompanionStatus::Running { http_addr, .. } => http_addr,
            other => panic!("companion server failed to start: {other:?}"),
        }
    }

    /// Waits until startup leaves `Starting` and returns the resulting status.
    pub fn wait_settled(&self) -> CompanionStatus {
        self.wait_for_status("companion startup to settle", |status| {
            !matches!(status, CompanionStatus::Starting)
        })
    }

    /// Enables the server and waits for it to bind.
    pub fn enable_and_wait(&self) -> SocketAddr {
        self.server.enable().unwrap();
        self.wait_running()
    }

    pub fn addr(&self) -> SocketAddr {
        self.server.http_addr().expect("server must be enabled")
    }

    pub fn ipc_path(&self) -> PathBuf {
        self.server.ipc_path()
    }

    /// mDNS state reported by the running server.
    pub fn mdns_status(&self) -> MdnsStatus {
        match self.server.status() {
            CompanionStatus::Running { mdns, .. } => mdns,
            other => panic!("server is not running: {other:?}"),
        }
    }

    pub fn set_state(&self, state: PlayerState) {
        self.backend.set_state(state);
    }

    pub fn set_cors_wildcard(&self, enabled: bool) {
        self.store
            .set("integrations.companionServerCORSWildcardEnabled", serde_json::json!(enabled))
            .unwrap();
    }

    /// Runs the full authorization flow with an approving authorizer and returns the
    /// plaintext token.
    pub async fn authorize(&self, app_id: &str, app_name: &str) -> String {
        let token = self.authorize_with(app_id, app_name, Decision::Approve).await;
        token.expect("authorization should succeed")
    }

    /// Runs the flow with an explicit decision; `None` when it did not produce a token.
    pub async fn authorize_with(
        &self,
        app_id: &str,
        app_name: &str,
        decision: Decision,
    ) -> Option<String> {
        self.server.set_auth_window_enabled(true);
        self.authorizer.push(decision);
        let code_response = post_json(
            self.addr(),
            "/api/v1/auth/requestcode",
            &serde_json::json!({
                "appId": app_id,
                "appName": app_name,
                "appVersion": "1.0.0"
            })
            .to_string(),
            None,
        )
        .await;
        assert_eq!(code_response.status, 200, "requestcode failed: {}", code_response.body);
        let code = code_response.json()["code"].as_str().unwrap().to_string();
        let response = post_json(
            self.addr(),
            "/api/v1/auth/request",
            &serde_json::json!({ "appId": app_id, "code": code }).to_string(),
            None,
        )
        .await;
        response.json().get("token").and_then(|token| token.as_str()).map(str::to_string)
    }

    /// Stores a token for `app_id` directly, without the approval flow.
    pub fn seed_token(&self, app_id: &str, app_name: &str) -> String {
        ytm_companion::create_auth_token(self.store.secrets(), app_id, "1.0.0", app_name).unwrap()
    }

    pub fn tokens(&self) -> Vec<ytm_companion::AuthToken> {
        load_tokens(self.store.secrets())
    }

    pub fn token_is_valid(&self, token: &str) -> bool {
        validate_token(self.store.secrets(), token).is_some()
    }
}

/// A raw HTTP response.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

/// Whether `raw` contains a complete response whose `Content-Length` is known.
///
/// Responses without `Content-Length` (for example 204s or chunked bodies) keep
/// reading until the server closes the connection.
fn response_is_complete(raw: &[u8]) -> bool {
    let Some(header_end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.split("\r\n");
    if !lines.next().unwrap_or("").starts_with("HTTP/") {
        return false;
    }
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length")
            && let Ok(length) = value.trim().parse::<usize>()
        {
            return raw.len() >= header_end + 4 + length;
        }
    }
    false
}

/// Sends one HTTP/1.1 request with `Connection: close` and reads the whole response.
pub async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResponse {
    http_from(std::net::IpAddr::from([127, 0, 0, 1]), addr, method, path, headers, body).await
}

/// Like [`http`], but binds the client socket to `local` so tests can simulate
/// different client IPs for the per-IP rate limits.
pub async fn http_from(
    local: std::net::IpAddr,
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResponse {
    let has_host = headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host"));
    let mut request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !has_host {
        request.push_str(&format!("Host: {addr}\r\n"));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind(SocketAddr::new(local, 0)).expect("bind local client address");
    let stream = socket.connect(addr).await.expect("connect to test server");
    let (mut reader, mut writer) = stream.into_split();
    // The server may answer and close before an oversized request body has
    // been fully uploaded (for example a 413 based on Content-Length). Write
    // and read concurrently so the response is read as it arrives instead of
    // panicking with BrokenPipe while still writing the request.
    let mut write_request = Box::pin(async move {
        let result = async {
            writer.write_all(request.as_bytes()).await?;
            writer.flush().await
        }
        .await;
        // A completed write half would otherwise shut down the TCP write side
        // before the server has answered, making several request paths see EOF.
        writer.forget();
        result
    });
    let mut read_response = Box::pin(async move {
        let mut raw = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) => return Ok(raw),
                Ok(count) => {
                    raw.extend_from_slice(&buffer[..count]);
                    if response_is_complete(&raw) {
                        return Ok(raw);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    if response_is_complete(&raw) {
                        return Ok(raw);
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
    });
    let mut write_result = None;
    let raw = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                result = &mut write_request, if write_result.is_none() => {
                    write_result = Some(result);
                }
                result = &mut read_response => break result,
            }
        }
    })
    .await
    .expect("HTTP response timed out")
    .unwrap_or_else(|error| {
        panic!("read HTTP response failed: {error:?} (write result: {write_result:?})")
    });
    if let Some(Err(error)) = write_result
        && !matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
        )
    {
        panic!("write HTTP request failed: {error:?}");
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    HttpResponse { status, headers, body: body.to_string() }
}

/// A JSON-bodied POST with `Content-Type: application/json`.
pub async fn post_json(
    addr: SocketAddr,
    path: &str,
    body: &str,
    token: Option<&str>,
) -> HttpResponse {
    let mut owned: Vec<(String, String)> = vec![("content-type".into(), "application/json".into())];
    if let Some(token) = token {
        owned.push(("authorization".into(), token.to_string()));
    }
    let headers: Vec<(&str, &str)> = owned.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
    http(addr, "POST", path, &headers, Some(body)).await
}

/// A GET that does not require the server to be reachable via the fixture accessor
/// (used for the Socket.IO engine handshake paths).
pub async fn get_metric(addr: SocketAddr, path: &str) -> HttpResponse {
    http(addr, "GET", path, &[], None).await
}

/// A GET with an optional raw `Authorization` token header.
pub async fn get(addr: SocketAddr, path: &str, token: Option<&str>) -> HttpResponse {
    match token {
        Some(token) => http(addr, "GET", path, &[("authorization", token)], None).await,
        None => http(addr, "GET", path, &[], None).await,
    }
}

/// One parsed Socket.IO text frame.
#[derive(Debug, Clone)]
pub struct SioPacket {
    pub engine_type: char,
    pub packet_type: char,
    pub namespace: Option<String>,
    pub data: String,
}

fn parse_packet(text: &str) -> SioPacket {
    let mut chars = text.chars();
    let engine_type = chars.next().unwrap_or('?');
    // Engine.IO packets that are not a Socket.IO message carry their payload directly
    // after the engine packet type (open `0{...}`, ping `2`, pong `3`, close `1`).
    if engine_type != '4' {
        return SioPacket { engine_type, packet_type: '?', namespace: None, data: chars.collect() };
    }
    let packet_type = chars.next().unwrap_or('?');
    let rest: String = chars.collect();
    if packet_type == '0' || rest.is_empty() {
        return SioPacket { engine_type, packet_type, namespace: None, data: rest };
    }
    if let Some(stripped) = rest.strip_prefix('/') {
        let (namespace, data) = match stripped.split_once(',') {
            Some((namespace, data)) => (namespace.to_string(), data.to_string()),
            None => (stripped.to_string(), String::new()),
        };
        return SioPacket { engine_type, packet_type, namespace: Some(namespace), data };
    }
    SioPacket { engine_type, packet_type, namespace: None, data: rest }
}

/// A real Engine.IO v4 / Socket.IO v5 client, the wire protocol `socket.io-client@4`
/// speaks (`transports: ["websocket"]`).
pub struct SioClient {
    stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    pub open: serde_json::Value,
}

impl SioClient {
    /// Performs the engine.io websocket handshake (`0{...}` open packet).
    pub async fn connect(addr: SocketAddr) -> Self {
        Self::connect_with_origin(addr, None).await
    }

    /// Like [`Self::connect`], optionally sending a browser `Origin` header.
    pub async fn connect_with_origin(addr: SocketAddr, origin: Option<&str>) -> Self {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let url = format!("ws://{addr}/socket.io/?EIO=4&transport=websocket");
        let mut request = url.into_client_request().expect("websocket request");
        if let Some(origin) = origin {
            request.headers_mut().insert(
                "origin",
                tokio_tungstenite::tungstenite::http::HeaderValue::from_str(origin).unwrap(),
            );
        }
        let (mut stream, _response) =
            tokio_tungstenite::connect_async(request).await.expect("websocket handshake");
        let open = recv_frame(&mut stream).await;
        assert_eq!(open.engine_type, '0', "expected engine.io open packet, got {open:?}");
        let open_json = serde_json::from_str(&open.data).unwrap_or(serde_json::Value::Null);
        Self { stream, open: open_json }
    }

    /// Connects to a namespace with the given auth payload, e.g.
    /// `connect_namespace("api/v1/realtime", Some(&json!({"token": "..."})))`.
    pub async fn connect_namespace(
        &mut self,
        namespace: &str,
        auth: Option<&serde_json::Value>,
    ) -> SioPacket {
        let payload = match auth {
            Some(auth) => format!("40/{namespace},{}", serde_json::to_string(auth).unwrap()),
            None => format!("40/{namespace},"),
        };
        self.send_text(&payload).await;
        self.recv_packet().await
    }

    /// Connects to the default namespace.
    pub async fn connect_default(&mut self) -> SioPacket {
        self.send_text("40").await;
        self.recv_packet().await
    }

    pub async fn send_text(&mut self, text: &str) {
        self.stream.send(Message::Text(text.into())).await.expect("send websocket frame");
    }

    /// Receives the next packet. Engine.IO control frames (ping/pong/close) are
    /// skipped so callers only see Socket.IO packets (open `0`, connect `0`,
    /// connect_error `4`, event `2`, disconnect `1`, …).
    pub async fn recv_packet(&mut self) -> SioPacket {
        loop {
            let packet = recv_frame(&mut self.stream).await;
            if packet.engine_type != '2' && packet.engine_type != '3' {
                return packet;
            }
        }
    }

    /// Receives frames until one matches `predicate`, or the timeout elapses.
    pub async fn recv_until(
        &mut self,
        timeout: Duration,
        mut predicate: impl FnMut(&SioPacket) -> bool,
    ) -> Option<SioPacket> {
        tokio::time::timeout(timeout, async {
            loop {
                let packet = self.recv_packet().await;
                if predicate(&packet) {
                    return packet;
                }
            }
        })
        .await
        .ok()
    }

    /// Waits for the next `state-update` / `playlist-created` / `playlist-deleted`
    /// event and returns its JSON payload.
    pub async fn recv_event(&mut self, name: &str) -> Option<serde_json::Value> {
        let packet = self
            .recv_until(Duration::from_secs(5), |packet| {
                packet.packet_type == '2' && packet.data.contains(&format!("\"{name}\""))
            })
            .await?;
        let value: serde_json::Value = serde_json::from_str(&packet.data).ok()?;
        let array = value.as_array()?;
        assert_eq!(array.first()?.as_str()?, name);
        array.get(1).cloned()
    }

    /// True when the server closed the connection (or the test times out).
    pub async fn wait_closed(&mut self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            loop {
                match self.stream.next().await {
                    None | Some(Err(_)) => return true,
                    Some(Ok(Message::Close(_))) => return true,
                    Some(Ok(_)) => continue,
                }
            }
        })
        .await
        .unwrap_or(false)
    }
}

async fn recv_frame<S>(stream: &mut S) -> SioPacket
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("timed out waiting for a websocket frame")
            .expect("websocket closed")
            .expect("websocket error");
        match message {
            Message::Text(text) => return parse_packet(text.as_str()),
            Message::Binary(_) => continue,
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
            Message::Close(_) => panic!("websocket closed while waiting for a frame"),
        }
    }
}

/// One IPC frame the server wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcFrame {
    Event { name: String, payload: String },
    Pong,
}

/// Reads exactly one IPC frame (event or pong) from a Unix stream.
#[cfg(unix)]
pub async fn read_ipc_frame(stream: &mut UnixStream) -> Option<IpcFrame> {
    let mut op = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut op)).await.ok()?.ok()?;
    let opcode = i32::from_le_bytes(op);
    match opcode {
        4 => Some(IpcFrame::Pong),
        2 => {
            let mut lengths = [0u8; 8];
            stream.read_exact(&mut lengths).await.ok()?;
            let name_len =
                i32::from_le_bytes([lengths[0], lengths[1], lengths[2], lengths[3]]) as usize;
            let payload_len =
                i32::from_le_bytes([lengths[4], lengths[5], lengths[6], lengths[7]]) as usize;
            let mut name = vec![0u8; name_len];
            let mut payload = vec![0u8; payload_len];
            stream.read_exact(&mut name).await.ok()?;
            stream.read_exact(&mut payload).await.ok()?;
            Some(IpcFrame::Event {
                name: String::from_utf8_lossy(&name).into_owned(),
                payload: String::from_utf8_lossy(&payload).into_owned(),
            })
        }
        other => panic!("unexpected IPC opcode {other}"),
    }
}

/// Connects to the fixture's IPC socket.
#[cfg(unix)]
pub async fn connect_ipc(path: &Path) -> UnixStream {
    tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(path))
        .await
        .expect("IPC connect timed out")
        .expect("connect to IPC socket")
}

/// True when the server closed the IPC connection.
#[cfg(unix)]
pub async fn ipc_closed(stream: &mut UnixStream) -> bool {
    let mut byte = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte)).await {
        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => true,
        Ok(Ok(_)) => false,
    }
}

/// A `PlayerState` used by the state/event tests.
pub fn sample_state() -> PlayerState {
    use ytm_core::{
        LikeStatus, Queue, QueueItem, RepeatMode, Thumbnail, Track, VideoState, VideoType,
    };
    PlayerState {
        track_state: VideoState::Playing,
        video_progress: 95.5,
        volume: 65,
        muted: false,
        ad_playing: false,
        queue: Some(Queue {
            items: vec![
                QueueItem {
                    video_id: "dQw4w9WgXcQ".into(),
                    title: "Never Gonna Give You Up".into(),
                    author: "Rick Astley".into(),
                    duration: 213,
                    selected: true,
                    thumbnails: vec![Thumbnail {
                        url: "https://example.test/small.jpg".into(),
                        width: 60,
                        height: 60,
                    }],
                    counterparts: None,
                    podcast: None,
                },
                QueueItem::new("auto1", "Automix"),
            ],
            automix_items: vec![QueueItem::new("tail1", "Tail")],
            selected_item_index: 0,
            autoplay: true,
            is_generating: false,
            is_infinite: true,
            shuffle_enabled: true,
            repeat_mode: RepeatMode::All,
        }),
        track: Some(Track {
            id: "dQw4w9WgXcQ".into(),
            title: "Never Gonna Give You Up".into(),
            author: "Rick Astley".into(),
            channel_id: "UCuAXFkgsw1L7xaCfnd5JJOw".into(),
            album: Some(ytm_core::Album {
                id: "MPREb_abc".into(),
                text: "Whenever You Need Somebody".into(),
            }),
            album_id: Some("MPREb_abc".into()),
            like_status: LikeStatus::Like,
            thumbnails: vec![Thumbnail {
                url: "https://example.test/big.jpg".into(),
                width: 544,
                height: 544,
            }],
            duration_seconds: 213,
            is_live: false,
            video_type: VideoType::MusicVideo,
            metadata_filled: true,
            podcast: None,
        }),
        playlist_id: Some("PL_test_123".into()),
        buffered_range: None,
        stalled: false,
    }
}

/// A backend command recorder view.
pub fn executed(backend: &FakeBackend) -> Vec<ytm_core::Command> {
    backend.executed()
}
