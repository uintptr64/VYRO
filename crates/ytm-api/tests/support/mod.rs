//! Local HTTP/1.1 fake server for the real-client tests.
//!
//! It records every request (headers lowercased), supports delays (while
//! watching for the client closing the connection, so cancellation can be
//! proven to drop the request), truncated bodies, gzip replies, keep-alive for
//! connection-pool checks, and per-request handler routing.

#![allow(dead_code)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Loads a fixture file from `tests/fixtures/{kind}/{name}`.
pub fn fixture(kind: &str, name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(kind)
        .join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()))
}

/// Loads a binary fixture.
pub fn fixture_bytes(kind: &str, name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(kind)
        .join(name);
    fs::read(&path).unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()))
}

/// What the fake server answers with.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<String>,
    pub body: Vec<u8>,
    pub delay: Duration,
    pub truncate_after: Option<usize>,
    pub keep_alive: bool,
}

impl Reply {
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            headers: vec!["Content-Type: application/json".to_owned()],
            body: body.into(),
            delay: Duration::ZERO,
            truncate_after: None,
            keep_alive: false,
        }
    }

    pub fn json(body: &str) -> Self {
        Self::ok(body.as_bytes().to_vec())
    }

    pub fn html(body: &str) -> Self {
        let mut reply = Self::ok(body.as_bytes().to_vec());
        reply.headers = vec!["Content-Type: text/html; charset=utf-8".to_owned()];
        reply
    }

    pub fn status(status: u16) -> Self {
        Self { status, body: Vec::new(), ..Self::ok(Vec::new()) }
    }

    pub fn with_header(mut self, header: impl Into<String>) -> Self {
        self.headers.push(header.into());
        self
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn truncated(mut self, bytes: usize) -> Self {
        self.truncate_after = Some(bytes);
        self
    }

    pub fn keep_alive(mut self) -> Self {
        self.keep_alive = true;
        self
    }
}

/// One received request.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(&name))
            .map(|(_, value)| value.as_str())
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or(&self.target)
    }

    pub fn json_body(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

pub type Handler = Arc<dyn Fn(&RecordedRequest) -> Reply + Send + Sync>;

pub struct TestServer {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    connections: Arc<AtomicUsize>,
    disconnects: Arc<AtomicUsize>,
    _listener_thread: std::thread::JoinHandle<()>,
}

impl TestServer {
    pub fn start(handler: Handler) -> Self {
        Self::start_with(handler)
    }

    pub fn start_with(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let disconnects = Arc::new(AtomicUsize::new(0));
        let thread_requests = Arc::clone(&requests);
        let thread_connections = Arc::clone(&connections);
        let thread_disconnects = Arc::clone(&disconnects);
        let listener_thread = std::thread::Builder::new()
            .name("ytm-api-test-server".to_owned())
            .spawn(move || {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            thread_connections.fetch_add(1, Ordering::SeqCst);
                            let handler = Arc::clone(&handler);
                            let recorded = Arc::clone(&thread_requests);
                            let disconnects = Arc::clone(&thread_disconnects);
                            let _ = std::thread::Builder::new()
                                .name("ytm-api-test-conn".to_owned())
                                .spawn(move || {
                                    serve_connection(stream, handler, recorded, disconnects)
                                });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn server");
        Self { port, requests, connections, disconnects, _listener_thread: listener_thread }
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().map(|r| r.clone()).unwrap_or_default()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().map(|r| r.len()).unwrap_or(0)
    }

    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    pub fn disconnect_count(&self) -> usize {
        self.disconnects.load(Ordering::SeqCst)
    }

    pub fn wait_for_requests(&self, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.request_count() >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }

    pub fn wait_for_disconnect(&self, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.disconnect_count() >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }
}

fn serve_connection(
    stream: TcpStream,
    handler: Handler,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    disconnects: Arc<AtomicUsize>,
) {
    let mut stream = stream;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let read_stream = match stream.try_clone() {
        Ok(clone) => clone,
        Err(_) => return,
    };
    let mut reader = BufReader::new(read_stream);
    loop {
        let mut request_line = String::new();
        match reader.read_line(&mut request_line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                let name = name.trim().to_ascii_lowercase();
                let value = value.trim().to_owned();
                if name == "content-length" {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();
        let request = RecordedRequest { method, target, headers, body };
        let reply = handler(&request);
        if let Ok(mut list) = recorded.lock() {
            list.push(request);
        }
        if !reply.delay.is_zero() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
            let started = Instant::now();
            let mut probe = [0u8; 1];
            let mut peer_closed = false;
            while started.elapsed() < reply.delay {
                match stream.read(&mut probe) {
                    Ok(0) => {
                        peer_closed = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => {
                        peer_closed = true;
                        break;
                    }
                }
            }
            if peer_closed {
                disconnects.fetch_add(1, Ordering::SeqCst);
                return;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        }
        if reply.keep_alive {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        }
        let reason = match reply.status {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            301 => "Moved Permanently",
            302 => "Found",
            303 => "See Other",
            307 => "Temporary Redirect",
            308 => "Permanent Redirect",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Unknown",
        };
        let mut head = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: {}\r\n",
            reply.status,
            reply.body.len(),
            if reply.keep_alive { "keep-alive" } else { "close" }
        );
        for header in &reply.headers {
            head.push_str(header);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        if stream.write_all(head.as_bytes()).is_err() {
            disconnects.fetch_add(1, Ordering::SeqCst);
            return;
        }
        let write_result = match reply.truncate_after {
            Some(limit) => {
                let cut = limit.min(reply.body.len());
                stream.write_all(&reply.body[..cut])
            }
            None => stream.write_all(&reply.body),
        };
        if write_result.is_err() {
            disconnects.fetch_add(1, Ordering::SeqCst);
            return;
        }
        let _ = stream.flush();
        if !reply.keep_alive {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
    }
}

/// A handler that serves the bootstrap page for `GET /` and routes API calls to
/// `api`, recording everything.
pub fn router(
    api: impl Fn(&RecordedRequest, &serde_json::Value) -> Reply + Send + Sync + 'static,
) -> Handler {
    let bootstrap = fixture("synthetic", "bootstrap.html");
    let api = Arc::new(api);
    Arc::new(move |request| {
        if request.method == "GET" && request.path() == "/" {
            return Reply::html(&bootstrap);
        }
        let body = request.json_body();
        api(request, &body)
    })
}

/// Routes by YouTube InnerTube endpoint path and JSON body, answering from fixtures.
pub fn fixture_router(
    extra: impl Fn(&RecordedRequest, &serde_json::Value) -> Option<Reply> + Send + Sync + 'static,
) -> Handler {
    let extra = Arc::new(extra);
    router(move |request, body| {
        if let Some(reply) = extra(request, body) {
            return reply;
        }
        let endpoint = request.path().trim_start_matches("/youtubei/v1/");
        let browse_id = body.get("browseId").and_then(|v| v.as_str()).unwrap_or_default();
        let continuation = body.get("continuation").and_then(|v| v.as_str());
        match endpoint {
            "browse" => match browse_id {
                "FEmusic_home" => Reply::json(&fixture("live", "home.json")),
                "FEmusic_liked_videos" => Reply::json(&fixture("synthetic", "library_songs.json")),
                "FEmusic_liked_albums" => Reply::json(&fixture("synthetic", "library_albums.json")),
                "FEmusic_history" => Reply::json(&fixture("synthetic", "history.json")),
                "MPREb_JCxqCCAndci" => Reply::json(&fixture("live", "album.json")),
                "UCKRnq8aBOCanYlffje7HyvA" => Reply::json(&fixture("live", "artist.json")),
                "VLRDCLAK5uy_nDL8KeBrUagwyISwNmyEiSfYgz1gVCesg" => {
                    Reply::json(&fixture("live", "playlist.json"))
                }
                _ if continuation == Some("SYNTH_LIBRARY_CONTINUATION") => {
                    Reply::json(&fixture("synthetic", "library_songs.json"))
                }
                _ if continuation.is_some() => {
                    Reply::json(&fixture("synthetic", "playlist_continuation.json"))
                }
                _ => Reply::status(404),
            },
            "search" => {
                if continuation == Some("SYNTH_SEARCH_CONT") {
                    Reply::json(&fixture("synthetic", "search_continuation.json"))
                } else {
                    Reply::json(&fixture("live", "search.json"))
                }
            }
            "next" => {
                if continuation == Some("SYNTH_QUEUE_CONT") {
                    Reply::json(&fixture("synthetic", "queue_continuation.json"))
                } else if body.get("playlistId").and_then(|v| v.as_str())
                    == Some("RDAMVMfRyhqobl0sk")
                {
                    Reply::json(&fixture("live", "queue_radio.json"))
                } else {
                    Reply::json(&fixture("live", "queue.json"))
                }
            }
            "account/account_menu" => Reply::json(&fixture("synthetic", "account.json")),
            "like/like" | "like/dislike" | "like/removelike" => {
                Reply::json(&fixture("synthetic", "like_ok.json"))
            }
            "browse/edit_playlist" => Reply::json(&fixture("synthetic", "playlist_edit_ok.json")),
            "playlist/create" => Reply::json(&fixture("synthetic", "playlist_create.json")),
            "playlist/delete" => Reply::json("{}"),
            "feedback" => Reply::json(&fixture("synthetic", "feedback_ok.json")),
            "subscription/subscribe" | "subscription/unsubscribe" => {
                Reply::json(&fixture("synthetic", "like_ok.json"))
            }
            _ => Reply::status(404),
        }
    })
}
