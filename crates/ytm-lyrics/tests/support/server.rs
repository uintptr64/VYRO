//! A tiny HTTP/1.1 server for tests.
//!
//! `ytm-lyrics` talks to `https://music.youtube.com`, so the tests must be able to point it at
//! `http://127.0.0.1:<port>` and answer with whatever the real endpoint does: real payloads,
//! malformed JSON, a slow body, a status error or a truncated response. This server is just
//! enough HTTP/1.1 for that, on `std::net`, with no dependency and no port assumption (it
//! binds `127.0.0.1:0` and reports the port).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the server should answer with.
#[derive(Debug, Clone)]
pub struct Reply {
    /// Status code.
    pub status: u16,
    /// Response body.
    pub body: Vec<u8>,
    /// Extra headers, one `Name: value` string each.
    pub headers: Vec<String>,
    /// How long to wait before sending the response.
    pub delay: Duration,
    /// When set, send this many body bytes and then close the connection.
    pub truncate_after: Option<usize>,
    /// When set, ignore the connection entirely (the client's timeout must fire).
    pub hang: bool,
}

impl Reply {
    /// A `200` with `body`.
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            headers: vec!["Content-Type: application/json".to_owned()],
            delay: Duration::ZERO,
            truncate_after: None,
            hang: false,
        }
    }

    /// A reply with a non-200 status.
    pub fn status(status: u16) -> Self {
        Self { status, body: Vec::new(), ..Self::ok(Vec::new()) }
    }

    /// Adds a delay before the response.
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Sends only the first `bytes` bytes of the body, then closes.
    pub fn truncated(mut self, bytes: usize) -> Self {
        self.truncate_after = Some(bytes);
        self
    }

    /// Sends nothing at all.
    pub fn hanging() -> Self {
        Self { hang: true, ..Self::ok(Vec::new()) }
    }
}

/// One request the server received.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    /// Request line, e.g. `POST /youtubei/v1/browse HTTP/1.1`.
    pub request_line: String,
    /// Header lines, lowercase names.
    pub headers: Vec<String>,
    /// The body.
    pub body: Vec<u8>,
}

impl RecordedRequest {
    /// The method (`POST`, …).
    pub fn method(&self) -> &str {
        self.request_line.split(' ').next().unwrap_or("")
    }

    /// The path.
    pub fn path(&self) -> &str {
        self.request_line.split(' ').nth(1).unwrap_or("")
    }

    /// A header value by lowercase name.
    pub fn header(&self, name: &str) -> Option<&str> {
        let prefix = format!("{name}:");
        self.headers
            .iter()
            .find(|header| header.starts_with(&prefix))
            .map(|header| header[prefix.len()..].trim())
    }
}

/// Decides the reply for one request (called on the serving thread).
pub type Handler = Arc<dyn Fn(&RecordedRequest) -> Reply + Send + Sync>;

/// A running test server. Dropping it leaks its accept thread, which exits when the process
/// does; the listener is non-blocking so nothing hangs at exit.
pub struct TestServer {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl TestServer {
    /// Starts a server that answers every request with `reply`.
    pub fn start(reply: Reply) -> Self {
        Self::start_with(Arc::new(move |_| reply.clone()))
    }

    /// Starts a server whose reply is chosen per request, e.g. by `browseId`.
    pub fn start_with(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        std::thread::Builder::new()
            .name("lyrics-test-server".to_owned())
            .spawn(move || {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let handler = Arc::clone(&handler);
                            let recorded = Arc::clone(&recorded);
                            std::thread::spawn(move || serve(stream, handler, recorded));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn server");
        Self { port, requests }
    }

    /// The base URL to point a client at.
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Every request received so far.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().map(|requests| requests.clone()).unwrap_or_default()
    }

    /// Waits until at least `count` requests have arrived, or the timeout passes.
    pub fn wait_for_requests(&self, count: usize, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if self.requests().len() >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }
}

fn serve(mut stream: TcpStream, handler: Handler, recorded: Arc<Mutex<Vec<RecordedRequest>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(clone) => clone,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        }
        headers.push(lower);
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        use std::io::Read;
        let _ = reader.read_exact(&mut body);
    }
    let request =
        RecordedRequest { request_line: request_line.trim_end().to_owned(), headers, body };
    let reply = handler(&request);
    if let Ok(mut requests) = recorded.lock() {
        requests.push(request);
    }
    if reply.hang {
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    if !reply.delay.is_zero() {
        std::thread::sleep(reply.delay);
    }
    let reason = match reply.status {
        200 => "OK",
        204 => "No Content",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len()
    );
    for header in &reply.headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    match reply.truncate_after {
        Some(limit) => {
            let cut = limit.min(reply.body.len());
            let _ = stream.write_all(&reply.body[..cut]);
        }
        None => {
            let _ = stream.write_all(&reply.body);
        }
    }
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}
