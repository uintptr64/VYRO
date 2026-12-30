//! Errors from the settings store.

use std::path::PathBuf;

/// Everything that can go wrong reading or writing settings.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// No per-user configuration directory could be determined.
    #[error("could not determine the per-user configuration directory")]
    NoConfigDir,

    /// An I/O error, with the path that produced it.
    #[error("{path}: {source}")]
    Io {
        /// The file or directory involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },

    /// The settings file is not valid JSON.
    ///
    /// The store keeps the unreadable file as a backup and starts from defaults, so
    /// this is reported rather than fatal.
    #[error("{path} is not valid JSON: {message}")]
    Corrupt {
        /// The file that could not be parsed.
        path: PathBuf,
        /// Parser message.
        message: String,
    },

    /// The document parsed but its top level is not a JSON object.
    #[error("{path} does not contain a JSON object")]
    NotAnObject {
        /// The file that had the wrong shape.
        path: PathBuf,
    },

    /// A key that is not part of the schema.
    ///
    /// Unknown keys found *in the file* are preserved; this error is only for
    /// programmatic writes, where a typo must not silently create a new key.
    #[error("unknown settings key '{key}'")]
    UnknownKey {
        /// The rejected key.
        key: String,
    },

    /// A value that does not fit the key's type or range.
    #[error("invalid value for '{key}': {message}")]
    InvalidValue {
        /// The key being written.
        key: String,
        /// Why the value was rejected.
        message: String,
    },

    /// Secrets could not be read or written.
    #[error("secret storage error: {0}")]
    Secret(String),
}

impl StoreError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        StoreError::Io { path: path.into(), source }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_messages_name_the_path_and_key() {
        let error = StoreError::io("/tmp/x/config.json", std::io::Error::other("boom"));
        assert!(error.to_string().contains("/tmp/x/config.json"), "{error}");
        assert!(error.to_string().contains("boom"), "{error}");

        let error = StoreError::UnknownKey { key: "nope.key".into() };
        assert_eq!(error.to_string(), "unknown settings key 'nope.key'");

        let error = StoreError::InvalidValue {
            key: "appearance.zoom".into(),
            message: "expected a number in 30..=300".into(),
        };
        assert!(error.to_string().contains("appearance.zoom"), "{error}");
    }
}
