//! Build-time version and source metadata for the About tab and diagnostics.
//!
//! [`BuildInfo::current`] is filled in by `build.rs`: the Cargo version, the git commit
//! and branch (or the `YTMD_GIT_COMMIT_HASH` / `YTMD_GIT_BRANCH` overrides), the UTC
//! build date (from `YTMD_BUILD_DATE`, `SOURCE_DATE_EPOCH`, or the commit timestamp —
//! never the wall clock, so rebuilds are reproducible), and the Rust target triple.
//! A source archive without `.git` still builds; the missing fields are `"unknown"`
//! unless the environment supplies them.

/// The build identity of the running binary.
///
/// Every field is a `&'static str`: the values are compiled in, so reading them never
/// allocates or reads the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildInfo {
    /// Cargo package version, e.g. `0.1.0`.
    pub version: &'static str,
    /// Full source commit hash, or `"unknown"` when unavailable and not overridden.
    pub commit: &'static str,
    /// Source branch name, or `"unknown"` when unavailable and not overridden.
    pub branch: &'static str,
    /// RFC 3339 UTC build date from `SOURCE_DATE_EPOCH`/commit, or `"unknown"`.
    pub build_date: &'static str,
    /// Rust target triple, e.g. `x86_64-unknown-linux-gnu`.
    pub target: &'static str,
}

impl BuildInfo {
    /// The build identity compiled into this binary.
    pub const fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION"),
            commit: env!("YTMD_BUILD_COMMIT"),
            branch: env!("YTMD_BUILD_BRANCH"),
            build_date: env!("YTMD_BUILD_DATE"),
            target: env!("YTMD_BUILD_TARGET"),
        }
    }

    /// The commit truncated to the original About tab's seven characters.
    ///
    /// `"unknown"` (and shorter values) are returned unchanged.
    pub fn short_commit(&self) -> &str {
        if self.commit == "unknown" {
            return self.commit;
        }
        match self.commit.char_indices().nth(7) {
            Some((index, _)) => &self.commit[..index],
            None => self.commit,
        }
    }

    /// Whether a real commit hash was compiled in (not `"unknown"`).
    pub fn has_commit(&self) -> bool {
        !self.commit.is_empty() && self.commit != "unknown"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_format::{format_epoch_utc, sanitize};

    #[test]
    fn current_build_info_is_filled_in_at_compile_time() {
        let info = BuildInfo::current();
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.commit, env!("YTMD_BUILD_COMMIT"));
        assert_eq!(info.branch, env!("YTMD_BUILD_BRANCH"));
        assert_eq!(info.build_date, env!("YTMD_BUILD_DATE"));
        assert_eq!(info.target, env!("YTMD_BUILD_TARGET"));
        assert!(!info.version.is_empty());
        assert!(!info.commit.is_empty());
        assert!(!info.branch.is_empty());
        assert!(!info.build_date.is_empty());
        assert!(info.target.contains(std::env::consts::ARCH) || info.target == "unknown");
        assert!(
            info.build_date == "unknown"
                || (info.build_date.len() == 20
                    && info.build_date.ends_with('Z')
                    && info.build_date.as_bytes()[4] == b'-'
                    && info.build_date.as_bytes()[10] == b'T'),
            "build date must be RFC 3339 UTC or unknown: {}",
            info.build_date
        );
        // The overrides that make an archive build reproducible win over git.
        if let Ok(commit) = std::env::var("YTMD_GIT_COMMIT_HASH")
            && let Some(commit) = sanitize(&commit)
        {
            assert_eq!(info.commit, commit);
        }
        if let Ok(branch) = std::env::var("YTMD_GIT_BRANCH")
            && let Some(branch) = sanitize(&branch)
        {
            assert_eq!(info.branch, branch);
        }
        if let Ok(epoch) = std::env::var("SOURCE_DATE_EPOCH")
            && let Some(epoch) = sanitize(&epoch)
            && let Ok(epoch) = epoch.parse::<u64>()
            && std::env::var("YTMD_BUILD_DATE").ok().is_none()
        {
            assert_eq!(info.build_date, format_epoch_utc(epoch));
        }
    }

    #[test]
    fn short_commit_matches_the_about_tabs_seven_characters() {
        let full = BuildInfo {
            version: "2.1.0",
            commit: "0123456789abcdef0123456789abcdef01234567",
            branch: "main",
            build_date: "2026-01-02T03:04:05Z",
            target: "x86_64-unknown-linux-gnu",
        };
        assert_eq!(full.short_commit(), "0123456");
        assert!(full.has_commit());
        let unknown = BuildInfo { commit: "unknown", ..full };
        assert_eq!(unknown.short_commit(), "unknown");
        assert!(!unknown.has_commit());
        let short = BuildInfo { commit: "abc", ..full };
        assert_eq!(short.short_commit(), "abc");
        assert!(short.has_commit());
    }
}
