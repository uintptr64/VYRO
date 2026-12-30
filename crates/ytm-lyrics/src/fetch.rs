//! The HTTP side: an anonymous `POST /youtubei/v1/browse` request (F204).
//!
//! The request body is JSON with the track's lyrics browse id and an `ANDROID_MUSIC`
//! client context (`CLIENT_NAME` and `CLIENT_VERSION`). The old implementation made
//! this call from the webview and therefore used that session's cookies. A native
//! client has no webview session, so it sends neither cookies nor account headers;
//! the request stays anonymous and works for tracks whose lyrics are public. Keeping
//! the same endpoint and two-field body shape reaches the same server path.
//!
//! # Cancellation
//!
//! A track change cancels the request in flight (spec §11.10: the lyrics fetch restarts when
//! the browse id changes). Cancellation is cooperative and checked at every point that can
//! block: before connecting, before sending, after the status line and every 8 KiB while the
//! body streams. That is not `abort()` on a socket (which needs unsafe or a custom transport),
//! but a cancelled fetch returns [`LyricsError::Cancelled`] within one read, which is milliseconds
//! even on a slow connection.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use ureq::Agent;
use ureq::tls::{TlsConfig, TlsProvider};

use crate::model::Lyrics;
use crate::parse::{ParseError, from_browse_response};

/// The client name the original sent.
pub const CLIENT_NAME: &str = "ANDROID_MUSIC";
/// The client version the original sent.
pub const CLIENT_VERSION: &str = "7.12.5";
/// The endpoint path relative to the music host.
pub const BROWSE_PATH: &str = "/youtubei/v1/browse";
/// The default base URL.
pub const DEFAULT_BASE_URL: &str = "https://music.youtube.com";
/// How long one fetch may take before it is abandoned.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// How much body this client will read before giving up (a real timed-lyrics response is ~650 KiB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Why a lyrics fetch failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LyricsError {
    /// The transport failed (DNS, connection reset, TLS, …).
    Http(String),
    /// The server answered with a non-200 status.
    Status(u16),
    /// The request or the body read hit the configured timeout.
    Timeout,
    /// The body was not a lyrics payload this parser understands.
    Malformed(ParseError),
    /// The body exceeded [`LyricsConfig::max_body_bytes`].
    TooLarge,
    /// The fetch was cancelled (a track change, or a caller's token).
    Cancelled,
    /// The browse id was empty or otherwise unusable.
    InvalidBrowseId,
    /// The TLS/agent configuration could not be built.
    Config(String),
}

impl std::fmt::Display for LyricsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LyricsError::Http(reason) => write!(f, "lyrics request failed: {reason}"),
            LyricsError::Status(status) => write!(f, "lyrics server returned HTTP {status}"),
            LyricsError::Timeout => f.write_str("lyrics request timed out"),
            LyricsError::Malformed(error) => write!(f, "malformed lyrics response: {error}"),
            LyricsError::TooLarge => f.write_str("lyrics response was too large"),
            LyricsError::Cancelled => f.write_str("lyrics request was cancelled"),
            LyricsError::InvalidBrowseId => f.write_str("the lyrics browse id is empty"),
            LyricsError::Config(reason) => write!(f, "cannot configure the HTTP client: {reason}"),
        }
    }
}

impl std::error::Error for LyricsError {}

impl From<ParseError> for LyricsError {
    fn from(error: ParseError) -> Self {
        LyricsError::Malformed(error)
    }
}

/// How the client talks to YouTube Music.
#[derive(Debug, Clone)]
pub struct LyricsConfig {
    /// Scheme and host, no trailing slash. `http://127.0.0.1:PORT` in tests.
    pub base_url: String,
    /// Whole-request timeout.
    pub timeout: Duration,
    /// Upper bound on the response body.
    pub max_body_bytes: usize,
    /// `User-Agent` header. Sent as a desktop browser would, since the anonymous endpoint is
    /// the same one the page called and it has never liked an empty agent.
    pub user_agent: String,
}

impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            timeout: DEFAULT_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            user_agent: format!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) VYRO/{}",
                env!("CARGO_PKG_VERSION")
            ),
        }
    }
}

impl LyricsConfig {
    /// A configuration pointing at a test server.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    /// Sets the whole-request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the body-size cap.
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes.max(1);
        self
    }
}

/// Cancels an in-flight fetch. Cheap to clone; every clone observes the same flag.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// A fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// A token that is never cancelled.
    pub fn never() -> Self {
        Self::new()
    }

    /// Cancels the fetch (idempotent).
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// The rustls crypto provider.
///
/// `ring`, not `aws-lc-rs`: `ring` builds with nothing but a C compiler, while aws-lc-sys needs
/// cmake and nasm on Windows, which is not something a desktop app's build machine should be
/// assumed to have. rustls 0.23.48 marked the ring provider deprecated because ring has no
/// post-quantum key exchange; TLS 1.3 with X25519 and the standard TLS 1.2 suites are entirely
/// sufficient for an anonymous lyrics fetch, and the deprecation is contained here.
#[allow(deprecated)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The anonymous lyrics HTTP client.
#[derive(Debug, Clone)]
pub struct LyricsClient {
    /// Built on the first fetch: lyrics are only requested after a track loads,
    /// never during startup.
    agent: Arc<OnceLock<Agent>>,
    config: LyricsConfig,
}

impl LyricsClient {
    /// Builds a client with the given configuration.
    pub fn new(config: LyricsConfig) -> Result<Self, LyricsError> {
        Ok(Self { agent: Arc::new(OnceLock::new()), config })
    }

    fn agent(&self) -> &Agent {
        self.agent.get_or_init(|| {
            let provider = crypto_provider();
            let tls = TlsConfig::builder()
                .provider(TlsProvider::Rustls)
                .unversioned_rustls_crypto_provider(provider)
                .build();
            Agent::config_builder()
                .tls_config(tls)
                .timeout_global(Some(self.config.timeout))
                // A 4xx/5xx is inspected for its status here rather than turned into an opaque
                // transport error, so the message can say which code came back.
                .http_status_as_error(false)
                .max_redirects(0)
                .build()
                .into()
        })
    }

    /// The configuration this client was built with.
    pub fn config(&self) -> &LyricsConfig {
        &self.config
    }

    /// The JSON body the request sends: the original's two fields, nothing else.
    pub fn request_body(browse_id: &str) -> Value {
        json!({
            "browseId": browse_id,
            "context": {
                "client": {
                    "clientName": CLIENT_NAME,
                    "clientVersion": CLIENT_VERSION
                }
            }
        })
    }

    /// Fetches lyrics for `browse_id`.
    ///
    /// `Ok(None)` means YouTube Music answered that this track has no lyrics.
    pub fn fetch(
        &self,
        browse_id: &str,
        cancel: &CancelToken,
    ) -> Result<Option<Lyrics>, LyricsError> {
        if browse_id.trim().is_empty() {
            return Err(LyricsError::InvalidBrowseId);
        }
        if cancel.is_cancelled() {
            return Err(LyricsError::Cancelled);
        }
        let url = format!("{}{}", self.config.base_url, BROWSE_PATH);
        let body = Self::request_body(browse_id).to_string();
        let response = self
            .agent()
            .post(&url)
            .header("Content-Type", "application/json")
            .header("User-Agent", &self.config.user_agent)
            .header("Accept", "application/json")
            .header("Origin", &self.config.base_url)
            .send(body.as_str())
            .map_err(map_error)?;
        if cancel.is_cancelled() {
            return Err(LyricsError::Cancelled);
        }
        let status = response.status().as_u16();
        if status != 200 {
            return Err(LyricsError::Status(status));
        }
        let mut response = response;
        let bytes = read_body(response.body_mut(), self.config.max_body_bytes, cancel)?;
        if cancel.is_cancelled() {
            return Err(LyricsError::Cancelled);
        }
        from_browse_response(browse_id, &bytes).map_err(LyricsError::Malformed)
    }
}

/// Reads the body in chunks, honouring the size limit and the cancellation token.
fn read_body(
    body: &mut ureq::Body,
    max_bytes: usize,
    cancel: &CancelToken,
) -> Result<Vec<u8>, LyricsError> {
    let mut reader = body.as_reader();
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(LyricsError::Cancelled);
        }
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => return Err(map_io_error(&error)),
        };
        if bytes.len() + read > max_bytes {
            return Err(LyricsError::TooLarge);
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    Ok(bytes)
}

/// Maps a `ureq` error to the crate's error enum.
fn map_error(error: ureq::Error) -> LyricsError {
    match error {
        ureq::Error::StatusCode(status) => LyricsError::Status(status),
        ureq::Error::Timeout(_) => LyricsError::Timeout,
        ureq::Error::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            LyricsError::Timeout
        }
        ureq::Error::Io(error) if is_timeout(&error) => LyricsError::Timeout,
        other => LyricsError::Http(other.to_string()),
    }
}

/// Maps an I/O error from the body reader.
fn map_io_error(error: &std::io::Error) -> LyricsError {
    if error.kind() == std::io::ErrorKind::TimedOut || is_timeout(error) {
        LyricsError::Timeout
    } else {
        LyricsError::Http(error.to_string())
    }
}

/// Whether an I/O error is a timeout (its source chain may be the timeout type).
fn is_timeout(error: &std::io::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        let text = current.to_string();
        if text.contains("timed out") || text.contains("timeout") {
            return true;
        }
        source = current.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_body_matches_the_original_two_fields() {
        let body = LyricsClient::request_body("MPLYt_abc");
        assert_eq!(
            body,
            json!({
                "browseId": "MPLYt_abc",
                "context": {
                    "client": { "clientName": "ANDROID_MUSIC", "clientVersion": "7.12.5" }
                }
            })
        );
        assert_eq!(body.as_object().map(|object| object.len()), Some(2));
    }

    #[test]
    fn a_cancel_token_cancels_every_clone_and_only_once_it_is_cancelled() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        token.cancel();
        assert!(clone.is_cancelled());
        clone.cancel();
        assert!(token.is_cancelled());
        assert!(!CancelToken::never().is_cancelled());
    }

    #[test]
    fn the_default_config_points_at_music_youtube() {
        let config = LyricsConfig::default();
        assert_eq!(config.base_url, "https://music.youtube.com");
        assert_eq!(config.timeout, Duration::from_secs(10));
        assert_eq!(config.max_body_bytes, 4 * 1024 * 1024);
    }

    #[test]
    fn an_empty_browse_id_is_rejected_before_any_network_use() {
        let client = LyricsClient::new(LyricsConfig::default()).expect("client");
        assert_eq!(client.fetch("", &CancelToken::new()), Err(LyricsError::InvalidBrowseId));
        assert_eq!(client.fetch("   ", &CancelToken::new()), Err(LyricsError::InvalidBrowseId));
    }

    #[test]
    fn an_already_cancelled_token_stops_the_fetch_immediately() {
        let token = CancelToken::new();
        token.cancel();
        let client = LyricsClient::new(LyricsConfig::default().with_base_url("http://127.0.0.1:1"))
            .expect("client");
        assert_eq!(client.fetch("MPLYt_abc", &token), Err(LyricsError::Cancelled));
    }
}
