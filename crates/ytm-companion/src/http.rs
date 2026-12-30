//! The HTTP surface: `GET /metadata` and the `/api/v1` routes, with the original's
//! CORS, body parsing, validation, authentication, rate limits, status codes and error
//! bodies (spec §13.1–§13.4, F238–F256).
//!
//! Everything is dispatched from one fallback handler so that routes that do not exist,
//! methods that do not match and malformed URLs produce fastify's exact responses. The
//! Socket.IO layer sits outside this handler and handles `/socket.io*`.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderName, HeaderValue, ORIGIN, VARY,
};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::{Map, Value, json};
use socketioxide::SocketIo;

use crate::auth::{AUTH_CODE_RETRY_DELAY, AUTH_CODE_TIMEOUT, create_auth_token};
use crate::command::{
    to_core_command, validate_command, validate_request_code, validate_request_token,
};
use crate::config::API_VERSIONS;
use crate::config::AUTHORIZATION_WINDOW_LIMIT;
use crate::config::{AUTH_GUESS_MAX, AUTH_GUESS_WINDOW};
use crate::errors::{ApiError, FastifyError, internal_error_body};
use crate::ratelimit::{
    AUTH_MAX, AUTH_WINDOW, COMMAND_MAX, COMMAND_WINDOW, GLOBAL_MAX, GLOBAL_WINDOW, PLAYLISTS_MAX,
    PLAYLISTS_WINDOW, RateOutcome, STATE_MAX, STATE_WINDOW,
};
use crate::server::{Core, sweep_tokens};
use crate::state::transform_player_state;
use crate::util::random_uuid_v4;

/// Fastify's default `bodyLimit` (1 MiB).
const BODY_LIMIT: usize = 1024 * 1024;

const JSON_CONTENT_TYPE: &str = "application/json; charset=utf-8";

/// How long `GET /api/v1/playlists` waits for the injected playlist source.
const PLAYLISTS_TIMEOUT: Duration = Duration::from_secs(30);

/// How long `POST /api/v1/command` waits for the backend to accept a command. The
/// original never waited (fire-and-forget); this only prevents a wedged backend from
/// hanging the HTTP request.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// Shared state of the HTTP handlers.
pub(crate) struct HttpState {
    pub core: Arc<Core>,
    pub io: SocketIo,
    pub request_limit: Arc<Semaphore>,
}

impl std::fmt::Debug for HttpState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpState").finish_non_exhaustive()
    }
}

/// Adds `Access-Control-Allow-Origin: *` to every response when the CORS wildcard is
/// enabled — including Socket.IO's engine.io responses, which is why this wraps the
/// whole router (F239).
pub(crate) async fn add_cors_header(
    State(state): State<Arc<HttpState>>,
    request: Request,
    next: Next,
) -> Response {
    let response = next.run(request).await;
    if cors_wildcard(&state.core) && !response.headers().contains_key(ACCESS_CONTROL_ALLOW_ORIGIN) {
        return with_header(response, ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    }
    response
}

fn cors_wildcard(core: &Core) -> bool {
    core.store
        .get_bool("integrations.companionServerCORSWildcardEnabled")
        .unwrap_or(core.config.cors_wildcard)
}

/// Whether a `Host` header names a local/private-network literal or a local name.
///
/// This defeats DNS rebinding: a public attacker domain that resolves to the user's LAN
/// address still sends its own domain in `Host`, which is refused. Native clients using an
/// IP literal, `localhost`, a single-label LAN hostname or an mDNS `*.local` name keep
/// working.
fn host_header_allowed(host: &str) -> bool {
    let host = host.trim();
    if host.is_empty() {
        return false;
    }
    if host.bytes().any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\') {
        return false;
    }
    let name = if let Some(rest) = host.strip_prefix('[') {
        let Some((inside, suffix)) = rest.split_once(']') else {
            return false;
        };
        if inside.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        if !suffix.is_empty() && !suffix.strip_prefix(':').is_some_and(valid_host_port) {
            return false;
        }
        inside
    } else {
        if host.bytes().filter(|byte| *byte == b':').count() > 1 {
            return false;
        }
        match host.split_once(':') {
            Some((_, port)) if !valid_host_port(port) => return false,
            Some((name, _)) => name,
            None => host,
        }
    };
    if name.is_empty() {
        return false;
    }
    if name.parse::<IpAddr>().is_ok() {
        return true;
    }
    if !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.') {
        return false;
    }
    let lower = name.trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".local")
        || !lower.contains('.')
        || matches_own_hostname(&lower)
}

fn valid_host_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|value| value > 0)
}

/// The machine's own hostname (short or fully qualified) is always local, even when
/// it carries a domain suffix that would otherwise look like a public name.
fn matches_own_hostname(lower: &str) -> bool {
    let Ok(host) = hostname::get() else {
        return false;
    };
    let host = host.to_string_lossy().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if lower == host || lower == format!("{host}.local") {
        return true;
    }
    if let Some((short, _)) = host.split_once('.') {
        return lower == short;
    }
    false
}

/// Same-origin check for browser `Origin` headers on auth and Socket.IO endpoints.
fn origin_matches_host(origin: &str, host: &str) -> bool {
    let origin = origin.trim();
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    !authority.is_empty() && authority.eq_ignore_ascii_case(host.trim())
}

/// Host/origin guard, whole-request timeout and request concurrency cap.
///
/// Socket.IO connections are long-lived, so only the host/origin check applies to them.
pub(crate) async fn guard_request(
    State(state): State<Arc<HttpState>>,
    request: Request,
    next: Next,
) -> Response {
    let cors = cors_wildcard(&state.core);
    let host =
        request.headers().get(HOST).and_then(|value| value.to_str().ok()).unwrap_or("").to_string();
    if !host_header_allowed(&host) {
        return simple_response(
            403,
            Some(JSON_CONTENT_TYPE),
            Some(json!({ "error": "FORBIDDEN_HOST" })),
            cors,
            false,
            &[],
        );
    }
    let path = request.uri().path().to_string();
    let origin =
        request.headers().get(ORIGIN).and_then(|value| value.to_str().ok()).map(str::to_string);
    let is_socket = path.starts_with("/socket.io");
    let is_auth = matches!(path.as_str(), "/api/v1/auth/requestcode" | "/api/v1/auth/request");
    // When the original's CORS wildcard is enabled, browser-based companion apps
    // on other origins are an intended client (their Origin is not same-host).
    // The strict same-origin check therefore applies only when the user turns the
    // wildcard off; Host validation still defeats DNS rebinding in both modes.
    if !cors
        && (is_socket || is_auth)
        && let Some(origin) = origin.as_deref()
        && !origin_matches_host(origin, &host)
    {
        return simple_response(
            403,
            Some(JSON_CONTENT_TYPE),
            Some(json!({ "error": "FORBIDDEN_ORIGIN" })),
            cors,
            false,
            &[],
        );
    }
    if is_socket {
        return next.run(request).await;
    }
    let Ok(_permit) = state.request_limit.clone().try_acquire_owned() else {
        return simple_response(
            503,
            Some(JSON_CONTENT_TYPE),
            Some(json!({ "error": "SERVER_BUSY" })),
            cors,
            false,
            &[],
        );
    };
    match tokio::time::timeout(state.core.config.request_timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => simple_response(
            408,
            Some(JSON_CONTENT_TYPE),
            Some(json!({ "error": "REQUEST_TIMEOUT" })),
            cors,
            false,
            &[],
        ),
    }
}

/// The single HTTP entry point.
pub(crate) async fn dispatch(State(state): State<Arc<HttpState>>, request: Request) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let raw_url = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_string())
        .unwrap_or_else(|| path.clone());
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
        .unwrap_or(IpAddr::from([127, 0, 0, 1]));
    let cors = cors_wildcard(&state.core);
    let head = method == Method::HEAD;

    if !has_valid_escapes(&path) {
        // find-my-way's bad-URL reply: key order `error`, `code`, `message`, `statusCode`
        // and no charset parameter.
        let mut body = Map::new();
        body.insert("error".into(), json!("Bad Request"));
        body.insert("code".into(), json!("FST_ERR_BAD_URL"));
        body.insert("message".into(), json!(format!("'{raw_url}' is not a valid url component")));
        body.insert("statusCode".into(), json!(400));
        return simple_response(
            400,
            Some("application/json"),
            Some(Value::Object(body)),
            cors,
            false,
            &[],
        );
    }

    // @fastify/cors answers every OPTIONS request before routing.
    if method == Method::OPTIONS && cors {
        return preflight(&request);
    }

    let Some(route) = Route::match_route(&method, &path) else {
        let body = four_oh_four(&raw_url, &method);
        return simple_response(404, Some(JSON_CONTENT_TYPE), Some(body), cors, head, &[]);
    };

    // The global limiter covers every matched route (F243). Its own headers are only
    // emitted when it fires; the per-route limiter below emits the original headers.
    let ip = peer.to_string();
    if let Err(response) = global_limit(&state.core, &ip, cors) {
        return response;
    }

    let (parts, body) = request.into_parts();
    let mut reply = Reply { cors, head, headers: Vec::new() };
    match route {
        Route::Metadata => {
            let body = json!({ "apiVersions": API_VERSIONS });
            reply.json(200, &body)
        }
        Route::AuthRequestCode => {
            let limit = route_limit(
                &state.core,
                "auth/requestcode",
                &ip,
                AUTH_MAX,
                AUTH_WINDOW,
                reply.cors,
            );
            match limit {
                Ok(headers) => reply.headers = headers,
                Err(response) => return response,
            }
            let body = match read_body(&parts.headers, body, reply.cors).await {
                Ok(body) => body,
                Err(response) => return reply.attach(response),
            };
            let request = match validate_request_code(&body) {
                Ok(request) => request,
                Err(message) => {
                    return reply.fastify(FastifyError::new(400, "FST_ERR_VALIDATION", message));
                }
            };
            request_code(&state.core, &reply, request).await
        }
        Route::AuthRequest => {
            let limit =
                route_limit(&state.core, "auth/request", &ip, AUTH_MAX, AUTH_WINDOW, reply.cors);
            match limit {
                Ok(headers) => reply.headers = headers,
                Err(response) => return response,
            }
            let body = match read_body(&parts.headers, body, reply.cors).await {
                Ok(body) => body,
                Err(response) => return reply.attach(response),
            };
            let request = match validate_request_token(&body) {
                Ok(request) => request,
                Err(message) => {
                    return reply.fastify(FastifyError::new(400, "FST_ERR_VALIDATION", message));
                }
            };
            request_token(&state, &reply, request).await
        }
        Route::Playlists => {
            let Some((token_id, _token)) = authenticate(&state.core, &parts.headers) else {
                return reply.unauthorized();
            };
            let limit = route_limit(
                &state.core,
                "playlists",
                &token_id,
                PLAYLISTS_MAX,
                PLAYLISTS_WINDOW,
                reply.cors,
            );
            match limit {
                Ok(headers) => reply.headers = headers,
                Err(response) => return response,
            }
            playlists(&state.core, &reply).await
        }
        Route::State => {
            let Some((token_id, _token)) = authenticate(&state.core, &parts.headers) else {
                return reply.unauthorized();
            };
            let limit =
                route_limit(&state.core, "state", &token_id, STATE_MAX, STATE_WINDOW, reply.cors);
            match limit {
                Ok(headers) => reply.headers = headers,
                Err(response) => return response,
            }
            let wire = transform_player_state(&state.core.backend.state());
            reply.json(200, &wire)
        }
        Route::Command => {
            let body = match read_body(&parts.headers, body, reply.cors).await {
                Ok(body) => body,
                Err(response) => return reply.attach(response),
            };
            let request = match validate_command(&body) {
                Ok(request) => request,
                Err(message) => {
                    return reply.fastify(FastifyError::new(400, "FST_ERR_VALIDATION", message));
                }
            };
            let Some((token_id, _token)) = authenticate(&state.core, &parts.headers) else {
                return reply.unauthorized();
            };
            let limit = route_limit(
                &state.core,
                "command",
                &token_id,
                COMMAND_MAX,
                COMMAND_WINDOW,
                reply.cors,
            );
            match limit {
                Ok(headers) => reply.headers = headers,
                Err(response) => return response,
            }
            command(&state.core, &reply, request).await
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Metadata,
    AuthRequestCode,
    AuthRequest,
    Playlists,
    State,
    Command,
}

impl Route {
    fn match_route(method: &Method, path: &str) -> Option<Self> {
        let get = method == Method::GET || method == Method::HEAD;
        match (method.as_str(), path) {
            ("GET" | "HEAD", "/metadata") if get => Some(Self::Metadata),
            ("POST", "/api/v1/auth/requestcode") => Some(Self::AuthRequestCode),
            ("POST", "/api/v1/auth/request") => Some(Self::AuthRequest),
            ("GET" | "HEAD", "/api/v1/playlists") if get => Some(Self::Playlists),
            ("GET" | "HEAD", "/api/v1/state") if get => Some(Self::State),
            ("POST", "/api/v1/command") => Some(Self::Command),
            _ => None,
        }
    }
}

/// A response under construction: CORS for this request, HEAD handling and the
/// rate-limit headers accumulated so far.
struct Reply {
    cors: bool,
    head: bool,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl Reply {
    fn attach(&self, response: Response) -> Response {
        attach_headers(response, &self.headers)
    }

    fn json<T: serde::Serialize>(&self, status: u16, body: &T) -> Response {
        let body = serde_json::to_value(body).unwrap_or(Value::Null);
        self.value(status, &body)
    }

    fn value(&self, status: u16, body: &Value) -> Response {
        simple_response(
            status,
            Some(JSON_CONTENT_TYPE),
            Some(body.clone()),
            self.cors,
            self.head,
            &self.headers,
        )
    }

    fn fastify(&self, error: FastifyError) -> Response {
        self.value(error.status, &error.body())
    }

    fn api_error(&self, error: ApiError) -> Response {
        self.value(error.status(), &error.body())
    }

    fn unauthorized(&self) -> Response {
        let body = json!({ "error": "UNAUTHORIZED" });
        self.value(401, &body)
    }

    fn no_content(&self) -> Response {
        simple_response(204, None, None, self.cors, self.head, &self.headers)
    }
}

fn attach_headers(mut response: Response, headers: &[(HeaderName, HeaderValue)]) -> Response {
    for (name, value) in headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

fn with_header(mut response: Response, name: HeaderName, value: &'static str) -> Response {
    response.headers_mut().insert(name, HeaderValue::from_static(value));
    response
}

/// Serializes a body and builds the response (or its HEAD shell).
fn simple_response(
    status: u16,
    content_type: Option<&'static str>,
    body: Option<Value>,
    cors: bool,
    head: bool,
    headers: &[(HeaderName, HeaderValue)],
) -> Response {
    let mut builder =
        Response::builder().status(StatusCode::from_u16(status).unwrap_or(StatusCode::OK));
    let body = body.map(|value| serde_json::to_vec(&value).unwrap_or_else(|_| b"null".to_vec()));
    if let Some(content_type) = content_type {
        builder = builder.header(CONTENT_TYPE, content_type);
    }
    if let Some(body) = &body {
        builder = builder.header(CONTENT_LENGTH, body.len());
    }
    if cors {
        builder = builder.header(ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    }
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let body = match (body, head) {
        (Some(body), false) => Body::from(body),
        _ => Body::empty(),
    };
    builder.body(body).unwrap_or_else(|_| Response::new(Body::empty()))
}

fn four_oh_four(raw_url: &str, method: &Method) -> Value {
    // fastify's basic404 field order: message, error, statusCode.
    let mut body = Map::new();
    body.insert(
        "message".into(),
        json!(format!("Route {}:{} not found", method.as_str(), raw_url)),
    );
    body.insert("error".into(), json!("Not Found"));
    body.insert("statusCode".into(), json!(404));
    Value::Object(body)
}

/// `@fastify/cors` preflight handling (only reachable while the wildcard is on).
fn preflight(request: &Request) -> Response {
    let headers = request.headers();
    let origin = headers.get(ORIGIN);
    let requested_method = headers.get("access-control-request-method");
    if origin.is_none() || requested_method.is_none() {
        let mut response = Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header(CONTENT_TYPE, "text/plain")
            .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(Body::from("Invalid Preflight Request"))
            .unwrap();
        response.headers_mut().insert(CONTENT_LENGTH, HeaderValue::from(25));
        return response;
    }
    let mut builder = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(ACCESS_CONTROL_ALLOW_METHODS, "GET,HEAD,POST")
        .header(VARY, "Access-Control-Request-Headers")
        .header(CONTENT_LENGTH, "0");
    if let Some(requested) = headers.get("access-control-request-headers") {
        builder = builder.header(ACCESS_CONTROL_ALLOW_HEADERS, requested.clone());
    }
    builder.body(Body::empty()).unwrap()
}

/// Rejects URLs whose percent escapes are invalid, like find-my-way's `onBadUrl`.
fn has_valid_escapes(path: &str) -> bool {
    let bytes = path.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

fn rate_headers(outcome: &RateOutcome) -> Vec<(HeaderName, HeaderValue)> {
    let mut headers = vec![
        (HeaderName::from_static("x-ratelimit-limit"), HeaderValue::from(outcome.max)),
        (
            HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from(if outcome.allowed { outcome.remaining } else { 0 }),
        ),
        (HeaderName::from_static("x-ratelimit-reset"), HeaderValue::from(outcome.reset_seconds)),
    ];
    if let Some(retry) = outcome.retry_after_seconds {
        headers.push((HeaderName::from_static("retry-after"), HeaderValue::from(retry)));
    }
    headers
}

fn rate_limited(outcome: &RateOutcome, cors: bool) -> Response {
    let mut body = Map::new();
    body.insert("statusCode".into(), json!(429));
    body.insert("error".into(), json!("Too Many Requests"));
    body.insert("message".into(), json!(outcome.message()));
    simple_response(
        429,
        Some(JSON_CONTENT_TYPE),
        Some(Value::Object(body)),
        cors,
        false,
        &rate_headers(outcome),
    )
}

/// The per-route limiter; the returned headers belong on the response either way.
fn route_limit(
    core: &Core,
    bucket: &'static str,
    key: &str,
    max: u32,
    window: Duration,
    cors: bool,
) -> Result<Vec<(HeaderName, HeaderValue)>, Response> {
    let outcome = core.limiter.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).check(
        format!("{bucket}|{key}"),
        max,
        window,
        Instant::now(),
    );
    if outcome.allowed { Ok(rate_headers(&outcome)) } else { Err(rate_limited(&outcome, cors)) }
}

/// The global limiter (100 requests per minute per client IP, F243). It reports only
/// when it fires; the route limiter owns the headers normal responses carry.
fn global_limit(core: &Core, ip: &str, cors: bool) -> Result<(), Response> {
    let outcome = core.limiter.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).check(
        format!("global|{ip}"),
        GLOBAL_MAX,
        GLOBAL_WINDOW,
        Instant::now(),
    );
    if outcome.allowed { Ok(()) } else { Err(rate_limited(&outcome, cors)) }
}

/// Reads and parses a request body exactly like fastify's default parsers.
async fn read_body(
    headers: &axum::http::HeaderMap,
    body: Body,
    cors: bool,
) -> Result<Value, Response> {
    let Some(content_type) = headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok()) else {
        return Err(FastifyError::new(
            415,
            "FST_ERR_CTP_INVALID_MEDIA_TYPE",
            "Unsupported Media Type",
        )
        .body_response(cors));
    };
    let mime = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let is_json = mime == "application/json";
    let is_text = mime == "text/plain";
    if !is_json && !is_text {
        return Err(FastifyError::new(
            415,
            "FST_ERR_CTP_INVALID_MEDIA_TYPE",
            "Unsupported Media Type",
        )
        .body_response(cors));
    }
    if let Some(length) = headers.get(CONTENT_LENGTH).and_then(|value| value.to_str().ok())
        && length.parse::<usize>().is_ok_and(|length| length > BODY_LIMIT)
    {
        return Err(body_too_large(cors));
    }
    let bytes = match axum::body::to_bytes(body, BODY_LIMIT + 1).await {
        Ok(bytes) => bytes,
        Err(_) => return Err(body_too_large(cors)),
    };
    if bytes.len() > BODY_LIMIT {
        return Err(body_too_large(cors));
    }
    if is_text {
        return Ok(Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    }
    if bytes.is_empty() {
        return Err(FastifyError::new(
            400,
            "FST_ERR_CTP_EMPTY_JSON_BODY",
            "Body cannot be empty when content-type is set to 'application/json'",
        )
        .body_response(cors));
    }
    serde_json::from_slice(&bytes).map_err(|_| {
        FastifyError::new(
            400,
            "FST_ERR_CTP_INVALID_JSON_BODY",
            "Body is not valid JSON but content-type is set to 'application/json'",
        )
        .body_response(cors)
    })
}

fn body_too_large(cors: bool) -> Response {
    let mut response =
        FastifyError::new(413, "FST_ERR_CTP_BODY_TOO_LARGE", "Request body is too large")
            .body_response(cors);
    response
        .headers_mut()
        .insert(axum::http::header::CONNECTION, HeaderValue::from_static("close"));
    response
}

impl FastifyError {
    /// A response carrying this error's JSON body (used before a `Reply` exists).
    fn body_response(&self, cors: bool) -> Response {
        simple_response(self.status, Some(JSON_CONTENT_TYPE), Some(self.body()), cors, false, &[])
    }
}

/// `isAuthValidMiddlewareAsync`: raw `Authorization` header value against the token
/// hashes. Returns `(tokenId, token)` for the rate-limit key and revocation.
fn authenticate(core: &Core, headers: &axum::http::HeaderMap) -> Option<(String, String)> {
    let token = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?.to_string();
    let token_id = crate::auth::validate_token(core.store.secrets(), &token)?;
    Some((token_id, token))
}

/// `POST /api/v1/auth/requestcode` (F244, F258).
async fn request_code(
    core: &Arc<Core>,
    reply: &Reply,
    request: crate::command::RequestCodeBody,
) -> Response {
    if !core.auth_window.is_enabled() {
        return reply.api_error(ApiError::authorization_disabled());
    }
    let started = Instant::now();
    let mut allocated = None;
    loop {
        if started.elapsed() > AUTH_CODE_TIMEOUT {
            break;
        }
        tokio::time::sleep(AUTH_CODE_RETRY_DELAY).await;
        if started.elapsed() > AUTH_CODE_TIMEOUT {
            break;
        }
        let now = Instant::now();
        let candidate = core.codes.lock().unwrap().allocate_once(
            &request.app_id,
            &request.app_version,
            &request.app_name,
            crate::auth::AUTH_CODE_DIGITS,
            core.config.code_ttl,
            now,
        );
        if let Some(code) = candidate {
            allocated = Some(code);
            break;
        }
    }
    match allocated {
        Some(code) => reply.value(200, &json!({ "code": code })),
        None => reply.api_error(ApiError::authorization_time_out()),
    }
}

/// Keeps the in-flight authorization count correct even when the handler future is
/// dropped because the client disconnected.
struct InFlight(Arc<Core>);

impl InFlight {
    fn acquire(core: &Arc<Core>) -> Option<Self> {
        let previous = core.in_flight.fetch_add(1, Ordering::SeqCst);
        if previous >= AUTHORIZATION_WINDOW_LIMIT {
            core.in_flight.fetch_sub(1, Ordering::SeqCst);
            None
        } else {
            Some(Self(Arc::clone(core)))
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `POST /api/v1/auth/request` (F245, F259, F262).
async fn request_token(
    state: &Arc<HttpState>,
    reply: &Reply,
    request: crate::command::RequestTokenBody,
) -> Response {
    let core = &state.core;
    let Some(_in_flight) = InFlight::acquire(core) else {
        return reply.api_error(ApiError::authorization_too_many());
    };
    if !core.auth_window.is_enabled() {
        return reply.api_error(ApiError::authorization_disabled());
    }
    // A global attempt cap independent of the source IP closes the brute-force hole
    // where a local attacker rotates loopback addresses to bypass the per-IP limiter.
    let guess = core.limiter.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).check(
        "auth/request|global".into(),
        AUTH_GUESS_MAX,
        AUTH_GUESS_WINDOW,
        Instant::now(),
    );
    if !guess.allowed {
        return rate_limited(&guess, reply.cors);
    }
    let Some(entry) =
        core.codes.lock().unwrap().take_if_valid(&request.app_id, &request.code, Instant::now())
    else {
        return reply.api_error(ApiError::authorization_invalid());
    };
    let request_id = match random_uuid_v4() {
        Ok(id) => id,
        Err(error) => {
            let _ = error;
            return reply.value(500, &internal_error_body());
        }
    };
    let authorization = crate::auth::AuthorizationRequest {
        request_id,
        app_id: entry.app_id.clone(),
        app_name: entry.app_name.clone(),
        app_version: entry.app_version.clone(),
        code: request.code.clone(),
    };
    let approved =
        tokio::time::timeout(core.config.auth_timeout, core.authorizer.authorize(authorization))
            .await
            .unwrap_or(false);
    if !approved {
        return reply.api_error(ApiError::authorization_denied());
    }
    let token = match create_auth_token(
        core.store.secrets(),
        &entry.app_id,
        &entry.app_version,
        &entry.app_name,
    ) {
        Ok(token) => token,
        Err(_) => return reply.value(500, &internal_error_body()),
    };
    // A successful approval closes the authorization window (spec §13.3).
    core.auth_window.set(false, core.config.auth_window_auto_disable);
    sweep_tokens(core, &state.io).await;
    reply.value(200, &json!({ "token": token }))
}

/// `GET /api/v1/playlists` (F246).
async fn playlists(core: &Core, reply: &Reply) -> Response {
    let fetched = tokio::time::timeout(PLAYLISTS_TIMEOUT, core.playlists.playlists()).await;
    match fetched {
        Ok(Ok(playlists)) => reply.json(200, &playlists),
        // Any backend failure or slow page becomes YOUTUBE_MUSIC_TIME_OUT, as any
        // exception from the old page invoke was reported as a timeout.
        Ok(Err(_)) | Err(_) => reply.api_error(ApiError::youtube_music_time_out()),
    }
}

/// `POST /api/v1/command` (F248–F256). Runtime validation failures use the defined API
/// errors; accepted commands answer `204 No Content` even when the backend rejects the
/// command, matching the original's fire-and-forget dispatch.
async fn command(core: &Core, reply: &Reply, request: crate::command::CommandRequest) -> Response {
    let state = core.backend.state();
    let command = match to_core_command(&request, &state) {
        Ok(command) => command,
        Err(error) => return reply.api_error(error),
    };
    let _ = tokio::time::timeout(COMMAND_TIMEOUT, core.backend.execute(command)).await;
    reply.no_content()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_match_exactly_including_trailing_slashes() {
        assert_eq!(Route::match_route(&Method::GET, "/metadata"), Some(Route::Metadata));
        assert_eq!(Route::match_route(&Method::HEAD, "/metadata"), Some(Route::Metadata));
        assert_eq!(Route::match_route(&Method::GET, "/metadata/"), None);
        assert_eq!(Route::match_route(&Method::POST, "/metadata"), None);
        assert_eq!(
            Route::match_route(&Method::POST, "/api/v1/auth/requestcode"),
            Some(Route::AuthRequestCode)
        );
        assert_eq!(
            Route::match_route(&Method::POST, "/api/v1/auth/request"),
            Some(Route::AuthRequest)
        );
        assert_eq!(Route::match_route(&Method::GET, "/api/v1/playlists"), Some(Route::Playlists));
        assert_eq!(Route::match_route(&Method::GET, "/api/v1/state"), Some(Route::State));
        assert_eq!(Route::match_route(&Method::POST, "/api/v1/command"), Some(Route::Command));
        assert_eq!(Route::match_route(&Method::GET, "/api/v1/command"), None);
        assert_eq!(Route::match_route(&Method::OPTIONS, "/metadata"), None);
    }

    #[test]
    fn host_header_must_be_a_well_formed_local_host_and_port() {
        for bad in [
            "",
            "   ",
            "[::1]evil",
            "[::1]:bad",
            "[::1]:99999",
            "localhost:",
            "localhost:0",
            "127.0.0.1:abc",
            "evil.example",
            "localhost.evil.example",
        ] {
            assert!(!host_header_allowed(bad), "malformed or external Host accepted: {bad:?}");
        }
        for good in [
            "localhost",
            "localhost:9863",
            "127.0.0.1:9863",
            "192.168.1.20:9863",
            "[::1]",
            "[fd00::1]:9863",
            "ytmdesktop.local:9863",
            "myhost:9863",
        ] {
            assert!(host_header_allowed(good), "local Host rejected: {good:?}");
        }
    }

    #[test]
    fn bad_percent_escapes_are_detected() {
        assert!(has_valid_escapes("/metadata"));
        assert!(has_valid_escapes("/a%20b"));
        assert!(!has_valid_escapes("/%zz"));
        assert!(!has_valid_escapes("/%2"));
    }

    #[test]
    fn not_found_body_uses_fastify_order() {
        let body = four_oh_four("/nope?x=1", &Method::GET);
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"message":"Route GET:/nope?x=1 not found","error":"Not Found","statusCode":404}"#
        );
    }

    #[test]
    fn rate_limit_headers_round_trip() {
        let outcome = RateOutcome {
            allowed: false,
            max: 5,
            remaining: 0,
            reset_seconds: 60,
            retry_after_seconds: Some(60),
            ttl_ms: 60_000,
        };
        let response = rate_limited(&outcome, true);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["x-ratelimit-limit"], "5");
        assert_eq!(response.headers()["x-ratelimit-remaining"], "0");
        assert_eq!(response.headers()["x-ratelimit-reset"], "60");
        assert_eq!(response.headers()["retry-after"], "60");
        assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    }

    #[tokio::test]
    async fn body_parsing_matches_fastify_errors() {
        let mut headers = axum::http::HeaderMap::new();
        assert_eq!(read_body(&headers, Body::empty(), true).await.unwrap_err().status(), 415);

        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert_eq!(read_body(&headers, Body::empty(), true).await.unwrap_err().status(), 400);
        assert_eq!(read_body(&headers, Body::from("{"), true).await.unwrap_err().status(), 400);

        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let body = read_body(&headers, Body::from("{}"), true).await.unwrap();
        assert_eq!(body, json!("{}"));

        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
        let body = read_body(&headers, Body::from(r#"{"a":1}"#), true).await.unwrap();
        assert_eq!(body["a"], 1);

        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/xml"));
        assert_eq!(read_body(&headers, Body::from("<a/>"), true).await.unwrap_err().status(), 415);
    }

    #[test]
    fn preflight_requires_origin_and_method() {
        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/metadata")
            .body(Body::empty())
            .unwrap();
        assert_eq!(preflight(&request).status(), 400);

        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/metadata")
            .header(ORIGIN, "http://example.com")
            .header("access-control-request-method", "GET")
            .header("access-control-request-headers", "authorization")
            .body(Body::empty())
            .unwrap();
        let response = preflight(&request);
        assert_eq!(response.status(), 204);
        assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_METHODS], "GET,HEAD,POST");
        assert_eq!(response.headers()[ACCESS_CONTROL_ALLOW_HEADERS], "authorization");
        assert_eq!(response.headers()[VARY], "Access-Control-Request-Headers");
        assert_eq!(response.headers()[CONTENT_LENGTH], "0");
    }
}
