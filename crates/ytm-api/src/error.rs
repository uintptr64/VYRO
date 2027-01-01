//! Typed failures the UI can branch on without parsing strings.

use thiserror::Error;

/// The [`ApiError::Unavailable`] reason while the app's stop holds every request.
pub const STOPPED_REASON: &str = "stopped after a YouTube block or warning";

/// Everything that can go wrong in a [`crate::MusicApi`] call.
///
/// The UI is expected to branch on the variants (for example, offer sign-in on
/// [`ApiError::NotSignedIn`] or [`ApiError::SessionExpired`], and a retry button on
/// [`ApiError::Offline`] without discarding cached content).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApiError {
    /// The transport failed before an HTTP response was available.
    #[error("network request failed: {0}")]
    Network(String),
    /// There is no usable network connection.
    #[error("the device is offline")]
    Offline,
    /// A write (or an account-only read) needs a signed-in session.
    #[error("not signed in")]
    NotSignedIn,
    /// The stored session was rejected or rotated out; sign in again.
    #[error("your sign-in expired; sign in again")]
    SessionExpired,
    /// The requested item or page was not found.
    #[error("not found: {0}")]
    NotFound(String),
    /// YouTube Music asked the client to slow down.
    #[error("rate limited")]
    RateLimited {
        /// Seconds to wait before retrying, when the server said so.
        retry_after_secs: Option<u64>,
    },
    /// The caller cancelled the request. The UI should ignore this error.
    #[error("request cancelled")]
    Cancelled,
    /// The request was rejected before it was sent (bad id, empty title, …).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// The response arrived but did not match the expected shape.
    #[error("could not parse the response: {0}")]
    Parse(String),
    /// The feature needs the real client, which is not implemented yet.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// The server answered with an error status.
    #[error("server error {status}: {message}")]
    Server {
        /// HTTP status code.
        status: u16,
        /// Short message safe to show or log (never a secret).
        message: String,
    },
}

impl ApiError {
    /// Whether the request was not sent because the app is stopped.
    pub fn is_stopped(&self) -> bool {
        matches!(self, Self::Unavailable(reason) if reason == STOPPED_REASON)
    }

    /// `true` for the cancellation pseudo-error, which callers must ignore.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// `true` when the user must sign in (or sign in again) to proceed.
    pub fn requires_sign_in(&self) -> bool {
        matches!(self, Self::NotSignedIn | Self::SessionExpired)
    }

    /// `true` when retrying the same request later is reasonable.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network(_) | Self::Offline | Self::RateLimited { .. } => true,
            Self::Server { status, .. } => *status >= 500 || *status == 429,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_helpers_cover_the_ui_decisions() {
        assert!(ApiError::Cancelled.is_cancelled());
        assert!(!ApiError::Cancelled.is_retryable());

        assert!(ApiError::NotSignedIn.requires_sign_in());
        assert!(ApiError::SessionExpired.requires_sign_in());
        assert!(!ApiError::Offline.requires_sign_in());

        assert!(ApiError::Offline.is_retryable());
        assert!(ApiError::Network("dns".into()).is_retryable());
        assert!(ApiError::RateLimited { retry_after_secs: Some(30) }.is_retryable());
        assert!(ApiError::Server { status: 503, message: "busy".into() }.is_retryable());
        assert!(ApiError::Server { status: 429, message: "slow".into() }.is_retryable());
        assert!(!ApiError::Server { status: 401, message: "no".into() }.is_retryable());
        assert!(!ApiError::InvalidArgument("id".into()).is_retryable());
        assert!(!ApiError::NotFound("playlist".into()).is_retryable());
    }
}
