//! Log levels.
//!
//! `electron-log` has six names (`error`, `warn`, `info`, `verbose`, `debug`, `silly`). The
//! rewrite keeps the five that the original code actually used and folds the other two in:
//! `verbose` becomes [`Level::Debug`] and `silly` becomes [`Level::Trace`]. `Level::parse`
//! still accepts the old spellings so a log level read from the environment or a config file
//! produced for the Electron app keeps working.

use std::fmt;

/// How important a line is.
///
/// The ordering is "loudest first": `Error < Warn < Info < Debug < Trace`. A logger
/// configured with a maximum level writes every line at or above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Something failed.
    Error,
    /// Something looks wrong but the app continues.
    Warn,
    /// Normal lifecycle information; the default.
    Info,
    /// Detail useful when diagnosing a report.
    Debug,
    /// Everything, including per-frame noise.
    Trace,
}

impl Level {
    /// Every level, loudest first.
    pub const ALL: [Level; 5] =
        [Level::Error, Level::Warn, Level::Info, Level::Debug, Level::Trace];

    /// The lowercase name that appears in a formatted line, as `electron-log` spelled it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        }
    }

    /// Reads a level name, accepting the `electron-log` spellings and any case.
    ///
    /// `verbose` maps to [`Level::Debug`] and `silly` to [`Level::Trace`]; `off` is not a
    /// level and yields `None`.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "error" => Some(Level::Error),
            "warn" | "warning" => Some(Level::Warn),
            "info" => Some(Level::Info),
            "debug" | "verbose" => Some(Level::Debug),
            "trace" | "silly" => Some(Level::Trace),
            _ => None,
        }
    }

    /// The numeric rank, loudest first, so `allows` can be `const`.
    pub const fn rank(self) -> u8 {
        match self {
            Level::Error => 0,
            Level::Warn => 1,
            Level::Info => 2,
            Level::Debug => 3,
            Level::Trace => 4,
        }
    }

    /// `true` when a logger whose maximum level is `self` writes `other`.
    pub const fn allows(self, other: Level) -> bool {
        other.rank() <= self.rank()
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Level {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Level::parse(s).ok_or(())
    }
}

/// Which process a line came from.
///
/// The original asked Electron for `process.type`, which is `main` for the main process and
/// `renderer` for every renderer. The rewrite runs one binary, but keeps the field: the
/// webview (if the main screen turns out to be one), the player runtime and the UI can each
/// log under their own name, and every line stays greppable the way it used to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProcessType {
    /// The application's main process.
    #[default]
    Main,
    /// A renderer (webview page or native UI process).
    Renderer,
    /// Anything else, e.g. a helper thread pool with its own name.
    Other(&'static str),
}

impl ProcessType {
    /// The name that appears in a formatted line.
    pub const fn as_str(self) -> &'static str {
        match self {
            ProcessType::Main => "main",
            ProcessType::Renderer => "renderer",
            ProcessType::Other(name) => name,
        }
    }
}

impl fmt::Display for ProcessType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_order_from_loudest_and_filter_inclusive() {
        assert!(Level::Error < Level::Warn);
        assert!(Level::Info < Level::Debug);
        assert!(Level::Info.allows(Level::Error));
        assert!(Level::Info.allows(Level::Info));
        assert!(!Level::Info.allows(Level::Debug));
        assert!(Level::Trace.allows(Level::Trace));
        assert!(!Level::Error.allows(Level::Warn));
    }

    #[test]
    fn level_names_round_trip_and_accept_electron_log_spellings() {
        for level in Level::ALL {
            assert_eq!(Level::parse(level.as_str()), Some(level));
        }
        assert_eq!(Level::parse("VERBOSE"), Some(Level::Debug));
        assert_eq!(Level::parse("silly"), Some(Level::Trace));
        assert_eq!(Level::parse("warning"), Some(Level::Warn));
        assert_eq!(Level::parse("off"), None);
        assert_eq!("warn".parse::<Level>(), Ok(Level::Warn));
        assert!("nope".parse::<Level>().is_err());
    }

    #[test]
    fn process_type_names_match_electron() {
        assert_eq!(ProcessType::Main.as_str(), "main");
        assert_eq!(ProcessType::Renderer.as_str(), "renderer");
        assert_eq!(ProcessType::default(), ProcessType::Main);
        assert_eq!(ProcessType::Other("updater").to_string(), "updater");
    }
}
