//! Build identity shown in the About tab (F368) and the crash screen.
//!
//! The source values come from the shared compile-time build identity in
//! `ytm-core::BuildInfo` (git commit/branch overrides or git at build time, never
//! invented); the product version remains the store's app version.

/// Real build values for the running binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    /// Product version shown in the About tab and changelog.
    pub version: String,
    /// Git branch the binary was built from, when known.
    pub branch: Option<String>,
    /// Git commit the binary was built from (first 7 characters), when known.
    pub commit: Option<String>,
    /// Platform name (`linux`, `windows`, `macos`).
    pub platform: String,
    /// UI renderer description.
    pub renderer: String,
}

/// Reads the build identity for this binary from `ytm-core`'s compile-time values.
pub fn current() -> BuildInfo {
    let info = ytm_core::BuildInfo::current();
    BuildInfo {
        version: ytm_store::DEFAULT_APP_VERSION.to_string(),
        branch: (info.branch != "unknown").then(|| info.branch.to_string()),
        commit: (info.commit != "unknown").then(|| info.short_commit().to_string()),
        platform: std::env::consts::OS.to_string(),
        renderer: "Native".to_string(),
    }
}

/// Formats a commit hash the way the original About tab did (7 characters).
pub fn short_commit(commit: &str) -> String {
    commit.trim().chars().take(7).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_commit_truncates_to_seven_characters() {
        assert_eq!(short_commit("0123456789abcdef"), "0123456");
        assert_eq!(short_commit("  abcdef  "), "abcdef");
        assert_eq!(short_commit(""), "");
    }

    #[test]
    fn current_uses_the_product_version_and_real_platform() {
        let info = current();
        assert_eq!(info.version, ytm_store::DEFAULT_APP_VERSION);
        assert_eq!(info.platform, std::env::consts::OS);
        assert_eq!(info.renderer, "Native");
    }
}
