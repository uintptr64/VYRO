//! Typed errors for the native audio engine.
//!
//! Every error that can reach the UI or the fallback controller is typed: the UI
//! needs to tell a YouTube block from a missing device, and the fallback
//! controller needs to know which failures mean "stop asking YouTube". Messages
//! never contain session cookies, `Authorization` values or full media URLs.

use std::fmt;

use ytm_core::CoreError;

/// Why a track could not be resolved to a playable audio stream.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolutionError {
    /// YouTube asked for a sign-in / bot check (`LOGIN_REQUIRED`).
    #[error("bot check / login required: {reason}")]
    BotCheck {
        /// YouTube's own short reason (English), e.g. "Sign in to confirm you're not a bot".
        reason: String,
    },
    /// Sign-in is required (or the signed-in session expired / was rejected).
    #[error("login required: {reason}")]
    LoginRequired {
        /// YouTube's own short reason.
        reason: String,
    },
    /// YouTube showed an account warning (suspended, verify, policy warning, ...).
    #[error("account warning: {reason}")]
    AccountWarning {
        /// Short description of the warning.
        reason: String,
    },
    /// YouTube rate-limited or blocked the request (HTTP 429/403 or an explicit block page).
    #[error("request blocked: {reason}")]
    Blocked {
        /// What the server said, without echoing request secrets.
        reason: String,
    },
    /// Rate limited (HTTP 429); `retry_after_secs` is YouTube's hint when present.
    #[error("rate limited (retry after {retry_after_secs:?} s)")]
    RateLimited {
        /// `Retry-After` header value, if any.
        retry_after_secs: Option<u64>,
    },
    /// Age-restricted content. Never worked around.
    #[error("age restricted: {reason}")]
    AgeRestricted {
        /// YouTube's reason text.
        reason: String,
    },
    /// Region-restricted content. Never worked around.
    #[error("region restricted: {reason}")]
    RegionRestricted {
        /// YouTube's reason text.
        reason: String,
    },
    /// The track is DRM-protected or paid-only beyond the session's entitlement.
    #[error("entitlement/DRM restriction: {reason}")]
    Entitlement {
        /// Short description.
        reason: String,
    },
    /// A live stream with no playable live audio path offered.
    #[error("live stream: {reason}")]
    LiveUnsupported {
        /// YouTube's reason or status.
        reason: String,
    },
    /// YouTube says this one video cannot be played (removed, blocked, unlisted).
    #[error("video unavailable: {reason}")]
    Unavailable {
        /// YouTube's reason text.
        reason: String,
    },
    /// The response demands an attestation / PO token. Never generated or
    /// replayed by this engine; the track falls back to the web player and
    /// automatic resolution stops.
    #[error("attestation token required: {reason}")]
    AttestationRequired {
        /// What the response said.
        reason: String,
    },
    /// The sandboxed player-script runner could not solve the cipher.
    #[error("player script runner failed for {client}: {detail}")]
    ScriptFailed {
        /// Client that returned the ciphered format.
        client: &'static str,
        /// Short sandbox/fetch detail.
        detail: String,
    },
    /// The stream URL is ciphered (`signatureCipher`) or carries an `n` challenge.
    ///
    /// Solving those requires running YouTube's player script. The engine does
    /// not do that in this prototype: it reports this typed failure so the app
    /// can hand the track to the web player. If a player-script runner is added,
    /// it belongs in `resolver` behind a small JS engine with time and memory
    /// limits and no file/network access.
    #[error("player script needed for {client}: {why}")]
    PlayerScriptRequired {
        /// Client that returned the ciphered format.
        client: &'static str,
        /// `signatureCipher` or `n parameter`.
        why: &'static str,
    },
    /// A format was offered with DRM protection.
    #[error("DRM protected format (itag {itag})")]
    DrmProtected {
        /// Format itag.
        itag: u32,
    },
    /// The player response had no usable audio-only format for this account.
    #[error("no usable audio-only format from {client}: {reason}")]
    NoAudioFormat {
        /// Client tried last.
        client: &'static str,
        /// Why nothing was picked.
        reason: String,
    },
    /// The signed-in mode was selected but no in-memory session was supplied.
    #[error("signed-in mode selected without a session")]
    SessionMissing,
    /// A media URL from the response was rejected (not a YouTube media host, or plain HTTP in production).
    #[error("media URL rejected: {reason}")]
    MediaUrlRejected {
        /// Why.
        reason: String,
    },
    /// The HTTP transport failed (DNS, TLS, timeout, connection reset).
    #[error("network error: {detail}")]
    Network {
        /// Short, URL-free detail.
        detail: String,
    },
    /// The HTTP server returned an unexpected status on the API request.
    #[error("API HTTP {status}: {detail}")]
    Http {
        /// HTTP status code.
        status: u16,
        /// Short, URL-free detail.
        detail: String,
    },
    /// The JSON answer was malformed or missing fields.
    #[error("could not parse player response: {detail}")]
    Parse {
        /// Short detail.
        detail: String,
    },
    /// Politeness back-off is active after an earlier error.
    #[error("backing off for {retry_in_secs} s after: {reason}")]
    Backoff {
        /// Seconds left in the back-off.
        retry_in_secs: u64,
        /// The earlier error that started the back-off.
        reason: String,
    },
    /// The engine stopped asking YouTube after a block or account warning.
    #[error("native audio stopped: {reason}")]
    Stopped {
        /// Clear message shown to the user.
        reason: String,
    },
}

/// The player script could not be downloaded (network or server error), as
/// opposed to not being solved. See `script_error_to_resolution`.
fn download_failed(detail: &str) -> bool {
    detail.starts_with("script fetch: network") || detail.starts_with("script fetch: HTTP 5")
}

impl ResolutionError {
    /// `true` only for a bot check, account warning or block: the engine stops
    /// asking YouTube. A private or unavailable track is not one of these.
    pub fn is_stop_signal(&self) -> bool {
        matches!(
            self,
            Self::BotCheck { .. }
                | Self::AccountWarning { .. }
                | Self::Blocked { .. }
                | Self::RateLimited { .. }
                | Self::AttestationRequired { .. }
                | Self::Stopped { .. }
        )
    }

    /// `true` when the failure is a content limit, not a block: report it and
    /// hand the track over, but do not treat the whole session as blocked.
    pub fn is_content_limit(&self) -> bool {
        matches!(
            self,
            Self::AgeRestricted { .. } | Self::RegionRestricted { .. } | Self::Entitlement { .. }
        )
    }

    /// `true` for failures of the network or of YouTube's servers; only a run
    /// of these starts a back-off.
    pub fn is_server_trouble(&self) -> bool {
        matches!(self, Self::Network { .. })
            || matches!(self, Self::Http { status, .. } if *status >= 500)
    }

    /// The reason shown to the user.
    pub fn reason(&self) -> FailureReason {
        use FailureReason as Why;
        match self {
            Self::DrmProtected { .. } => Why::Protected,
            Self::BotCheck { .. }
            | Self::AccountWarning { .. }
            | Self::AttestationRequired { .. } => Why::VerificationRequired,
            Self::Blocked { .. } | Self::RateLimited { .. } | Self::Stopped { .. } => Why::Blocked,
            Self::AgeRestricted { .. } | Self::RegionRestricted { .. } => {
                Why::AgeOrRegionRestricted
            }
            Self::LoginRequired { .. } | Self::SessionMissing => Why::PrivateOrSignIn,
            Self::Entitlement { .. } => Why::MembersOrPaid,
            Self::LiveUnsupported { .. } => Why::LiveUnsupported,
            Self::Unavailable { .. } => Why::Unavailable,
            Self::Network { .. } | Self::Backoff { .. } => Why::Network,
            Self::Http { status, .. } if *status >= 500 => Why::Network,
            Self::ScriptFailed { detail, .. } if download_failed(detail) => Why::Network,
            Self::ScriptFailed { .. }
            | Self::PlayerScriptRequired { .. }
            | Self::NoAudioFormat { .. }
            | Self::MediaUrlRejected { .. }
            | Self::Http { .. }
            | Self::Parse { .. } => Why::YouTubeChanged,
        }
    }

    /// Short stable label for measurement tables and logs.
    pub fn label(&self) -> &'static str {
        match self {
            Self::BotCheck { .. } => "bot_check",
            Self::LoginRequired { .. } => "login_required",
            Self::AccountWarning { .. } => "account_warning",
            Self::Blocked { .. } => "blocked",
            Self::RateLimited { .. } => "rate_limited",
            Self::AgeRestricted { .. } => "age_restricted",
            Self::RegionRestricted { .. } => "region_restricted",
            Self::Entitlement { .. } => "entitlement",
            Self::AttestationRequired { .. } => "attestation_required",
            Self::ScriptFailed { detail, .. } if download_failed(detail) => "script_fetch",
            Self::ScriptFailed { .. } => "script_failed",
            Self::PlayerScriptRequired { .. } => "player_script_required",
            Self::DrmProtected { .. } => "drm_protected",
            Self::LiveUnsupported { .. } => "live_unsupported",
            Self::Unavailable { .. } => "unavailable",
            Self::NoAudioFormat { .. } => "no_audio_format",
            Self::SessionMissing => "session_missing",
            Self::MediaUrlRejected { .. } => "media_url_rejected",
            Self::Network { .. } => "network",
            Self::Http { .. } => "http",
            Self::Parse { .. } => "parse",
            Self::Backoff { .. } => "backoff",
            Self::Stopped { .. } => "stopped",
        }
    }
}

/// The closed list of reasons a track did not play, with plain texts for the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureReason {
    /// DRM-protected.
    Protected,
    /// Bot check, account warning or attestation demand.
    VerificationRequired,
    /// HTTP 403/429: YouTube refuses requests.
    Blocked,
    /// The media server would not serve the song's audio. Not an account or
    /// address block.
    MediaRefused,
    /// Age or region restriction.
    AgeOrRegionRestricted,
    /// Private track or sign-in needed.
    PrivateOrSignIn,
    /// Members-only, Premium-only or paid.
    MembersOrPaid,
    /// Live stream.
    LiveUnsupported,
    /// Removed or otherwise unavailable track.
    Unavailable,
    /// Network or server failure.
    Network,
    /// The answer or script is not what this version understands.
    YouTubeChanged,
    /// Local decoding or audio output.
    Device,
}

impl FailureReason {
    /// Plain text for the user.
    pub const fn text(self) -> &'static str {
        match self {
            Self::Protected => "Protected track (DRM), cannot play",
            Self::VerificationRequired => "YouTube requires verification this app will not do",
            Self::Blocked => "YouTube is refusing requests",
            Self::MediaRefused => "The rest of this song could not be loaded",
            Self::AgeOrRegionRestricted => "Age or region restricted",
            Self::PrivateOrSignIn => "Private track or sign-in required",
            Self::MembersOrPaid => "Members-only or paid",
            Self::LiveUnsupported => "This live stream can't be played",
            Self::Unavailable => "This track is unavailable",
            Self::Network => "Network problem",
            Self::YouTubeChanged => "YouTube changed something",
            Self::Device => "Audio output or decoding problem",
        }
    }
}

/// Every error the native audio crate can return.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum NativeAudioError {
    /// Stream resolution failed (no stream, limit, block, cipher, ...).
    #[error("{0}")]
    Resolution(#[from] ResolutionError),
    /// The media stream request was refused or broke mid-stream.
    #[error("stream rejected (HTTP {status}): {detail}")]
    StreamRejected {
        /// HTTP status.
        status: u16,
        /// The server's `Retry-After`, in seconds.
        retry_after: Option<u64>,
        /// Short detail.
        detail: String,
    },
    /// A network/IO error while reading the media stream.
    #[error("stream network error: {detail}")]
    StreamNetwork {
        /// Short detail.
        detail: String,
    },
    /// Decoding failed (unsupported container/codec, corrupt packet).
    #[error("decode error: {detail}")]
    Decode {
        /// Short detail.
        detail: String,
    },
    /// Audio output could not be opened or wrote failed.
    #[error("audio output error: {detail}")]
    Output {
        /// Short detail.
        detail: String,
    },
    /// The engine has been shut down or was never started.
    #[error("{0} is unavailable")]
    Unavailable(&'static str),
    /// A command argument was rejected.
    #[error("invalid argument: {detail}")]
    InvalidArgument {
        /// What was wrong.
        detail: String,
    },
    /// The command is not supported by the native audio engine.
    #[error("command is not supported by the native audio backend: {detail}")]
    Unsupported {
        /// Which command / feature.
        detail: String,
    },
    /// The playback thread was stopped (shutdown or a newer track replaced it).
    #[error("playback cancelled")]
    Cancelled,
}

impl NativeAudioError {
    /// The reason shown to the user.
    pub fn reason(&self) -> FailureReason {
        match self {
            Self::Resolution(err) => err.reason(),
            Self::StreamNetwork { .. } => FailureReason::Network,
            Self::StreamRejected { status, .. } if *status >= 500 => FailureReason::Network,
            Self::StreamRejected { status: 403 | 410 | 429, .. } => FailureReason::MediaRefused,
            Self::StreamRejected { .. } => FailureReason::YouTubeChanged,
            _ => FailureReason::Device,
        }
    }

    /// Whether this failure should hand the track to the web player.
    pub fn should_fallback(&self) -> bool {
        match self {
            Self::Resolution(_) => true,
            Self::StreamRejected { status, .. } => matches!(status, 401 | 403 | 404 | 410 | 429),
            Self::StreamNetwork { .. } | Self::Decode { .. } => true,
            _ => false,
        }
    }

    /// A sign of a block / account warning that must stop automatic resolution.
    pub fn stop_signal(&self) -> Option<String> {
        match self {
            Self::Resolution(err) if err.is_stop_signal() => Some(err.to_string()),
            _ => None,
        }
    }
}

impl From<NativeAudioError> for CoreError {
    fn from(err: NativeAudioError) -> Self {
        match err {
            NativeAudioError::Unavailable(what) => CoreError::Unavailable(what),
            NativeAudioError::InvalidArgument { detail } => CoreError::InvalidArgument(detail),
            NativeAudioError::Unsupported { detail } => CoreError::Unsupported(detail),
            other => CoreError::Backend(other.to_string()),
        }
    }
}

impl fmt::Display for StreamDebugHost<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Sanitizes free text from a remote response for errors/logs: strips control
/// characters, replaces URL-like tokens (which may carry signed query strings)
/// with `[url]`, and caps the length.
pub fn clean_detail(input: &str) -> String {
    let mut out = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() && out.chars().count() < 200 {
        if input[i..].starts_with("http://") || input[i..].starts_with("https://") {
            out.push_str("[url]");
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'"' | b'\'' | b'<' | b'>')
            {
                i += 1;
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        if !ch.is_control() {
            out.push(ch);
        } else if ch == '\n' || ch == '\r' || ch == '\t' {
            out.push(' ');
        }
        i += ch.len_utf8();
    }
    out.trim().to_string()
}

/// Extracts only a URL's host for diagnostic display (never path or query, which
/// carry stream tokens). Returns `"invalid-url"` for anything unparsable.
pub fn url_host_for_diag(url: &str) -> String {
    let Some((_, rest)) = url.split_once("://") else {
        return "invalid-url".to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once(':').map(|(h, _)| h).unwrap_or(authority);
    if host.is_empty() || host.contains('@') {
        "invalid-url".to_owned()
    } else {
        host.to_ascii_lowercase()
    }
}

/// Wrapper that formats only the host of a URL.
pub struct StreamDebugHost<'a>(pub &'a str);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_resolution_error_is_a_stop_signal() {
        let error = ResolutionError::Stopped { reason: "blocked earlier".to_owned() };
        assert!(error.is_stop_signal());
        assert!(NativeAudioError::Resolution(error).stop_signal().is_some());
    }

    #[test]
    fn clean_detail_handles_unicode_and_long_hostile_text() {
        let text = format!(
            "blocked: https://example.test/é/\u{2028}?token=SECRET\u{0007}{}",
            "é".repeat(1000)
        );
        let clean = clean_detail(&text);
        assert!(!clean.contains("SECRET"));
        assert!(!clean.contains('\u{0007}'));
        assert!(clean.chars().count() <= 200);
        assert_eq!(
            url_host_for_diag("https://rr1.googlevideo.com:443/videoplayback?sig=x"),
            "rr1.googlevideo.com"
        );
        assert_eq!(url_host_for_diag("https://user@evil.test/x"), "invalid-url");
    }

    #[test]
    fn clean_detail_strips_urls_and_controls() {
        let text = format!(
            "blocked: https://rr1.googlevideo.com/videoplayback?sig=SECRET\n{}",
            "x".repeat(400)
        );
        let clean = clean_detail(&text);
        assert!(!clean.contains("SECRET"));
        assert!(!clean.contains("googlevideo"));
        assert!(clean.contains("[url]"));
        assert!(clean.len() <= 210);
    }
}

#[cfg(test)]
mod label_tests {
    use super::ResolutionError;

    #[test]
    fn a_failed_download_and_a_failed_solve_have_their_own_labels() {
        let failed = |detail: &str| {
            ResolutionError::ScriptFailed { client: "WEB_REMIX", detail: detail.to_owned() }.label()
        };
        assert_eq!(failed("script fetch: network: timed out"), "script_fetch");
        assert_eq!(failed("script fetch: HTTP 503"), "script_fetch");
        assert_eq!(failed("script fetch: no player id"), "script_failed");
        assert_eq!(failed("script execution: TypeError"), "script_failed");
    }
}
