//! Shared error type.

use std::fmt;

/// Anything that can go wrong inside the core contracts.
///
/// Kept deliberately small: crates convert their own errors into these variants at
/// the boundary so that callers (the app, the integration manager, the companion
/// server) never need to know which subsystem failed.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// A feature cannot run in this environment (no keyring, unsupported platform,
    /// disabled by build configuration). The payload names the missing capability.
    #[error("{0} is unavailable")]
    Unavailable(&'static str),

    /// The backend does not implement this command (e.g. a native player without a
    /// queue editor receiving [`crate::Command::QueueMove`]).
    #[error("command is not supported by this backend: {0}")]
    Unsupported(String),

    /// The playback engine (or its bridge) failed.
    #[error("player backend error: {0}")]
    Backend(String),

    /// A bridge call did not answer in time. The original app used 30 s for
    /// ProtectedAPI invokes; see the spec, §10.
    #[error("operation timed out after {0:?}")]
    Timeout(std::time::Duration),

    /// An integration failed to enable, disable or handle an event.
    #[error("integration error: {0}")]
    Integration(String),

    /// The caller passed something the contract rejects (out-of-range volume,
    /// negative seek position, empty identifier, …).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

impl CoreError {
    /// Convenience for integration implementations that only have a `Display` error.
    pub fn integration(err: impl fmt::Display) -> Self {
        CoreError::Integration(err.to_string())
    }

    /// Convenience for backend implementations that only have a `Display` error.
    pub fn backend(err: impl fmt::Display) -> Self {
        CoreError::Backend(err.to_string())
    }
}

impl From<std::io::Error> for CoreError {
    fn from(err: std::io::Error) -> Self {
        CoreError::Backend(err.to_string())
    }
}
