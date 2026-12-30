//! Test support for `ytm-update`: a tiny HTTP server, a ZIP builder and an Ed25519 key.
//!
//! The archive writer and the key live here rather than in the crate's unit tests so the
//! integration tests can build a complete release (manifest + archive + signature) and serve
//! it to the updater exactly as a real feed would.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use ytm_update::{PRODUCT, UpdateManifest, manifest};

/// A response the test server sends.
#[derive(Debug, Clone)]
pub struct Reply {
    /// Status code.
    pub status: u16,
    /// Body bytes.
    pub body: Vec<u8>,
    /// Delay before responding.
    pub delay: Duration,
    /// Hang without answering (for timeouts).
    pub hang: bool,
    /// Extra response header lines (`Name: value`).
    pub headers: Vec<String>,
}

#[allow(dead_code)]
impl Reply {
    /// A `200` with `body`.
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            delay: Duration::ZERO,
            hang: false,
            headers: Vec::new(),
        }
    }

    /// A reply with a status and no body.
    pub fn status(status: u16) -> Self {
        Self { status, body: Vec::new(), delay: Duration::ZERO, hang: false, headers: Vec::new() }
    }

    /// Never answers.
    pub fn hanging() -> Self {
        Self {
            status: 200,
            body: Vec::new(),
            delay: Duration::ZERO,
            hang: true,
            headers: Vec::new(),
        }
    }
}

/// A request the server received.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RecordedRequest {
    /// Path, with the query.
    pub path: String,
    /// Lowercased header names mapped to their values.
    pub headers: std::collections::BTreeMap<String, String>,
}

#[allow(dead_code)]
impl RecordedRequest {
    /// One header value by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

/// Per-request reply chooser.
pub type Handler = Arc<dyn Fn(&RecordedRequest) -> Reply + Send + Sync>;

/// A running local HTTP server.
pub struct TestServer {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl TestServer {
    /// Serves `reply` for every request.
    pub fn start(reply: Reply) -> Self {
        Self::start_with(Arc::new(move |_| reply.clone()))
    }

    /// Serves a reply chosen per request.
    pub fn start_with(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        std::thread::spawn(move || {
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
        });
        Self { port, requests }
    }

    /// `http://127.0.0.1:<port>`.
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Every request received so far.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().map(|requests| requests.clone()).unwrap_or_default()
    }
}

fn serve(mut stream: TcpStream, handler: Handler, recorded: Arc<Mutex<Vec<RecordedRequest>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(clone) = stream.try_clone() else { return };
    let mut reader = BufReader::new(clone);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut content_length = 0usize;
    let mut headers = std::collections::BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.insert(name, value);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body);
    }
    let mut parts = request_line.split_whitespace();
    let _method = parts.next().unwrap_or("");
    let request = RecordedRequest { path: parts.next().unwrap_or("").to_owned(), headers };
    let reply = handler(&request);
    if let Ok(mut recorded) = recorded.lock() {
        recorded.push(request);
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
        302 => "Found",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Unknown",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len()
    );
    for header in &reply.headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&reply.body);
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// An Ed25519 key pair for signing test manifests.
pub struct TestKey {
    pair: Ed25519KeyPair,
}

impl TestKey {
    /// Generates a fresh key.
    pub fn new() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate key");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse key");
        Self { pair }
    }

    /// The public key as 64 hex characters, the form `FeedConfig` takes.
    pub fn public_hex(&self) -> String {
        hex::encode(self.pair.public_key().as_ref())
    }

    /// Signs `manifest` in place.
    pub fn sign(&self, manifest: &mut UpdateManifest) {
        let signature = self.pair.sign(manifest.signed_payload().as_bytes());
        manifest.signature = Some(hex::encode(signature.as_ref()));
    }
}

/// Builds an archive of `(name, contents, deflate)` entries.
pub fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, data, deflate) in entries {
        let offset = out.len() as u32;
        let (method, stored, crc, size): (u16, Vec<u8>, u32, u32) = if *deflate {
            (
                8,
                miniz_oxide::deflate::compress_to_vec(data, 6),
                crc32fast::hash(data),
                data.len() as u32,
            )
        } else {
            (0, data.to_vec(), crc32fast::hash(data), data.len() as u32)
        };
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&stored);
        directory.extend_from_slice(b"PK\x01\x02");
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&method.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&crc.to_le_bytes());
        directory.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        directory.extend_from_slice(&size.to_le_bytes());
        directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u32.to_le_bytes());
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&directory);
    let cd_size = directory.len() as u32;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Builds a signed manifest for `archive`, offered as `version`, pointing at `url`.
pub fn signed_manifest(key: &TestKey, version: &str, url: &str, archive: &[u8]) -> UpdateManifest {
    let mut manifest = UpdateManifest {
        version: version.to_owned(),
        name: version.to_owned(),
        notes: format!("## VYRO {version}\n- staged update"),
        pub_date: "2026-12-24T00:00:00Z".to_owned(),
        url: url.to_owned(),
        download_url: None,
        sha256: manifest::sha256_hex(archive),
        size: Some(archive.len() as u64),
        product: PRODUCT.to_owned(),
        signature: None,
    };
    key.sign(&mut manifest);
    manifest
}

/// A throwaway directory that removes itself.
pub struct TempDir(pub std::path::PathBuf);

impl TempDir {
    /// Creates `<temp>/ytm-update-it-<name>-<pid>`.
    pub fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("ytm-update-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
