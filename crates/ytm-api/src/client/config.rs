//! Client configuration and the session-change callback.
//!
//! Defaults target the real YouTube Music web API over HTTPS with one shared,
//! pooled HTTP agent. Tests point [`ClientConfig::base_url`] at an exact loopback
//! origin (`ClientConfig::with_loopback_test_base_url`) which is the only case in
//! which the client permits plain HTTP or discloses session cookies to a
//! non-YouTube host.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::session::Session;

/// The production API origin.
pub const DEFAULT_BASE_URL: &str = "https://music.youtube.com";

/// The desktop browser User-Agent the request shape was verified against.
///
/// This is sent to the InnerTube API as `WEB_REMIX`. It is not used to evade a
/// browser check, bot challenge or attestation gate.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

/// What happened to the signed-in session while a request was in flight.
///
/// The app can install a [`SessionCallback`] and keep one current in-memory
/// `Session`. `Rotated` carries a new copy built from the existing cookies plus
/// the response's accepted `Set-Cookie` values. `Expired` means YouTube rejected
/// the session and the client has already cleared its own copy; the app should
/// drop its copy and show the sign-in prompt. Secret cookie values are never
/// logged by the callback machinery.
#[derive(Clone)]
// Rare and short-lived: boxing the session would only complicate every match.
#[allow(clippy::large_enum_variant)]
pub enum SessionUpdate {
    /// The session cookie jar rotated; replace the app's session with this one.
    Rotated(Session),
    /// YouTube rejected the session (`logged_in=0` on a read or HTTP 401).
    Expired,
}

impl fmt::Debug for SessionUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rotated(session) => f.debug_tuple("Rotated").field(session).finish(),
            Self::Expired => f.write_str("Expired"),
        }
    }
}

/// Callback invoked off the UI thread when the client rotates or loses a session.
///
/// The callback should be cheap and must not block on the UI thread.
pub type SessionCallback = Arc<dyn Fn(SessionUpdate) + Send + Sync>;

/// Configuration for [`crate::client::InnerTubeClient`].
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// Scheme, host and optional port. Defaults to `https://music.youtube.com`.
    pub base_url: String,
    /// `User-Agent` header sent to YouTube Music.
    pub user_agent: String,
    /// Whole-request timeout (connect, send and body read).
    pub timeout: Duration,
    /// Connection/TLS handshake budget inside [`Self::timeout`].
    pub connect_timeout: Duration,
    /// Upper bound on a response body (after transparent gzip decoding).
    pub max_body_bytes: usize,
    /// Maximum attempts for an idempotent read (including the first). Writes are
    /// always attempted exactly once.
    pub max_read_attempts: u32,
    /// Base delay between retryable read attempts; doubles per attempt.
    pub retry_base_delay: Duration,
    /// Maximum redirects followed for one request (only to credential-eligible
    /// origins; cross-host redirects away from the allowlist are refused).
    pub max_redirects: u32,
    /// Default back-off window after HTTP 429 without `Retry-After`.
    pub rate_limit_backoff: Duration,
    /// Back-off window after a bot-check response (HTTP 403 challenge).
    pub bot_check_backoff: Duration,
    /// Number of lazily-started HTTP worker threads.
    pub worker_threads: usize,
    /// Test-only: allow an exact `http://127.0.0.1:<port>` / `http://localhost:<port>`
    /// base origin. Credentials are still restricted to that exact origin.
    pub allow_insecure_loopback_tests: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            timeout: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(6),
            max_body_bytes: 16 * 1024 * 1024,
            max_read_attempts: 3,
            retry_base_delay: Duration::from_millis(150),
            max_redirects: 2,
            rate_limit_backoff: Duration::from_secs(10),
            bot_check_backoff: Duration::from_secs(60),
            worker_threads: 4,
            allow_insecure_loopback_tests: false,
        }
    }
}

impl ClientConfig {
    /// Sets the API origin (no trailing slash is required).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    /// Points the client at a local fake HTTP server.
    ///
    /// Plain HTTP is only accepted for an exact loopback origin and only when this
    /// constructor is used; production configuration stays HTTPS-only.
    pub fn with_loopback_test_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self.allow_insecure_loopback_tests = true;
        self
    }

    /// Sets the whole-request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the maximum read attempts.
    pub fn with_max_read_attempts(mut self, attempts: u32) -> Self {
        self.max_read_attempts = attempts.max(1);
        self
    }

    /// Sets the base retry delay.
    pub fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    /// Sets the response body cap.
    pub fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes.max(1);
        self
    }

    /// The configured origin without a trailing slash.
    pub fn origin(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }

    /// Joins an API path (which starts with `/`) to the configured origin.
    pub(crate) fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.origin(), path)
    }
}
