//! Pooled HTTP transport, session headers, retries, cancellation and in-flight
//! request coalescing for the real InnerTube client.
//!
//! Design choices that are part of the contract:
//!
//! * One `ureq::Agent` holds the connection pool, with gzip compression and
//!   bounded connect/global timeouts. It is built lazily on the first request, so
//!   constructing [`crate::client::InnerTubeClient`] does not load TLS roots or
//!   start threads on the app's startup path.
//! * Cookies and `Authorization` are rebuilt from the current in-memory session
//!   for each request and only attached when [`auth::credentials_allowed`]
//!   accepts the exact URL (HTTPS YouTube allowlist, or an exact loopback test
//!   origin). Redirects are handled manually; a redirect to any other origin is
//!   refused before it is contacted, so credentials never follow it.
//! * Cancellation is checked before connecting and inside the transport's read
//!   and write loop (in 50 ms slices), and while reading the body. Dropping a
//!   request future removes its waiter and interrupts the socket, so the remote
//!   server sees the connection close promptly rather than after the timeout.
//! * Concurrent identical reads share one in-flight HTTP request. Writes are
//!   never coalesced. Retries apply only to idempotent reads and never to
//!   writes, 429s, 401s or bot checks.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use serde_json::Value;
use ureq::config::Config as UreqConfig;
use ureq::tls::{TlsConfig, TlsProvider};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
    time::Duration as UreqDuration,
};

use crate::cancel::Cancellation;
use crate::client::config::{ClientConfig, SessionCallback, SessionUpdate};
use crate::error::ApiError;
use crate::history::PlayStop;
use crate::session::Session;

use self::private::{CancelConnector, set_probe};
use super::auth::{
    authorization_header, credentials_allowed, hex_lower, merge_set_cookies, parse_origin,
    session_allowed, unix_timestamp_secs,
};

mod private {
    //! Kept separate so the public engine surface stays small.
    use super::*;

    thread_local! {
        static CURRENT_PROBE: std::cell::RefCell<Option<Arc<SharedRequest>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) struct ProbeGuard;

    impl Drop for ProbeGuard {
        fn drop(&mut self) {
            CURRENT_PROBE.with(|cell| *cell.borrow_mut() = None);
        }
    }

    pub(super) fn set_probe(shared: Arc<SharedRequest>) -> ProbeGuard {
        CURRENT_PROBE.with(|cell| *cell.borrow_mut() = Some(shared));
        ProbeGuard
    }

    fn current_cancelled() -> bool {
        CURRENT_PROBE.with(|cell| cell.borrow().as_ref().is_some_and(|s| s.is_cancelled()))
    }

    #[derive(Debug)]
    pub(super) struct CancelConnector;

    impl<In: Transport> Connector<In> for CancelConnector {
        type Out = CancelTransport<In>;

        fn connect(
            &self,
            _details: &ConnectionDetails<'_>,
            chained: Option<In>,
        ) -> Result<Option<Self::Out>, ureq::Error> {
            Ok(chained.map(|inner| CancelTransport { inner }))
        }
    }

    pub(super) struct CancelTransport<In: Transport> {
        inner: In,
    }

    impl<In: Transport> fmt::Debug for CancelTransport<In> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_tuple("CancelTransport").field(&self.inner).finish()
        }
    }

    fn cancel_error() -> ureq::Error {
        ureq::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "request cancelled",
        ))
    }

    fn remaining(total: UreqDuration, elapsed: std::time::Duration) -> Option<std::time::Duration> {
        match total {
            UreqDuration::Exact(limit) => Some(limit.saturating_sub(elapsed)),
            UreqDuration::NotHappening => None,
        }
    }

    const SLICE: std::time::Duration = std::time::Duration::from_millis(50);

    impl<In: Transport> CancelTransport<In> {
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
            let slice = left.map(|d| d.min(SLICE)).unwrap_or(SLICE);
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

        fn transmit_output(
            &mut self,
            amount: usize,
            timeout: NextTimeout,
        ) -> Result<(), ureq::Error> {
            let started = Instant::now();
            loop {
                let slice = self.slice_timeout(timeout, started)?;
                match self.inner.transmit_output(amount, slice) {
                    Ok(()) => return Ok(()),
                    Err(ureq::Error::Timeout(_)) => {
                        if current_cancelled() {
                            return Err(cancel_error());
                        }
                        let left = remaining(timeout.after, started.elapsed());
                        if left.is_some_and(|d| d.is_zero()) {
                            return Err(ureq::Error::Timeout(timeout.reason));
                        }
                        // Otherwise our short slice expired; retry within the budget.
                    }
                    Err(error) => return Err(error),
                }
            }
        }

        fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
            let started = Instant::now();
            loop {
                let slice = self.slice_timeout(timeout, started)?;
                match self.inner.await_input(slice) {
                    Ok(progress) => return Ok(progress),
                    Err(ureq::Error::Timeout(_)) => {
                        if current_cancelled() {
                            return Err(cancel_error());
                        }
                        let left = remaining(timeout.after, started.elapsed());
                        if left.is_some_and(|d| d.is_zero()) {
                            return Err(ureq::Error::Timeout(timeout.reason));
                        }
                        // Otherwise our short slice expired; retry within the budget.
                    }
                    Err(error) => return Err(error),
                }
            }
        }

        fn is_open(&mut self) -> bool {
            !current_cancelled() && self.inner.is_open()
        }

        fn is_tls(&self) -> bool {
            self.inner.is_tls()
        }
    }
}

/// One HTTP request before session headers are attached.
#[derive(Clone)]
pub(crate) struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub body: Option<Vec<u8>>,
    pub idempotent: bool,
    /// The user's own change: a plain 403 only refuses that one action.
    pub write: bool,
    pub attach_session: bool,
    pub treat_status_as_error: bool,
    /// Return every HTTP status as a `RawResponse` instead of mapping 401/403/429
    /// to typed errors (used by history reporting, which classifies them itself).
    pub raw_status: bool,
    /// Allow the `*.youtube.com` tracking-host rule for session credentials.
    pub allow_youtube_subdomains: bool,
    pub extra_headers: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HttpMethod {
    Get,
    Post,
}

impl HttpMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// A response returned by the raw transport (status already accepted by the caller).
#[derive(Clone)]
pub(crate) struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub url: String,
    pub used_session: bool,
    /// Session identity epoch at the moment the request was sent. Used to ignore
    /// late responses (cookie rotation or session expiry) after the app has
    /// signed out or switched accounts.
    pub session_epoch: Option<u64>,
}

impl fmt::Debug for RawResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawResponse")
            .field("status", &self.status)
            .field("url", &self.url)
            .field("body_bytes", &self.body.len())
            .field("used_session", &self.used_session)
            .finish()
    }
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn headers_named(&self, name: &str) -> Vec<String> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
            .collect()
    }
}

#[derive(Debug, Clone)]
enum CooldownKind {
    RateLimited { retry_after_secs: Option<u64> },
    BotCheck,
}

#[derive(Debug)]
struct Cooldown {
    until: Instant,
    kind: CooldownKind,
}

impl CooldownKind {
    fn to_error(&self, remaining: Duration) -> ApiError {
        match self {
            Self::RateLimited { retry_after_secs } => {
                let seconds = retry_after_secs
                    .or_else(|| Some(remaining.as_secs().max(1)))
                    .map(|secs| secs.max(1));
                ApiError::RateLimited { retry_after_secs: seconds }
            }
            Self::BotCheck => ApiError::Server {
                status: 403,
                message: "YouTube requested a bot check; backing off".to_owned(),
            },
        }
    }
}

/// Shared client state: session, pooled agent, workers, in-flight reads and back-off.
pub(crate) struct ClientShared {
    pub config: ClientConfig,
    session: RwLock<Option<Session>>,
    generation: AtomicU64,
    epoch: AtomicU64,
    callback: Option<SessionCallback>,
    agent: OnceLock<ureq::Agent>,
    pool: OnceLock<TaskPool>,
    inflight: Mutex<HashMap<String, Arc<SharedRequest>>>,
    cooldown: Mutex<Option<Cooldown>>,
    /// Told about every bot check, account warning or block answer.
    pub(crate) stop_listener: OnceLock<super::StopListener>,
    skipped: AtomicU64,
    /// The app's stop: while set nothing is sent. Shared with probe clients.
    pub(crate) halted: OnceLock<Arc<AtomicBool>>,
}

impl fmt::Debug for ClientShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientShared")
            .field("config", &self.config)
            .field("session", &self.session())
            .field("session_generation", &self.generation())
            .field("skipped_renderers", &self.skipped.load(Ordering::Relaxed))
            .finish()
    }
}

impl ClientShared {
    pub fn new(
        config: ClientConfig,
        session: Option<Session>,
        callback: Option<SessionCallback>,
    ) -> Arc<Self> {
        let generation = if session.as_ref().is_some_and(Session::is_signed_in) { 1 } else { 0 };
        Arc::new(Self {
            config,
            session: RwLock::new(session),
            generation: AtomicU64::new(generation),
            epoch: AtomicU64::new(1),
            callback,
            agent: OnceLock::new(),
            pool: OnceLock::new(),
            inflight: Mutex::new(HashMap::new()),
            cooldown: Mutex::new(None),
            stop_listener: OnceLock::new(),
            skipped: AtomicU64::new(0),
            halted: OnceLock::new(),
        })
    }

    pub fn session(&self) -> Option<Session> {
        self.session.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn has_session(&self) -> bool {
        self.session
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(Session::is_signed_in)
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn set_session(&self, session: Option<Session>) {
        let mut guard = self.session.write().unwrap_or_else(|p| p.into_inner());
        // Re-installing the same session identity (for example the controller
        // echoing back a Rotated session after merge_session_metadata) is a
        // metadata refresh, not a new session. Keeping the epoch means a 401 or
        // logged_in=0 in the response that carried the rotation still expires
        // this request's session instead of being mistaken for a stale answer
        // from a previous account.
        let same_identity = match (guard.as_ref(), session.as_ref()) {
            (Some(current), Some(next)) => {
                current.cookie_header() == next.cookie_header()
                    && current.auth_user() == next.auth_user()
                    && current.page_id() == next.page_id()
                    && current.visitor_data() == next.visitor_data()
            }
            (None, None) => true,
            _ => false,
        };
        *guard = session;
        if !same_identity {
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn current_session_and_epoch(&self) -> (Option<Session>, u64) {
        let guard = self.session.read().unwrap_or_else(|p| p.into_inner());
        (guard.clone(), self.epoch.load(Ordering::Acquire))
    }

    pub fn record_skipped_renderers(&self, count: u64) {
        self.skipped.fetch_add(count, Ordering::Relaxed);
    }

    pub fn skipped_renderers(&self) -> u64 {
        self.skipped.load(Ordering::Relaxed)
    }

    /// Expires the session only when it is still the same session that sent the
    /// rejected request. Returns `false` when the app has since signed out or
    /// switched accounts, so a stale 401 cannot log the new user out.
    pub(crate) fn expire_session_if(&self, expected_epoch: Option<u64>) -> bool {
        let removed = {
            let mut guard = self.session.write().unwrap_or_else(|p| p.into_inner());
            if let Some(expected) = expected_epoch
                && self.epoch.load(Ordering::Acquire) != expected
            {
                return false;
            }
            if guard.take().is_some() {
                self.generation.fetch_add(1, Ordering::AcqRel);
                self.epoch.fetch_add(1, Ordering::AcqRel);
                true
            } else {
                false
            }
        };
        if removed {
            self.emit_update(SessionUpdate::Expired);
        }
        removed
    }

    fn absorb_set_cookies(&self, request_url: &str, set_cookies: &[String], expected_epoch: u64) {
        if set_cookies.is_empty() || !credentials_allowed(request_url, &self.config) {
            return;
        }
        let Some((_, host, _)) = parse_origin(request_url) else {
            return;
        };
        let updated = {
            let mut guard = self.session.write().unwrap_or_else(|p| p.into_inner());
            if self.epoch.load(Ordering::Acquire) != expected_epoch {
                return;
            }
            let Some(current) = guard.as_ref() else {
                return;
            };
            let Some(merged) = merge_set_cookies(current.cookie_header(), set_cookies, &host)
            else {
                return;
            };
            let next = rebuild_session(current, merged);
            *guard = Some(next.clone());
            self.generation.fetch_add(1, Ordering::AcqRel);
            next
        };
        self.emit_update(SessionUpdate::Rotated(updated));
    }

    fn emit_update(&self, update: SessionUpdate) {
        if let Some(callback) = &self.callback {
            callback(update);
        }
    }

    fn cooldown_error(&self) -> Option<ApiError> {
        let mut guard = self.cooldown.lock().unwrap_or_else(|p| p.into_inner());
        let cooldown = guard.as_ref()?;
        let now = Instant::now();
        if now >= cooldown.until {
            *guard = None;
            return None;
        }
        Some(cooldown.kind.to_error(cooldown.until.saturating_duration_since(now)))
    }

    pub(crate) fn halt_flag(&self) -> &Arc<AtomicBool> {
        self.halted.get_or_init(Default::default)
    }

    fn halted_error(&self) -> Option<ApiError> {
        self.halt_flag()
            .load(Ordering::SeqCst)
            .then(|| ApiError::Unavailable(crate::error::STOPPED_REASON.to_owned()))
    }

    fn stopped(&self, kind: PlayStop) {
        if let Some(listener) = self.stop_listener.get() {
            listener(kind);
        }
    }

    /// Forgets a back-off, only for the user's deliberate reset.
    pub(crate) fn clear_cooldown(&self) {
        *self.cooldown.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn set_cooldown(&self, kind: CooldownKind, window: Duration) {
        let until = Instant::now() + window;
        let mut guard = self.cooldown.lock().unwrap_or_else(|p| p.into_inner());
        let replace = match guard.as_ref() {
            Some(existing) => existing.until < until,
            None => true,
        };
        if replace {
            *guard = Some(Cooldown { until, kind });
        }
    }

    fn agent(&self) -> &ureq::Agent {
        self.agent.get_or_init(|| build_agent(&self.config))
    }

    /// Lets a probe client use `other`'s open connections, and leave its own
    /// for it. The agent holds no cookies.
    pub(crate) fn share_connections(&self, other: &ClientShared) {
        let _ = self.agent.set(other.agent().clone());
    }

    fn pool(&self) -> &TaskPool {
        self.pool.get_or_init(|| TaskPool::start(self.config.worker_threads.max(1)))
    }

    fn remove_inflight(&self, key: &str, shared: &Arc<SharedRequest>) {
        let mut guard = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if guard.get(key).is_some_and(|existing| Arc::ptr_eq(existing, shared)) {
            guard.remove(key);
        }
    }

    /// Executes a request, coalescing concurrent identical idempotent requests.
    pub fn execute(self: &Arc<Self>, request: HttpRequest, cancel: Cancellation) -> RawFuture {
        RawFuture { client: Arc::clone(self), request, cancel, state: RawFutureState::New }
    }

    fn execute_raw_with_retries(
        &self,
        request: &HttpRequest,
        shared_req: &Arc<SharedRequest>,
    ) -> Result<RawResponse, ApiError> {
        if shared_req.is_cancelled() {
            return Err(ApiError::Cancelled);
        }
        let max_attempts =
            if request.idempotent { self.config.max_read_attempts.max(1) } else { 1 };
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            if shared_req.is_cancelled() {
                return Err(ApiError::Cancelled);
            }
            if let Some(error) = self.halted_error().or_else(|| self.cooldown_error()) {
                return Err(error);
            }
            let result = self.execute_raw_once(request, shared_req);
            let error = match result {
                Ok(raw) => return Ok(raw),
                Err(error) => error,
            };
            if self.is_cancelled(shared_req) || matches!(error, ApiError::Cancelled) {
                return Err(ApiError::Cancelled);
            }
            if !request.idempotent || !is_retryable_read_error(&error) || attempt >= max_attempts {
                return Err(error);
            }
            let delay = self.config.retry_base_delay * (1u32 << (attempt - 1).min(4));
            if !sleep_cancelled(shared_req, delay) {
                return Err(ApiError::Cancelled);
            }
        }
    }

    fn is_cancelled(&self, shared_req: &Arc<SharedRequest>) -> bool {
        shared_req.is_cancelled()
    }

    fn execute_raw_once(
        &self,
        request: &HttpRequest,
        shared_req: &Arc<SharedRequest>,
    ) -> Result<RawResponse, ApiError> {
        let mut url = request.url.clone();
        let mut method = request.method;
        let mut body = request.body.clone();
        let mut redirects = 0u32;

        loop {
            if shared_req.is_cancelled() {
                return Err(ApiError::Cancelled);
            }
            // Last check before anything is sent, redirects included.
            if let Some(error) = self.halted_error() {
                return Err(error);
            }
            let (session, session_epoch) = self.current_session_and_epoch();
            let used_session = request.attach_session
                && session_allowed(&url, &self.config, request.allow_youtube_subdomains)
                && session.as_ref().is_some_and(Session::is_signed_in);
            let headers = build_headers(request, session.as_ref(), used_session);

            let raw = self.send_once(
                method,
                &url,
                body.as_deref(),
                &headers,
                shared_req,
                used_session,
                used_session.then_some(session_epoch),
            )?;

            let set_cookies = raw.headers_named("set-cookie");
            self.absorb_set_cookies(&raw.url, &set_cookies, session_epoch);

            if matches!(raw.status, 301 | 302 | 303 | 307 | 308) {
                if redirects >= self.config.max_redirects {
                    return Err(ApiError::Network("too many redirects".to_owned()));
                }
                let Some(location) = raw.header("location") else {
                    return Err(ApiError::Network("redirect response had no Location".to_owned()));
                };
                let Some(target) = resolve_redirect(&url, location) else {
                    return Err(ApiError::Network(
                        "redirect target was not a valid URL".to_owned(),
                    ));
                };
                // Refuse to contact a non-credential-eligible origin at all. This
                // keeps cookies/Authorization from ever following a redirect away
                // from YouTube, and matches the exact-host rule in architecture §7.
                if !session_allowed(&target, &self.config, request.allow_youtube_subdomains) {
                    return Err(ApiError::Network(
                        "redirect target is outside the configured origin".to_owned(),
                    ));
                }
                if matches!(raw.status, 301..=303) && method == HttpMethod::Post {
                    method = HttpMethod::Get;
                    body = None;
                }
                url = target;
                redirects += 1;
                continue;
            }

            if request.raw_status {
                return Ok(raw);
            }
            if raw.status == 401 {
                if used_session {
                    if self.expire_session_if(Some(session_epoch)) {
                        return Err(ApiError::SessionExpired);
                    }
                    // The session was replaced or cleared while this request was in
                    // flight; its 401 belongs to the old session.
                    return Err(ApiError::Cancelled);
                }
                return Err(ApiError::NotSignedIn);
            }
            if matches!(raw.status, 403 | 429) {
                let worded = super::bytes_stop_signal(&raw.body)
                    .or_else(|| looks_like_bot_check(&raw.body).then_some(PlayStop::BotCheck));
                // "You may not edit this playlist" must not stop the music.
                if worded.is_some() || raw.status == 429 || !request.write {
                    self.stopped(worded.unwrap_or(PlayStop::Block));
                }
            }
            if raw.status == 403 {
                if looks_like_bot_check(&raw.body) {
                    self.set_cooldown(CooldownKind::BotCheck, self.config.bot_check_backoff);
                    return Err(ApiError::Server {
                        status: 403,
                        message: "YouTube requested a bot check; backing off".to_owned(),
                    });
                }
                return Err(ApiError::Server { status: 403, message: "forbidden".to_owned() });
            }
            if raw.status == 429 {
                let retry_after_secs = parse_retry_after(raw.header("retry-after"));
                let window = retry_after_secs
                    .map(Duration::from_secs)
                    .filter(|d| !d.is_zero())
                    .unwrap_or(self.config.rate_limit_backoff);
                self.set_cooldown(CooldownKind::RateLimited { retry_after_secs }, window);
                return Err(ApiError::RateLimited { retry_after_secs });
            }
            if raw.status == 404 {
                return Err(ApiError::NotFound("YouTube Music endpoint returned 404".to_owned()));
            }
            if !request.treat_status_as_error || (200..300).contains(&raw.status) {
                return Ok(raw);
            }
            if raw.status >= 500 {
                return Err(ApiError::Server {
                    status: raw.status,
                    message: "server error".to_owned(),
                });
            }
            return Err(ApiError::Server {
                status: raw.status,
                message: status_message(raw.status).to_owned(),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_once(
        &self,
        method: HttpMethod,
        url: &str,
        body: Option<&[u8]>,
        headers: &[(String, String)],
        shared_req: &Arc<SharedRequest>,
        used_session: bool,
        session_epoch: Option<u64>,
    ) -> Result<RawResponse, ApiError> {
        let _probe = set_probe(Arc::clone(shared_req));
        if shared_req.is_cancelled() {
            return Err(ApiError::Cancelled);
        }
        let agent = self.agent();
        let response = match method {
            HttpMethod::Get => {
                let mut request = agent.get(url);
                for (name, value) in headers {
                    request = request.header(name.as_str(), value.as_str());
                }
                request.call()
            }
            HttpMethod::Post => {
                let mut request = agent.post(url);
                for (name, value) in headers {
                    request = request.header(name.as_str(), value.as_str());
                }
                match body {
                    Some(bytes) => request.send(bytes),
                    None => request.send(&[][..]),
                }
            }
        };
        if shared_req.is_cancelled() {
            return Err(ApiError::Cancelled);
        }
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                if shared_req.is_cancelled() {
                    return Err(ApiError::Cancelled);
                }
                return Err(map_transport_error(error));
            }
        };
        let status = response.status().as_u16();
        let mut header_vec = Vec::new();
        for (name, value) in response.headers() {
            if let Ok(value) = value.to_str() {
                header_vec.push((name.as_str().to_ascii_lowercase(), value.to_owned()));
            }
        }
        let mut body_bytes = Vec::new();
        {
            use std::io::Read;
            let mut reader = response.body_mut().as_reader();
            let mut buffer = [0u8; 16 * 1024];
            loop {
                if shared_req.is_cancelled() {
                    return Err(ApiError::Cancelled);
                }
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if body_bytes.len().saturating_add(read) > self.config.max_body_bytes {
                            return Err(ApiError::Parse(format!(
                                "response body exceeded {} bytes",
                                self.config.max_body_bytes
                            )));
                        }
                        body_bytes.extend_from_slice(&buffer[..read]);
                    }
                    Err(error) => {
                        if shared_req.is_cancelled() {
                            return Err(ApiError::Cancelled);
                        }
                        return Err(map_io_error(&error));
                    }
                }
            }
        }
        Ok(RawResponse {
            status,
            headers: header_vec,
            body: body_bytes,
            url: url.to_owned(),
            used_session,
            session_epoch,
        })
    }
}

fn rebuild_session(current: &Session, cookie_header: String) -> Session {
    let mut next = Session::from_cookie_header(cookie_header)
        .with_auth_user(current.auth_user())
        .with_account_context_valid(current.account_context_valid());
    if let Some(account) = current.account() {
        next = next.with_account(account.clone());
    }
    if let Some(page_id) = current.page_id() {
        next = next.with_page_id(page_id.to_owned());
    }
    if let Some(visitor_data) = current.visitor_data() {
        next = next.with_visitor_data(visitor_data.to_owned());
    }
    next
}

fn build_headers(
    request: &HttpRequest,
    session: Option<&Session>,
    used_session: bool,
) -> Vec<(String, String)> {
    let mut headers = request.extra_headers.clone();
    if !used_session {
        return headers;
    }
    let Some(session) = session else {
        return headers;
    };
    // Callers never inject credentials, but strip any same-named extra header
    // defensively so a single authoritative value is attached.
    headers.retain(|(name, _)| {
        !name.eq_ignore_ascii_case("cookie")
            && !name.eq_ignore_ascii_case("authorization")
            && !name.eq_ignore_ascii_case("x-goog-authuser")
            && !name.eq_ignore_ascii_case("x-goog-pageid")
            && !name.eq_ignore_ascii_case("x-youtube-bootstrap-logged-in")
    });
    headers.push(("Cookie".to_owned(), session.cookie_header().to_owned()));
    if let Some(auth) = authorization_header(session, unix_timestamp_secs()) {
        headers.push(("Authorization".to_owned(), auth));
    }
    headers.push(("X-Goog-AuthUser".to_owned(), session.auth_user().to_string()));
    if let Some(page_id) = session.page_id() {
        headers.push(("X-Goog-PageId".to_owned(), page_id.to_owned()));
    }
    headers.push(("X-Youtube-Bootstrap-Logged-In".to_owned(), "true".to_owned()));
    headers
}

fn map_transport_error(error: ureq::Error) -> ApiError {
    match error {
        ureq::Error::Timeout(_) => ApiError::Network("request timed out".to_owned()),
        ureq::Error::HostNotFound => ApiError::Offline,
        ureq::Error::Io(error) => map_io_error(&error),
        ureq::Error::ConnectionFailed => ApiError::Offline,
        ureq::Error::Tls(reason) => ApiError::Network(format!("TLS error: {reason}")),
        ureq::Error::Rustls(error) => ApiError::Network(format!("TLS error: {error}")),
        ureq::Error::Protocol(_) => ApiError::Network("HTTP protocol error".to_owned()),
        ureq::Error::Http(_) => ApiError::Network("HTTP request error".to_owned()),
        _ => ApiError::Network("network request failed".to_owned()),
    }
}

fn map_io_error(error: &std::io::Error) -> ApiError {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            ApiError::Network("request timed out".to_owned())
        }
        ErrorKind::ConnectionRefused
        | ErrorKind::NetworkUnreachable
        | ErrorKind::HostUnreachable
        | ErrorKind::NetworkDown => ApiError::Offline,
        _ => ApiError::Network("connection error".to_owned()),
    }
}

fn is_retryable_read_error(error: &ApiError) -> bool {
    match error {
        ApiError::Network(_) | ApiError::Offline => true,
        ApiError::Server { status, .. } => *status >= 500,
        _ => false,
    }
}

fn status_message(status: u16) -> &'static str {
    match status {
        400 => "bad request",
        403 => "forbidden",
        405 => "method not allowed",
        409 => "conflict",
        410 => "gone",
        413 => "payload too large",
        415 => "unsupported media type",
        422 => "unprocessable entity",
        _ => "request rejected",
    }
}

pub(crate) fn looks_like_bot_check(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "captcha",
        "unusual traffic",
        "not a robot",
        "not a bot",
        "bot check",
        "confirm you're not a bot",
        "confirm you’re not a bot",
        "sign in to confirm",
        "automated queries",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn parse_retry_after(value: Option<&str>) -> Option<u64> {
    value.and_then(|raw| raw.trim().split(',').next()).and_then(|raw| raw.parse::<u64>().ok())
}

fn resolve_redirect(current: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty() {
        return None;
    }
    let no_fragment = location.split('#').next().unwrap_or(location);
    if no_fragment.starts_with("http://") || no_fragment.starts_with("https://") {
        return Some(no_fragment.to_owned());
    }
    let (scheme, rest) = current.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if let Some(without_scheme) = no_fragment.strip_prefix("//") {
        return Some(format!("{scheme}://{without_scheme}"));
    }
    if no_fragment.starts_with('/') {
        return Some(format!("{scheme}://{authority}{no_fragment}"));
    }
    let path_part = rest.split(['?', '#']).next().unwrap_or(rest);
    let base = match path_part.rfind('/') {
        Some(index) => &path_part[..=index],
        None => "/",
    };
    Some(format!("{scheme}://{authority}{base}{no_fragment}"))
}

fn build_agent(config: &ClientConfig) -> ureq::Agent {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    let config: UreqConfig = ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(config.user_agent.clone())
        .accept_encoding("gzip")
        .timeout_global(Some(config.timeout))
        .timeout_connect(Some(config.connect_timeout))
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build();
    let connector = DefaultConnector::default().chain(CancelConnector);
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

/// A trivial fixed-size worker pool started lazily on the first request.
struct TaskPool {
    sender: std::sync::mpsc::Sender<Box<dyn FnOnce() + Send + 'static>>,
}

impl fmt::Debug for TaskPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TaskPool")
    }
}

impl TaskPool {
    fn start(workers: usize) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send + 'static>>();
        let receiver = Arc::new(Mutex::new(receiver));
        for index in 0..workers {
            let receiver = Arc::clone(&receiver);
            let _ = std::thread::Builder::new().name(format!("ytm-api-http-{index}")).spawn(
                move || loop {
                    let job = {
                        let guard = receiver.lock().unwrap_or_else(|p| p.into_inner());
                        guard.recv()
                    };
                    match job {
                        Ok(job) => job(),
                        Err(_) => break,
                    }
                },
            );
        }
        Self { sender }
    }

    fn submit(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.sender.send(Box::new(job));
    }
}

pub(crate) struct SharedRequest {
    state: Mutex<SharedState>,
    explicit_cancel: AtomicBool,
    next_waiter: AtomicU64,
}

struct SharedState {
    result: Option<Result<RawResponse, ApiError>>,
    waiters: Vec<Waiter>,
}

struct Waiter {
    id: u64,
    cancel: Cancellation,
    waker: Option<Waker>,
}

impl SharedRequest {
    fn new() -> Self {
        Self {
            state: Mutex::new(SharedState { result: None, waiters: Vec::new() }),
            explicit_cancel: AtomicBool::new(false),
            next_waiter: AtomicU64::new(1),
        }
    }

    fn add_waiter(&self, cancel: Cancellation, waker: Option<Waker>) -> u64 {
        let id = self.next_waiter.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.waiters.push(Waiter { id, cancel, waker });
        id
    }

    fn update_waker(&self, id: u64, waker: &Waker) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(waiter) = state.waiters.iter_mut().find(|w| w.id == id) {
            waiter.waker = Some(waker.clone());
        }
    }

    fn remove_waiter(&self, id: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.waiters.retain(|waiter| waiter.id != id);
        state.waiters.is_empty() || state.waiters.iter().all(|waiter| waiter.cancel.is_cancelled())
    }

    fn result(&self) -> Option<Result<RawResponse, ApiError>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).result.clone()
    }

    fn complete(&self, result: Result<RawResponse, ApiError>) {
        let waiters = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.result.is_some() {
                return;
            }
            state.result = Some(result);
            std::mem::take(&mut state.waiters)
        };
        for waiter in waiters {
            if let Some(waker) = waiter.waker {
                waker.wake();
            }
        }
    }

    fn is_cancelled(&self) -> bool {
        if self.explicit_cancel.load(Ordering::Acquire) {
            return true;
        }
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.waiters.is_empty() {
            return true;
        }
        state.waiters.iter().all(|waiter| waiter.cancel.is_cancelled())
    }

    fn cancel_explicitly(&self) {
        self.explicit_cancel.store(true, Ordering::Release);
    }
}

enum RawFutureState {
    New,
    Waiting { request: Arc<SharedRequest>, waiter_id: u64 },
    Done,
}

/// Future for one raw HTTP request (or a shared in-flight read).
pub(crate) struct RawFuture {
    client: Arc<ClientShared>,
    request: HttpRequest,
    cancel: Cancellation,
    state: RawFutureState,
}

impl Future for RawFuture {
    type Output = Result<RawResponse, ApiError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.cancel.is_cancelled() {
            if let RawFutureState::Waiting { request, waiter_id } =
                std::mem::replace(&mut self.state, RawFutureState::Done)
            {
                let _ = request.remove_waiter(waiter_id);
                self.client.remove_inflight_if_unused(&request);
                request.cancel_explicitly();
            }
            return Poll::Ready(Err(ApiError::Cancelled));
        }
        match std::mem::replace(&mut self.state, RawFutureState::Done) {
            RawFutureState::New => {
                let key = if self.request.idempotent { Some(self.dedup_key()) } else { None };
                if let Some(key) = key {
                    let (shared, waiter_id, ready, created) = self.subscribe_shared(&key, cx);
                    if let Some(result) = ready {
                        return Poll::Ready(result);
                    }
                    self.state =
                        RawFutureState::Waiting { request: Arc::clone(&shared), waiter_id };
                    if created {
                        self.spawn_worker(key, shared);
                    }
                } else {
                    let shared = Arc::new(SharedRequest::new());
                    let cancel = self.cancel.clone();
                    let waiter_id = shared.add_waiter(cancel, Some(cx.waker().clone()));
                    let request = Arc::clone(&shared);
                    self.spawn_direct(request);
                    self.state = RawFutureState::Waiting { request: shared, waiter_id };
                }
                Poll::Pending
            }
            RawFutureState::Waiting { request, waiter_id } => {
                if let Some(result) = request.result() {
                    return Poll::Ready(result);
                }
                if self.cancel.is_cancelled() {
                    let _ = request.remove_waiter(waiter_id);
                    self.client.remove_inflight_if_unused(&request);
                    request.cancel_explicitly();
                    return Poll::Ready(Err(ApiError::Cancelled));
                }
                request.update_waker(waiter_id, cx.waker());
                self.state = RawFutureState::Waiting { request, waiter_id };
                Poll::Pending
            }
            RawFutureState::Done => Poll::Pending,
        }
    }
}

impl RawFuture {
    fn dedup_key(&self) -> String {
        let generation = self.client.generation();
        let mut key =
            format!("{} {} gen={} ", self.request.method.as_str(), self.request.url, generation);
        if let Some(body) = &self.request.body {
            key.push_str(&hex_lower(body));
        }
        key
    }

    fn subscribe_shared(
        &self,
        key: &str,
        cx: &Context<'_>,
    ) -> (Arc<SharedRequest>, u64, Option<Result<RawResponse, ApiError>>, bool) {
        let mut inflight = self.client.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = inflight.get(key).cloned() {
            if !existing.is_cancelled() {
                if let Some(result) = existing.result() {
                    return (existing, 0, Some(result), false);
                }
                let waiter_id = existing.add_waiter(self.cancel.clone(), Some(cx.waker().clone()));
                return (existing, waiter_id, None, false);
            }
            inflight.remove(key);
        }
        let shared = Arc::new(SharedRequest::new());
        let waiter_id = shared.add_waiter(self.cancel.clone(), Some(cx.waker().clone()));
        inflight.insert(key.to_owned(), Arc::clone(&shared));
        drop(inflight);
        (Arc::clone(&shared), waiter_id, None, true)
    }

    fn spawn_worker(&self, key: String, shared: Arc<SharedRequest>) {
        let client = Arc::clone(&self.client);
        let request = self.request.clone();
        let shared_for_job = Arc::clone(&shared);
        self.client.pool().submit(move || {
            let result = client.execute_raw_with_retries(&request, &shared_for_job);
            shared_for_job.complete(result);
            client.remove_inflight(&key, &shared_for_job);
        });
    }

    fn spawn_direct(&self, shared: Arc<SharedRequest>) {
        let client = Arc::clone(&self.client);
        let request = self.request.clone();
        let shared_for_job = Arc::clone(&shared);
        self.client.pool().submit(move || {
            let result = client.execute_raw_with_retries(&request, &shared_for_job);
            shared_for_job.complete(result);
        });
    }
}

impl Drop for RawFuture {
    fn drop(&mut self) {
        if let RawFutureState::Waiting { request, waiter_id } =
            std::mem::replace(&mut self.state, RawFutureState::Done)
        {
            let last = request.remove_waiter(waiter_id);
            if last {
                request.cancel_explicitly();
                self.client.remove_inflight_if_unused(&request);
            }
        }
    }
}

impl ClientShared {
    fn remove_inflight_if_unused(&self, request: &Arc<SharedRequest>) {
        if !request.is_cancelled() {
            return;
        }
        let mut guard = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|_, existing| !Arc::ptr_eq(existing, request));
    }
}

fn sleep_cancelled(shared: &Arc<SharedRequest>, duration: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < duration {
        if shared.is_cancelled() {
            return false;
        }
        let remaining = duration.saturating_sub(started.elapsed());
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
    !shared.is_cancelled()
}

/// Parses the `responseContext` `logged_in` marker used to detect a quietly
/// signed-out answer (HTTP 200 with `logged_in=0`).
pub(crate) fn json_logged_in(value: &Value) -> Option<bool> {
    let services = value.get("responseContext")?.get("serviceTrackingParams")?.as_array()?;
    for service in services {
        let Some(params) = service.get("params").and_then(Value::as_array) else {
            continue;
        };
        for param in params {
            if param.get("key").and_then(Value::as_str) == Some("logged_in") {
                return match param.get("value").and_then(Value::as_str) {
                    Some("1") => Some(true),
                    Some("0") => Some(false),
                    _ => None,
                };
            }
        }
    }
    None
}

/// Small helper used by client methods to turn a raw response into JSON.
pub(crate) fn parse_json_response(raw: &RawResponse) -> Result<Value, ApiError> {
    serde_json::from_slice::<Value>(&raw.body)
        .map_err(|error| ApiError::Parse(format!("invalid JSON response: {error}")))
}
