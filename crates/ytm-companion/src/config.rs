//! Server configuration and the well-known constants pinned by the spec.

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::time::Duration;

/// The well-known companion server port (spec §13.1, F238).
pub const DEFAULT_PORT: u16 = 9863;

/// The server listens on this computer only: no remote control (owner decision;
/// the original bound `0.0.0.0`).
pub const DEFAULT_BIND_ADDRESS: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// mDNS service type (spec §13.7, F276). The app does not advertise it.
pub const MDNS_SERVICE_TYPE: &str = "_ytmdesktop._tcp.local";

/// The only framed-IPC protocol version the original accepted (F273).
pub const IPC_VERSIONS: [&str; 1] = ["v1"];

/// HTTP/Socket.IO API versions reported by `GET /metadata` (F242).
pub const API_VERSIONS: [&str; 1] = ["v1"];

/// File name (or pipe name) of the framed local IPC socket (F271).
pub const IPC_SOCKET_NAME: &str = "ytmdesktop-ipc";

/// Settings secret key holding the serialized `AuthToken[]` list (F081/F259).
pub const AUTH_TOKENS_SECRET_KEY: &str = "integrations.companionServerAuthTokens";

/// Maximum number of authorization request windows open at once (F245).
pub const AUTHORIZATION_WINDOW_LIMIT: usize = 5;

/// Lifetime of a temporary authorization code (spec §13.3).
pub const AUTH_CODE_TTL: Duration = Duration::from_secs(60);

/// How long a client waits for the user to approve an authorization request (F262).
pub const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Enabling authorization arms this auto-disable timer (F263).
pub const AUTH_WINDOW_AUTO_DISABLE: Duration = Duration::from_secs(5 * 60);

/// Heartbeat interval of the framed IPC socket (F275).
pub const IPC_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Maximum accepted IPC buffer before a connection is treated as malformed.
pub(crate) const IPC_MAX_BUFFER: usize = 1024;

/// Maximum number of simultaneous framed-IPC clients.
pub(crate) const IPC_MAX_CLIENTS: usize = 32;

/// Per-client outbound frame queue. A client that cannot drain this is disconnected
/// rather than allowed to grow memory without bound.
pub(crate) const IPC_CLIENT_QUEUE_CAPACITY: usize = 32;

/// How long one IPC frame write may block before the slow client is dropped.
pub(crate) const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Default whole-request timeout for HTTP handlers (slow bodies included).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Default maximum number of HTTP requests being handled at once.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 64;

/// Default maximum number of simultaneously open HTTP connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 128;

/// Maximum wrong `/api/v1/auth/request` guesses per window across *all* source IPs,
/// independent of the per-IP route limiter (which a local or IPv6 attacker can rotate).
pub(crate) const AUTH_GUESS_MAX: u32 = 10;
pub(crate) const AUTH_GUESS_WINDOW: Duration = Duration::from_secs(60);

/// Where the framed IPC socket lives on this platform (F271).
///
/// Windows uses the named pipe `\\?\pipe\ytmdesktop-ipc`. Everywhere else the
/// first set of `XDG_RUNTIME_DIR`, `TMPDIR`, `TMP`, `TEMP` wins, falling back to
/// `/tmp`; a single trailing `/` is stripped before `/ytmdesktop-ipc` is appended.
pub fn default_ipc_path() -> PathBuf {
    ipc_path_with(|name| std::env::var(name).ok())
}

/// Testable core of [`default_ipc_path`]: `get_env` supplies environment variables.
pub(crate) fn ipc_path_with(get_env: impl Fn(&str) -> Option<String>) -> PathBuf {
    if cfg!(windows) {
        return PathBuf::from(r"\\?\pipe\ytmdesktop-ipc");
    }
    let dirty = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .find_map(get_env)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    let prefix = dirty.strip_suffix('/').unwrap_or(&dirty);
    PathBuf::from(format!("{prefix}/{IPC_SOCKET_NAME}"))
}

/// Everything the server needs that is not a gameplay contract.
///
/// The defaults bind `127.0.0.1:9863` with the original's hard-coded values for
/// the platform IPC path, 60 s auth codes, 30 s authorization wait, the
/// 5 minute authorization auto-disable and the 30 s IPC heartbeat. Tests override
/// the port and IPC path so they never touch the real ones.
#[derive(Debug, Clone)]
pub struct CompanionConfig {
    /// Address to bind. Defaults to `127.0.0.1`; do not widen this.
    pub bind_address: IpAddr,
    /// TCP port to bind. Defaults to [`DEFAULT_PORT`]; `0` asks the OS for a free
    /// port (tests use it, the app must not).
    pub port: u16,
    /// Framed IPC socket path. Defaults to [`default_ipc_path`].
    pub ipc_path: PathBuf,
    /// Whether to advertise over mDNS while enabled. Defaults to `false`.
    pub advertise_mdns: bool,
    /// Default CORS wildcard policy (`Access-Control-Allow-Origin: *`).
    ///
    /// The live setting remains `integrations.companionServerCORSWildcardEnabled`;
    /// this field is the fallback when the store has no value (and lets embedders
    /// configure it without a store).
    pub cors_wildcard: bool,
    /// How long a temporary authorization code stays valid.
    pub code_ttl: Duration,
    /// How long `/auth/request` waits for the user before denying.
    pub auth_timeout: Duration,
    /// How long enabling authorization stays armed before it flips itself off.
    pub auth_window_auto_disable: Duration,
    /// How often IPC clients must send `PING`.
    pub ipc_heartbeat_interval: Duration,
    /// Whole-request timeout for HTTP handlers; a slow body is cancelled at this point.
    pub request_timeout: Duration,
    /// Maximum number of HTTP requests handled concurrently before answering 503.
    pub max_concurrent_requests: usize,
    /// Maximum number of simultaneously open HTTP connections; excess connections are
    /// accepted and immediately closed so the listen backlog cannot pin descriptors.
    pub max_connections: usize,
}

impl Default for CompanionConfig {
    fn default() -> Self {
        Self {
            bind_address: DEFAULT_BIND_ADDRESS,
            port: DEFAULT_PORT,
            ipc_path: default_ipc_path(),
            advertise_mdns: false,
            cors_wildcard: true,
            code_ttl: AUTH_CODE_TTL,
            auth_timeout: AUTHORIZATION_TIMEOUT,
            auth_window_auto_disable: AUTH_WINDOW_AUTO_DISABLE,
            ipc_heartbeat_interval: IPC_HEARTBEAT_INTERVAL,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }
}

impl CompanionConfig {
    /// A configuration bound to loopback on an OS-assigned port with mDNS off, for
    /// tests. The IPC path is still the default; callers override it per test.
    pub fn for_tests(ipc_path: PathBuf) -> Self {
        Self {
            bind_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ipc_path,
            advertise_mdns: false,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_are_pinned() {
        assert_eq!(DEFAULT_PORT, 9863);
        assert_eq!(DEFAULT_BIND_ADDRESS.to_string(), "127.0.0.1");
        assert_eq!(MDNS_SERVICE_TYPE, "_ytmdesktop._tcp.local");
        assert_eq!(IPC_VERSIONS, ["v1"]);
        assert_eq!(API_VERSIONS, ["v1"]);
        assert_eq!(IPC_SOCKET_NAME, "ytmdesktop-ipc");
        assert_eq!(AUTHORIZATION_WINDOW_LIMIT, 5);
    }

    #[test]
    fn defaults_reproduce_the_spec() {
        let config = CompanionConfig::default();
        assert_eq!(config.bind_address, DEFAULT_BIND_ADDRESS);
        assert_eq!(config.port, 9863);
        assert!(!config.advertise_mdns);
        assert_eq!(config.code_ttl, Duration::from_secs(60));
        assert_eq!(config.auth_timeout, Duration::from_secs(30));
        assert_eq!(config.auth_window_auto_disable, Duration::from_secs(300));
        assert_eq!(config.ipc_heartbeat_interval, Duration::from_secs(30));
        assert_eq!(config.request_timeout, Duration::from_secs(60));
        assert_eq!(config.max_concurrent_requests, 64);
        assert_eq!(config.max_connections, 128);
    }

    #[cfg(not(windows))]
    #[test]
    fn ipc_path_precedence_and_trailing_slash() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_string())
        };
        assert_eq!(
            ipc_path_with(env(&[("XDG_RUNTIME_DIR", "/run/user/1000")])),
            PathBuf::from("/run/user/1000/ytmdesktop-ipc")
        );
        assert_eq!(
            ipc_path_with(env(&[("XDG_RUNTIME_DIR", "/run/user/1000/")])),
            PathBuf::from("/run/user/1000/ytmdesktop-ipc")
        );
        assert_eq!(
            ipc_path_with(env(&[("TMPDIR", "/var/tmp"), ("TMP", "/tmp")])),
            PathBuf::from("/var/tmp/ytmdesktop-ipc")
        );
        assert_eq!(
            ipc_path_with(env(&[("TEMP", "/custom")])),
            PathBuf::from("/custom/ytmdesktop-ipc")
        );
        assert_eq!(ipc_path_with(env(&[])), PathBuf::from("/tmp/ytmdesktop-ipc"));
    }
}
