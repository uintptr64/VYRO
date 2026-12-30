//! Blocking HTTPS transport for InnerTube metadata and ranged media requests.
//!
//! One pooled `ureq` agent, no automatic redirects (credentials must never follow
//! a redirect to another host). Politeness lives in the resolver; the one repeat
//! made here is for a request a dead reused connection never answered.
//! Response bodies for metadata are capped; media is streamed through a bounded
//! reader, never buffered whole.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::io::Read;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ureq::config::{Config as UreqConfig, IpFamily};
use ureq::tls::{TlsConfig, TlsProvider};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
    time::Duration as UreqDuration,
};

thread_local! {
    static CURRENT_CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    /// Resolved addresses of the connection this thread opened last.
    static NEW_CONNECTION: RefCell<Option<Vec<SocketAddr>>> = const { RefCell::new(None) };
    /// The request this thread just made got nothing from a reused connection.
    static SILENT_REUSE: Cell<bool> = const { Cell::new(false) };
    /// Reused connections are not to be taken: a request is being repeated.
    static FRESH_ONLY: Cell<bool> = const { Cell::new(false) };
}

/// A reused connection that has sent nothing this long after a request is taken
/// for dead: servers and middle boxes drop idle ones without a word.
const REUSED_FIRST_BYTE: Duration = Duration::from_millis(2500);

/// Makes the request, and makes it once more on a new connection if a reused
/// one failed or stayed silent. Nothing that was answered is repeated. `again`
/// counts the repeat against the request limits and may forbid it.
fn repeat_if_dropped<T>(
    again: &dyn Fn() -> bool,
    call: impl Fn() -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    SILENT_REUSE.set(false);
    let result = call();
    if result.is_ok() || !SILENT_REUSE.replace(false) || current_cancelled() || !again() {
        return result;
    }
    ytm_log::info!("a reused connection gave no answer; asking once more on a new one");
    FRESH_ONLY.set(true);
    let result = call();
    FRESH_ONLY.set(false);
    result
}

/// Runs `f` with the current thread's HTTP requests bound to `cancel`.
/// Cancellation is checked before connecting and in 50 ms I/O slices, so an
/// in-flight metadata or media request aborts promptly on switch/sign-out.
pub fn with_cancel_token<T>(cancel: Option<Arc<AtomicBool>>, f: impl FnOnce() -> T) -> T {
    struct Guard(Option<Arc<AtomicBool>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            let previous = self.0.take();
            CURRENT_CANCEL.with(|cell| *cell.borrow_mut() = previous);
        }
    }
    let previous = CURRENT_CANCEL.with(|cell| cell.replace(cancel));
    let _guard = Guard(previous);
    f()
}

fn current_cancelled() -> bool {
    CURRENT_CANCEL
        .with(|cell| cell.borrow().as_ref().is_some_and(|cancel| cancel.load(Ordering::Relaxed)))
}

#[derive(Debug)]
struct CancelConnector;

impl<In: Transport> Connector<In> for CancelConnector {
    type Out = CancelTransport<In>;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if chained.is_some() {
            NEW_CONNECTION.with(|cell| *cell.borrow_mut() = Some(details.addrs.to_vec()));
        }
        Ok(chained.map(|inner| CancelTransport { inner, answered: false, waiting: None }))
    }
}

struct CancelTransport<In: Transport> {
    inner: In,
    /// Something has arrived on this connection: a later request reuses it.
    answered: bool,
    /// On a reused connection, since when the first byte is awaited.
    waiting: Option<Instant>,
}

impl<In: Transport> fmt::Debug for CancelTransport<In> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CancelTransport").field(&self.inner).finish()
    }
}

fn cancel_error() -> ureq::Error {
    // Not `Interrupted`: reading a body retries that for ever.
    ureq::Error::Io(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "request cancelled"))
}

fn remaining(total: UreqDuration, elapsed: Duration) -> Option<Duration> {
    match total {
        UreqDuration::Exact(limit) => Some(limit.saturating_sub(elapsed)),
        UreqDuration::NotHappening => None,
    }
}

const CANCEL_SLICE: Duration = Duration::from_millis(50);

impl<In: Transport> CancelTransport<In> {
    /// The connection failed; on a reused one before any byte, say so.
    fn failed(&self, error: ureq::Error) -> ureq::Error {
        if self.waiting.is_some() && !current_cancelled() {
            SILENT_REUSE.set(true);
        }
        error
    }

    fn slice_timeout(
        &self,
        timeout: NextTimeout,
        started: Instant,
    ) -> Result<NextTimeout, ureq::Error> {
        if current_cancelled() {
            return Err(cancel_error());
        }
        let left = remaining(timeout.after, started.elapsed());
        if left.is_some_and(|d| d.is_zero()) {
            return Err(ureq::Error::Timeout(timeout.reason));
        }
        let slice = left.map(|d| d.min(CANCEL_SLICE)).unwrap_or(CANCEL_SLICE);
        Ok(NextTimeout {
            after: UreqDuration::Exact(slice),
            reason: timeout.reason,
            per_read: timeout.per_read,
            per_write: timeout.per_write,
        })
    }
}

impl<In: Transport> Transport for CancelTransport<In> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let started = Instant::now();
        if self.answered {
            self.waiting = Some(started);
        }
        loop {
            let slice = self.slice_timeout(timeout, started)?;
            match self.inner.transmit_output(amount, slice) {
                Ok(()) => {
                    if self.answered {
                        self.waiting = Some(Instant::now());
                    }
                    return Ok(());
                }
                Err(ureq::Error::Timeout(_)) => {
                    if current_cancelled() {
                        return Err(cancel_error());
                    }
                    let left = remaining(timeout.after, started.elapsed());
                    if left.is_some_and(|d| d.is_zero()) {
                        return Err(self.failed(ureq::Error::Timeout(timeout.reason)));
                    }
                }
                Err(error) => return Err(self.failed(error)),
            }
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let started = Instant::now();
        loop {
            // The slices below restart the inner transport's per-read clock, so
            // the limit on silence is enforced here.
            if timeout
                .per_read
                .and_then(|limit| remaining(limit, started.elapsed()))
                .is_some_and(|left| left.is_zero())
            {
                return Err(self.failed(ureq::Error::Timeout(timeout.reason)));
            }
            if self.waiting.is_some_and(|since| since.elapsed() >= REUSED_FIRST_BYTE) {
                return Err(self.failed(ureq::Error::Timeout(timeout.reason)));
            }
            let slice = self.slice_timeout(timeout, started)?;
            match self.inner.await_input(slice) {
                Ok(true) => {
                    self.answered = true;
                    self.waiting = None;
                    return Ok(true);
                }
                // Closed without a word.
                Ok(false) => {
                    if self.waiting.is_some() {
                        SILENT_REUSE.set(true);
                    }
                    return Ok(false);
                }
                Err(ureq::Error::Timeout(_)) => {
                    if current_cancelled() {
                        return Err(cancel_error());
                    }
                    let left = remaining(timeout.after, started.elapsed());
                    if left.is_some_and(|d| d.is_zero()) {
                        return Err(self.failed(ureq::Error::Timeout(timeout.reason)));
                    }
                }
                Err(error) => return Err(self.failed(error)),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        // The pool asks this before it hands a connection out again.
        if FRESH_ONLY.get() && self.answered {
            return false;
        }
        !current_cancelled() && self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

fn cancellable_agent(config: UreqConfig) -> ureq::Agent {
    let connector = DefaultConnector::default().chain(CancelConnector);
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

use crate::error::NativeAudioError;
use crate::session::parse_origin;

/// An unused connection is kept this long, so the next click, the next range
/// of a song and the next song on the same host pay no new TCP and TLS
/// handshake. Under the few minutes after which servers close them; a closed
/// one is noticed before it is reused.
const IDLE_CONNECTION: Duration = Duration::from_secs(120);

/// A media read that delivers nothing for this long is dropped and repeated.
const MEDIA_QUIET_LIMIT: Duration = Duration::from_millis(3500);

static TLS_PROVIDER: OnceLock<std::sync::Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();

fn crypto_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    TLS_PROVIDER
        .get_or_init(|| {
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            // Ignore the error if another crate in the process already installed it.
            let _ = provider.clone().install_default();
            std::sync::Arc::new(provider)
        })
        .clone()
}

/// Transport error before it is mapped to a domain error.
#[derive(Debug, Clone)]
pub enum HttpError {
    /// DNS/TLS/connection failure or timeout.
    Network(String),
    /// Non-success HTTP status.
    Status {
        /// HTTP status code.
        status: u16,
        /// `Retry-After` header in seconds, if present.
        retry_after: Option<u64>,
        /// Short, URL-free detail.
        detail: String,
    },
}

impl HttpError {
    /// Builds a transport/network error.
    pub fn network(detail: impl Into<String>) -> Self {
        Self::Network(detail.into())
    }
}

impl From<HttpError> for NativeAudioError {
    fn from(err: HttpError) -> Self {
        match err {
            HttpError::Network(detail) => {
                Self::Resolution(crate::error::ResolutionError::Network { detail })
            }
            HttpError::Status { status, retry_after, detail } => {
                if status == 429 {
                    Self::Resolution(crate::error::ResolutionError::RateLimited {
                        retry_after_secs: retry_after,
                    })
                } else if status == 403 {
                    Self::Resolution(crate::error::ResolutionError::Blocked { reason: detail })
                } else if status == 401 {
                    Self::Resolution(crate::error::ResolutionError::LoginRequired {
                        reason: detail,
                    })
                } else {
                    Self::Resolution(crate::error::ResolutionError::Http { status, detail })
                }
            }
        }
    }
}

/// Small response for metadata requests.
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// `Content-Type` header, if present.
    pub content_type: Option<String>,
    /// `Retry-After` header in seconds, if present.
    pub retry_after: Option<u64>,
    /// Response body (capped by the configured maximum).
    pub body: Vec<u8>,
}

/// Streaming response for a ranged media GET.
pub struct RangeResponse {
    /// HTTP status (200 or 206).
    pub status: u16,
    /// Total resource length from `Content-Range`, if given.
    pub total_len: Option<u64>,
    /// Length of this response body, if given.
    pub content_length: Option<u64>,
    /// Streaming body reader.
    pub reader: Box<dyn Read + Send>,
}

/// Shared HTTP client. Cheap to clone (ureq agent is reference-counted).
#[derive(Clone)]
pub struct Http {
    agent_api: ureq::Agent,
    agent_media: ureq::Agent,
    /// Media agents limited to one address family: a media URL carries the
    /// address the player request came from, so its family is followed.
    agent_media_v4: ureq::Agent,
    agent_media_v6: ureq::Agent,
    max_body_bytes: usize,
}

impl std::fmt::Debug for Http {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http").field("max_body_bytes", &self.max_body_bytes).finish()
    }
}

impl Http {
    /// Builds the agent with an explicit rustls `ring` provider (workspace policy).
    pub fn new(timeout: Duration, max_body_bytes: usize) -> Self {
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(crypto_provider())
            .build();
        let api_config = ureq::Agent::config_builder()
            .tls_config(tls.clone())
            .max_idle_age(IDLE_CONNECTION)
            .timeout_global(Some(timeout))
            .timeout_connect(Some(timeout.min(Duration::from_secs(8))))
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .accept_encoding("identity")
            .build();
        // Media responses stream for the length of a track, so they must not
        // have a whole-request deadline. Connect/header/read timeouts still bound
        // stalls.
        let media_config = |family: IpFamily| {
            ureq::Agent::config_builder()
                .tls_config(tls.clone())
                .ip_family(family)
                .max_idle_age(IDLE_CONNECTION)
                .timeout_global(None)
                .timeout_connect(Some(Duration::from_secs(8)))
                .timeout_recv_response(Some(Duration::from_secs(6)))
                .timeout_per_read(Some(MEDIA_QUIET_LIMIT))
                .timeout_per_write(Some(Duration::from_secs(15)))
                .http_status_as_error(false)
                .max_redirects(0)
                .max_redirects_will_error(false)
                .accept_encoding("identity")
                .build()
        };
        Self {
            agent_api: cancellable_agent(api_config),
            agent_media: cancellable_agent(media_config(IpFamily::Any)),
            agent_media_v4: cancellable_agent(media_config(IpFamily::Ipv4Only)),
            agent_media_v6: cancellable_agent(media_config(IpFamily::Ipv6Only)),
            max_body_bytes,
        }
    }

    /// POST JSON bytes. `headers` must already contain any session headers
    /// (built by [`crate::session::session_headers`] for allowed hosts only).
    /// With `again`, for requests that only read, one dropped reused connection
    /// is tried once more; see [`repeat_if_dropped`].
    pub fn post_json(
        &self,
        url: &str,
        body: &[u8],
        headers: &[(String, String)],
        again: Option<&dyn Fn() -> bool>,
    ) -> Result<HttpResponse, HttpError> {
        let send = || {
            let mut request = self.agent_api.post(url).header("Content-Type", "application/json");
            for (name, value) in headers {
                request = request.header(name.as_str(), value.as_str());
            }
            request.send(body)
        };
        let response = match repeat_if_dropped(again.unwrap_or(&|| false), send) {
            Ok(response) => response,
            Err(ureq::Error::Timeout(_)) => {
                return Err(HttpError::network("request timed out"));
            }
            Err(ureq::Error::Io(err)) => {
                return Err(HttpError::network(format!("transport error: {}", err.kind())));
            }
            Err(_) => return Err(HttpError::network("transport error")),
        };
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let retry_after = parse_retry_after(response.headers().get("retry-after"));
        let mut response = response;
        let mut body_bytes = Vec::new();
        if status == 200 {
            let mut reader = response.body_mut().as_reader();
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if body_bytes.len().saturating_add(read) > self.max_body_bytes {
                            return Err(HttpError::Status {
                                status: 502,
                                retry_after: None,
                                detail: "response body exceeded cap".to_owned(),
                            });
                        }
                        body_bytes.extend_from_slice(&buffer[..read]);
                    }
                    Err(err) => {
                        return Err(HttpError::network(format!("body read error: {}", err.kind())));
                    }
                }
            }
        }
        Ok(HttpResponse { status, content_type, retry_after, body: body_bytes })
    }

    /// GETs a public text resource (player script / iframe_api), capped at
    /// `max_bytes`. Never attaches credentials. Redirects are followed only to
    /// exact HTTPS YouTube script hosts (or the same loopback origin in tests).
    pub fn get_text(&self, url: &str, max_bytes: usize) -> Result<String, HttpError> {
        self.get_text_as(url, max_bytes, crate::script::PAGE_USER_AGENT)
    }

    /// [`Self::get_text`] with an explicit User-Agent.
    pub fn get_text_as(
        &self,
        url: &str,
        max_bytes: usize,
        user_agent: &str,
    ) -> Result<String, HttpError> {
        let original = url.to_owned();
        let mut current = url.to_owned();
        for _hop in 0..=3 {
            let response = match self
                .agent_api
                .get(&current)
                .header("Accept", "*/*")
                .header("Accept-Language", "en-US,en;q=0.9")
                .header("User-Agent", user_agent)
                .call()
            {
                Ok(response) => response,
                Err(ureq::Error::Timeout(_)) => {
                    return Err(HttpError::network("request timed out"));
                }
                Err(ureq::Error::Io(err)) => {
                    return Err(HttpError::network(format!("transport error: {}", err.kind())));
                }
                Err(_) => return Err(HttpError::network("transport error")),
            };
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(response.headers().get("retry-after"));
            if is_redirect(status) {
                let location =
                    response.headers().get("location").and_then(|value| value.to_str().ok());
                let Some(next) = location.and_then(|loc| resolve_redirect(&current, loc)) else {
                    return Err(HttpError::Status {
                        status,
                        retry_after,
                        detail: format!("HTTP {status} without an allowed redirect"),
                    });
                };
                if !redirect_allowed(&original, &next, RedirectKind::Text) {
                    return Err(HttpError::Status {
                        status,
                        retry_after,
                        detail: "redirect to a disallowed host".to_owned(),
                    });
                }
                current = next;
                continue;
            }
            if status != 200 {
                return Err(HttpError::Status {
                    status,
                    retry_after,
                    detail: format!("HTTP {status}"),
                });
            }
            let mut response = response;
            let mut reader = response.body_mut().as_reader();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if bytes.len().saturating_add(read) > max_bytes {
                            return Err(HttpError::Status {
                                status: 413,
                                retry_after: None,
                                detail: "response exceeded size cap".to_owned(),
                            });
                        }
                        bytes.extend_from_slice(&buffer[..read]);
                    }
                    Err(err) => {
                        return Err(HttpError::network(format!("body read error: {}", err.kind())));
                    }
                }
            }
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        Err(HttpError::Status {
            status: 310,
            retry_after: None,
            detail: "too many redirects".to_owned(),
        })
    }

    /// GETs a media resource (HLS playlist, init segment or media segment)
    /// whole, capped at `max_bytes`. Never attaches credentials. Redirects are
    /// followed only to allowed HTTPS media hosts (or the same loopback origin in
    /// tests).
    pub fn get_media_bytes(
        &self,
        url: &str,
        max_bytes: usize,
        user_agent: &str,
        again: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, HttpError> {
        let original = url.to_owned();
        let mut current = url.to_owned();
        for _hop in 0..=3 {
            let once = |agent: &ureq::Agent| {
                let mut request =
                    agent.get(&current).header("User-Agent", user_agent).header("Accept", "*/*");
                if let Some(origin) = crate::resolver::media_origin(user_agent) {
                    request =
                        request.header("Origin", origin).header("Referer", format!("{origin}/"));
                }
                NEW_CONNECTION.with(|cell| cell.borrow_mut().take());
                request.call()
            };
            let send = |agent: &ureq::Agent| repeat_if_dropped(again, || once(agent));
            let wanted = url_address(&current);
            let mut pinned = wanted.map(|ip| ip.is_ipv6());
            let mut result = send(match pinned {
                Some(false) => &self.agent_media_v4,
                Some(true) => &self.agent_media_v6,
                None => &self.agent_media,
            });
            if pinned.is_some() && result.as_ref().is_err_and(unreachable_family) {
                pinned = None;
                result = send(&self.agent_media);
            }
            trace_connection(0, wanted, pinned);
            let response = match result {
                Ok(response) => response,
                Err(ureq::Error::Timeout(_)) => {
                    return Err(HttpError::network("media request timed out"));
                }
                Err(ureq::Error::Io(err)) => {
                    return Err(HttpError::network(format!(
                        "media transport error: {}",
                        err.kind()
                    )));
                }
                Err(_) => return Err(HttpError::network("media transport error")),
            };
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(response.headers().get("retry-after"));
            if is_redirect(status) {
                let location =
                    response.headers().get("location").and_then(|value| value.to_str().ok());
                let Some(next) = location.and_then(|loc| resolve_redirect(&current, loc)) else {
                    return Err(HttpError::Status {
                        status,
                        retry_after,
                        detail: format!("media redirect HTTP {status} without a location"),
                    });
                };
                if !redirect_allowed(&original, &next, RedirectKind::Media) {
                    return Err(HttpError::Status {
                        status,
                        retry_after,
                        detail: "media redirect to a disallowed host".to_owned(),
                    });
                }
                current = next;
                continue;
            }
            if status != 200 {
                if status == 403 {
                    trace_refusal(response);
                }
                return Err(HttpError::Status {
                    status,
                    retry_after,
                    detail: format!("media request returned HTTP {status}"),
                });
            }
            let mut response = response;
            let mut reader = response.body_mut().as_reader();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if bytes.len().saturating_add(read) > max_bytes {
                            return Err(HttpError::Status {
                                status: 413,
                                retry_after: None,
                                detail: "media response exceeded size cap".to_owned(),
                            });
                        }
                        bytes.extend_from_slice(&buffer[..read]);
                    }
                    Err(err) => {
                        return Err(HttpError::network(format!(
                            "media body read error: {}",
                            err.kind()
                        )));
                    }
                }
            }
            return Ok(bytes);
        }
        Err(HttpError::Status {
            status: 310,
            retry_after: None,
            detail: "too many media redirects".to_owned(),
        })
    }

    /// Opens a ranged GET for `start..=last`, streamed with a bounded buffer by
    /// the caller. Never attaches credentials. Redirects are
    /// followed only to allowed HTTPS media hosts (or the same loopback origin in
    /// tests).
    pub fn get_range(
        &self,
        url: &str,
        start: u64,
        last: u64,
        user_agent: &str,
        again: &dyn Fn() -> bool,
    ) -> Result<RangeResponse, HttpError> {
        let original = url.to_owned();
        let mut current = url.to_owned();
        for _hop in 0..=3 {
            let range = format!("bytes={start}-{last}");
            let once = |agent: &ureq::Agent| {
                let mut request = agent
                    .get(&current)
                    .header("Range", &range)
                    .header("User-Agent", user_agent)
                    .header("Accept", "*/*");
                if let Some(origin) = crate::resolver::media_origin(user_agent) {
                    request =
                        request.header("Origin", origin).header("Referer", format!("{origin}/"));
                }
                NEW_CONNECTION.with(|cell| cell.borrow_mut().take());
                request.call()
            };
            let send = |agent: &ureq::Agent| repeat_if_dropped(again, || once(agent));
            let wanted = url_address(&current);
            let mut pinned = wanted.map(|ip| ip.is_ipv6());
            let mut result = send(match pinned {
                Some(false) => &self.agent_media_v4,
                Some(true) => &self.agent_media_v6,
                None => &self.agent_media,
            });
            // The host has no address of that family, or it cannot be reached.
            if pinned.is_some() && result.as_ref().is_err_and(unreachable_family) {
                pinned = None;
                result = send(&self.agent_media);
            }
            trace_connection(start, wanted, pinned);
            let response = match result {
                Ok(response) => response,
                Err(ureq::Error::Timeout(_)) => {
                    return Err(HttpError::network("media request timed out"));
                }
                Err(ureq::Error::Io(err)) => {
                    return Err(HttpError::network(format!(
                        "media transport error: {}",
                        err.kind()
                    )));
                }
                Err(_) => return Err(HttpError::network("media transport error")),
            };
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(response.headers().get("retry-after"));
            if is_redirect(status) {
                let location =
                    response.headers().get("location").and_then(|value| value.to_str().ok());
                let Some(next) = location.and_then(|loc| resolve_redirect(&current, loc)) else {
                    return Err(HttpError::Status {
                        status,
                        retry_after,
                        detail: format!("media redirect HTTP {status} without a location"),
                    });
                };
                if !redirect_allowed(&original, &next, RedirectKind::Media) {
                    return Err(HttpError::Status {
                        status,
                        retry_after,
                        detail: "media redirect to a disallowed host".to_owned(),
                    });
                }
                current = next;
                continue;
            }
            if status == 403 {
                trace_refusal(response);
                return Err(HttpError::Status {
                    status,
                    retry_after,
                    detail: format!("media request returned HTTP {status}"),
                });
            }
            if status != 200 && status != 206 {
                return Err(HttpError::Status {
                    status,
                    retry_after,
                    detail: format!("media request returned HTTP {status}"),
                });
            }
            let content_range = response
                .headers()
                .get("content-range")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let content_length = response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let total_len = content_range.as_deref().and_then(parse_content_range_total);
            let reader: Box<dyn Read + Send> = Box::new(response.into_body().into_reader());
            return Ok(RangeResponse { status, total_len, content_length, reader });
        }
        Err(HttpError::Status {
            status: 310,
            retry_after: None,
            detail: "too many media redirects".to_owned(),
        })
    }
}

fn family_name(v6: bool) -> &'static str {
    if v6 { "v6" } else { "v4" }
}

/// One query parameter of a URL, as written.
pub(crate) fn query_value<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    let (_, query) = url.split_once('?')?;
    query.split('&').find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

/// The `ip` parameter of a media URL: the address the player request came from.
/// It is only compared, never logged.
fn url_address(url: &str) -> Option<IpAddr> {
    query_value(url, "ip")?.replace("%3A", ":").replace("%3a", ":").parse().ok()
}

fn unreachable_family(error: &ureq::Error) -> bool {
    use std::io::ErrorKind;
    match error {
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => true,
        ureq::Error::Io(error) => matches!(
            error.kind(),
            ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable
                | ErrorKind::AddrNotAvailable
                | ErrorKind::ConnectionRefused
        ),
        _ => false,
    }
}

/// Which local address the system would use towards `peer`. Connecting a UDP
/// socket picks a route without sending anything.
fn local_address_towards(peer: SocketAddr) -> Option<IpAddr> {
    let any = if peer.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let socket = UdpSocket::bind(any).ok()?;
    socket.connect(peer).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// One report line about the connection of a media request: families and
/// yes/no answers only, never an address or a host name.
fn trace_connection(start: u64, wanted: Option<IpAddr>, pinned: Option<bool>) {
    let addresses = NEW_CONNECTION.with(|cell| cell.borrow_mut().take());
    let used = addresses.as_ref().map(|list| {
        match (list.iter().any(SocketAddr::is_ipv4), list.iter().any(SocketAddr::is_ipv6)) {
            (true, true) => "mixed",
            (false, true) => "v6",
            _ => "v4",
        }
    });
    let local = addresses.as_ref().and_then(|list| local_address_towards(*list.first()?));
    let family_match = match (wanted, used.or(pinned.map(family_name))) {
        (Some(ip), Some(used)) if used != "mixed" => {
            if family_name(ip.is_ipv6()) == used {
                "yes"
            } else {
                "no"
            }
        }
        _ => "unknown",
    };
    let address_match = match (wanted, local) {
        (Some(wanted), Some(local)) if wanted == local => "yes",
        // Behind a router the local IPv4 address is not the public one.
        (Some(IpAddr::V4(_)), Some(IpAddr::V4(local)))
            if local.is_private() || local.is_link_local() =>
        {
            "unknown"
        }
        (Some(_), Some(_)) => "no",
        _ => "unknown",
    };
    crate::trace::stage(format_args!(
        "stage=media-net offset={start} connection={} family={} url_ip={} pinned={} family_match={family_match} address_match={address_match}",
        if used.is_some() { "new" } else { "reused" },
        used.unwrap_or("unknown"),
        wanted.map_or("none", |ip| family_name(ip.is_ipv6())),
        pinned.map_or("none", family_name),
    ));
}

/// What a refusal looked like: header names, content type and a rough class of
/// the body. No header value besides the type, and none of the body.
fn trace_refusal(response: ureq::http::Response<ureq::Body>) {
    let mut names: Vec<&str> = response.headers().keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    let content_type: String = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or("none")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "/.+-".contains(*c))
        .take(40)
        .collect();
    let headers = names.join(",");
    let mut body = Vec::new();
    let complete = response.into_body().into_reader().take(4096).read_to_end(&mut body).is_ok();
    let start = String::from_utf8_lossy(&body).trim_start().to_ascii_lowercase();
    let class = if body.is_empty() {
        if complete { "empty" } else { "unreadable" }
    } else if start.starts_with("<!doctype html") || start.starts_with("<html") {
        "html"
    } else if start.starts_with('{') || start.starts_with('[') {
        "json"
    } else if body.iter().all(|b| b.is_ascii_graphic() || b.is_ascii_whitespace()) {
        "text"
    } else {
        "binary"
    };
    crate::trace::stage(format_args!(
        "stage=media-refused status=403 content_type={content_type} body={class} body_bytes={}",
        body.len()
    ));
    crate::trace::stage(format_args!("stage=media-refused headers={headers}"));
}

/// Parameter names (never values) and remaining lifetime of a media address.
pub(crate) fn trace_address(url: &str, same_host: Option<bool>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let expires = query_value(url, "expire")
        .and_then(|value| value.parse::<u64>().ok())
        .map_or("unknown".to_owned(), |at| (at as i64 - now as i64).to_string());
    let same = same_host.map_or("", |same| if same { " same_host=yes" } else { " same_host=no" });
    crate::trace::stage(format_args!("stage=address expires_in_s={expires}{same}"));
    let query = url.split_once('?').map_or("", |(_, query)| query);
    let names = query
        .split('&')
        .filter_map(|pair| pair.split('=').next())
        .filter(|name| name.len() <= 24 && name.bytes().all(|b| b.is_ascii_alphanumeric()))
        .take(64);
    // A report line is cut at 200 characters.
    let mut line = String::new();
    for name in names {
        if line.len() + name.len() > 150 {
            crate::trace::stage(format_args!("stage=address params={line}"));
            line.clear();
        }
        if !line.is_empty() {
            line.push(',');
        }
        line.push_str(name);
    }
    crate::trace::stage(format_args!("stage=address params={line}"));
}

enum RedirectKind {
    Text,
    Media,
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Resolves an absolute or origin-relative Location header.
fn resolve_redirect(current: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty() {
        return None;
    }
    if let Some((scheme, _)) = location.split_once("://") {
        if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http") {
            return Some(location.to_owned());
        }
        return None;
    }
    let (scheme, host, port) = parse_origin(current)?;
    let default_port = if scheme == "https" { 443 } else { 80 };
    let authority = if port == default_port {
        if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host }
    } else {
        format!("{host}:{port}")
    };
    if let Some(rest) = location.strip_prefix("//") {
        return Some(format!("{scheme}://{rest}"));
    }
    if location.starts_with('/') {
        return Some(format!("{scheme}://{authority}{location}"));
    }
    None
}

fn redirect_allowed(original: &str, target: &str, kind: RedirectKind) -> bool {
    let Some((scheme, host, port)) = parse_origin(target) else { return false };
    if let Some((orig_scheme, orig_host, orig_port)) = parse_origin(original) {
        let loopback = matches!(orig_host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
        if loopback
            && orig_scheme == "http"
            && scheme == "http"
            && host == orig_host
            && port == orig_port
        {
            return true;
        }
    }
    if scheme != "https" || port != 443 {
        return false;
    }
    match kind {
        RedirectKind::Text => matches!(host.as_str(), "www.youtube.com" | "music.youtube.com"),
        RedirectKind::Media => {
            host == "googlevideo.com"
                || host.ends_with(".googlevideo.com")
                || host == "youtube.com"
                || host.ends_with(".youtube.com")
        }
    }
}

fn parse_retry_after(value: Option<&ureq::http::HeaderValue>) -> Option<u64> {
    value?.to_str().ok()?.trim().parse::<u64>().ok()
}

/// Parses `bytes 0-99/12345` -> `Some(12345)`; `*` -> `None`.
fn parse_content_range_total(value: &str) -> Option<u64> {
    let total = value.rsplit_once('/')?.1.trim();
    if total == "*" { None } else { total.parse().ok() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_total_parses() {
        assert_eq!(parse_content_range_total("bytes 0-99/12345"), Some(12345));
        assert_eq!(parse_content_range_total("bytes 100-199/*"), None);
    }

    #[test]
    fn redirects_are_resolved_and_limited_to_allowed_https_hosts() {
        assert_eq!(
            resolve_redirect("https://www.youtube.com/a/b", "/s/player/x.js").as_deref(),
            Some("https://www.youtube.com/s/player/x.js")
        );
        assert_eq!(
            resolve_redirect(
                "https://rr1.googlevideo.com/videoplayback",
                "//rr2.googlevideo.com/videoplayback"
            )
            .as_deref(),
            Some("https://rr2.googlevideo.com/videoplayback")
        );
        assert!(resolve_redirect("https://www.youtube.com/a", "javascript:alert(1)").is_none());
        assert!(resolve_redirect("https://www.youtube.com/a", "relative/path").is_none());
        assert!(redirect_allowed(
            "https://www.youtube.com/iframe_api",
            "https://www.youtube.com/s/player/x.js",
            RedirectKind::Text
        ));
        assert!(!redirect_allowed(
            "https://www.youtube.com/iframe_api",
            "http://www.youtube.com/s/player/x.js",
            RedirectKind::Text
        ));
        assert!(!redirect_allowed(
            "https://www.youtube.com/iframe_api",
            "https://evil.test/s/player/x.js",
            RedirectKind::Text
        ));
        assert!(redirect_allowed(
            "https://rr1.googlevideo.com/videoplayback",
            "https://rr2---sn.googlevideo.com/videoplayback",
            RedirectKind::Media
        ));
        assert!(!redirect_allowed(
            "https://rr1.googlevideo.com/videoplayback",
            "https://evil.test/videoplayback",
            RedirectKind::Media
        ));
        assert!(redirect_allowed(
            "http://127.0.0.1:9000/a",
            "http://127.0.0.1:9000/b",
            RedirectKind::Media
        ));
        assert!(!redirect_allowed(
            "http://127.0.0.1:9000/a",
            "http://127.0.0.1:9001/b",
            RedirectKind::Media
        ));
    }
}

#[cfg(test)]
mod reuse_tests {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[derive(Clone, Copy)]
    enum Second {
        Swallow,
        Close,
        TooMany,
        Forbidden,
        /// Close it, and every later connection without an answer.
        CloseForGood,
    }

    /// Answers the first request on every connection; `second` says what
    /// happens to the next one on it. Returns the URL and the connections made.
    fn server(second: Second) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/x", listener.local_addr().expect("address"));
        let made = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&made);
        let held = Arc::new(Mutex::new(Vec::new()));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let earlier = count.fetch_add(1, Ordering::SeqCst);
                let held = Arc::clone(&held);
                std::thread::spawn(move || {
                    read_request(&mut stream);
                    if earlier > 0 && matches!(second, Second::CloseForGood) {
                        return;
                    }
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    read_request(&mut stream);
                    match second {
                        Second::Swallow => held.lock().expect("held").push(stream),
                        Second::Close | Second::CloseForGood => {}
                        Second::Forbidden => {
                            let _ = stream
                                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
                            held.lock().expect("held").push(stream);
                        }
                        Second::TooMany => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n",
                            );
                            held.lock().expect("held").push(stream);
                        }
                    }
                });
            }
        });
        (url, made)
    }

    /// A request with its two-byte body, if it has one.
    fn read_request(stream: &mut TcpStream) {
        let mut seen = Vec::new();
        let mut byte = [0u8; 1];
        while !seen.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
            seen.push(byte[0]);
        }
        if seen.starts_with(b"POST") {
            let _ = stream.read_exact(&mut [0; 2]);
        }
    }

    fn twice(second: Second, media: bool) -> (u16, usize, usize, Duration) {
        let (url, made) = server(second);
        let http = Http::new(Duration::from_secs(20), 1024);
        let repeats = AtomicUsize::new(0);
        let again = || {
            repeats.fetch_add(1, Ordering::SeqCst);
            true
        };
        let ask = || -> u16 {
            let answer = if media {
                http.get_range(&url, 0, 1, "test", &again).map(|mut r| {
                    let mut body = Vec::new();
                    r.reader.read_to_end(&mut body).expect("body");
                    r.status
                })
            } else {
                http.post_json(&url, b"{}", &[], Some(&again)).map(|r| r.status)
            };
            match answer {
                Ok(status) | Err(HttpError::Status { status, .. }) => status,
                Err(HttpError::Network(_)) => 0,
            }
        };
        assert_eq!(ask(), 200);
        let started = Instant::now();
        let status = ask();
        (status, made.load(Ordering::SeqCst), repeats.load(Ordering::SeqCst), started.elapsed())
    }

    #[test]
    fn a_swallowed_reused_connection_is_repeated_once_on_a_new_one() {
        for media in [false, true] {
            let (status, made, repeats, took) = twice(Second::Swallow, media);
            assert_eq!((status, made, repeats), (200, 2, 1), "media {media}");
            assert!(took >= REUSED_FIRST_BYTE && took < Duration::from_secs(4), "{took:?}");
        }
    }

    #[test]
    fn a_reused_connection_that_is_closed_is_repeated_at_once() {
        for media in [false, true] {
            let (status, made, repeats, took) = twice(Second::Close, media);
            assert_eq!((status, made, repeats), (200, 2, 1), "media {media}");
            assert!(took < REUSED_FIRST_BYTE, "{took:?}");
        }
    }

    #[test]
    fn an_answer_is_never_repeated() {
        for media in [false, true] {
            for (second, code) in [(Second::TooMany, 429), (Second::Forbidden, 403)] {
                let (status, made, repeats, _) = twice(second, media);
                assert_eq!((status, made, repeats), (code, 1, 0), "media {media}");
            }
        }
    }

    #[test]
    fn a_repeat_that_fails_too_is_the_normal_error_and_the_last_try() {
        for media in [false, true] {
            let (status, made, repeats, _) = twice(Second::CloseForGood, media);
            assert_eq!((status, made, repeats), (0, 2, 1), "media {media}");
        }
    }

    #[test]
    fn a_slow_new_connection_is_waited_for() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/x", listener.local_addr().expect("address"));
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            read_request(&mut stream);
            std::thread::sleep(REUSED_FIRST_BYTE + Duration::from_millis(500));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        });
        let http = Http::new(Duration::from_secs(20), 1024);
        let again = || -> bool { panic!("repeated") };
        let answer = http.post_json(&url, b"{}", &[], Some(&again));
        assert_eq!(answer.map(|r| r.status).ok(), Some(200));
    }
}
