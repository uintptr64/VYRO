//! How the updater is configured.
//!
//! The original read four **build-time defines** (`YTMD_UPDATE_FEED_OWNER`,
//! `YTMD_UPDATE_FEED_REPOSITORY`, `YTMD_DISABLE_UPDATES`, and the platform) and pointed Squirrel
//! at `https://update.electronjs.org/<owner>/<repo>/<platform>-<arch>/<version>`. That feed
//! serves **Electron/Squirrel releases** of the original app. The Rust rewrite has its own
//! binary and archive layout; installing a Squirrel release over it would replace the rewrite
//! with the Electron app, so the upstream Electron feed is refused outright.
//!
//! The built-in source is GitHub Releases of the **public** `uintptr64/Vyro` repository:
//!
//! * [`UpdateConfig::default`] has `feed: None` and `github: None`, so unit tests and
//!   unpackaged tools report [`DisabledReason::NoFeed`] (`updates not configured`).
//! * [`UpdateConfig::from_environment`] gives a packaged build the public GitHub Releases
//!   source automatically, with no token or authentication. An unpackaged one is disabled with
//!   [`DisabledReason::NotPackaged`].
//! * A custom signed feed can still be configured with `YTMD_UPDATE_FEED_URL` (a base URL this
//!   project controls) and `YTMD_UPDATE_PUBLIC_KEY` (the hex Ed25519 key that signs its
//!   manifests). A custom feed URL without a key is still "not configured": nothing could be
//!   verified. An optional Ed25519 key (`YTMD_UPDATE_PUBLIC_KEY`) also makes the GitHub source
//!   require a signed `update-manifest.json` release asset.
//! * The upstream Electron host is refused outright when constructing a [`FeedConfig`], so a
//!   stray env var cannot point a rewrite build at Squirrel releases. The original Electron URL
//!   derivation still exists on [`crate::BuildInfo`] for parity tests (F334) and for the
//!   changelog URL shape (F338), but no network code in this crate will talk to it.
//! * `YTMD_PACKAGED=1` marks a packaged build (a non-debug Windows build is automatic).
//! * `YTMD_DISABLE_UPDATES=1` disables updates, as before.
//! * Updates stay Windows-only (`win32`), as before: the original's `isDisabled()` refused
//!   every other platform, and there is no code-signing story for macOS or Linux in this build.

use std::path::PathBuf;
use std::time::Duration;

use crate::github::GitHubConfig;
use crate::{BuildInfo, DisabledReason};

/// Environment variable holding the feed's base URL. Unset by default.
pub const FEED_URL_ENV: &str = "YTMD_UPDATE_FEED_URL";
/// Environment variable holding the hex Ed25519 public key that signs the feed's manifests.
pub const PUBLIC_KEY_ENV: &str = "YTMD_UPDATE_PUBLIC_KEY";
/// Environment variable marking a packaged build (`1` or `true`).
pub const PACKAGED_ENV: &str = "YTMD_PACKAGED";
/// Environment variable that disables updates entirely (the original's `YTMD_DISABLE_UPDATES`).
pub const DISABLE_ENV: &str = "YTMD_DISABLE_UPDATES";

/// The upstream Electron feed host. A rewrite build refuses to use it.
pub const UPSTREAM_ELECTRON_HOST: &str = "update.electronjs.org";

/// Default timeout for one feed or download request.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default overall deadline for one check-and-download cycle. A request can time out
/// individually (see [`DEFAULT_TIMEOUT`]); this bounds the whole cycle so a stuck worker
/// cannot leave the UI in `Checking` forever.
pub const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(180);
/// Default cap on a downloaded archive.
pub const DEFAULT_MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// A feed this build trusts: where it lives, and the key that signs its manifests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedConfig {
    base_url: String,
    public_key: Option<Vec<u8>>,
}

impl FeedConfig {
    /// Configures a feed from its base URL and hex public key.
    ///
    /// The base URL has no trailing slash and must be `http(s)://`. The key must be 64 hex
    /// characters (a 32-byte Ed25519 public key); `None` leaves the feed unable to verify
    /// anything, which the caller should treat as not configured.
    pub fn new(
        base_url: impl Into<String>,
        public_key_hex: Option<&str>,
    ) -> Result<Self, FeedConfigError> {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            return Err(FeedConfigError::EmptyUrl);
        }
        let lower = base_url.to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            return Err(FeedConfigError::NotHttp);
        }
        if host_of(&lower) == UPSTREAM_ELECTRON_HOST {
            return Err(FeedConfigError::UpstreamElectronFeed);
        }
        let public_key = match public_key_hex {
            None => None,
            Some(hex_text) => {
                let trimmed = hex_text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    if !crate::manifest::is_public_key_hex(trimmed) {
                        return Err(FeedConfigError::BadPublicKey);
                    }
                    let bytes = hex::decode(trimmed).map_err(|_| FeedConfigError::BadPublicKey)?;
                    Some(bytes)
                }
            }
        };
        Ok(Self { base_url, public_key })
    }

    /// The base URL, without a trailing slash.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The Ed25519 public key, when one is configured.
    pub fn public_key(&self) -> Option<&[u8]> {
        self.public_key.as_deref()
    }

    /// Whether this feed has a usable signing key.
    pub fn is_trusted(&self) -> bool {
        self.public_key.as_ref().is_some_and(|key| key.len() == crate::manifest::PUBLIC_KEY_BYTES)
    }

    /// The platform feed URL the updater polls (F334's path shape, with our own host).
    pub fn feed_url(&self, platform: &str, arch: &str, version: &str) -> String {
        format!("{}/{platform}-{arch}/{version}", self.base_url)
    }

    /// The changelog URL (F338: the `win32` segment and the *previous* version, both quirks of
    /// the original that are kept because the changelog content depends on them).
    pub fn changelog_url(&self, previous_version: &str) -> String {
        format!("{}/win32/{previous_version}", self.base_url)
    }

    /// Resolves a manifest's download URL against the feed base.
    ///
    /// An absolute `http(s)` URL is used as-is; anything else is joined to the feed base.
    pub fn resolve_asset_url(&self, url: &str) -> String {
        if url.starts_with("https://") || url.starts_with("http://") {
            return url.to_owned();
        }
        format!("{}/{}", self.base_url, url.trim_start_matches('/'))
    }
}

/// Why a feed URL/key pair was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedConfigError {
    /// The base URL is empty.
    EmptyUrl,
    /// The base URL is not `http(s)`.
    NotHttp,
    /// The base URL points at the upstream Electron/Squirrel feed, which this build must never
    /// install from.
    UpstreamElectronFeed,
    /// The public key is not 64 hex characters.
    BadPublicKey,
    /// The GitHub repository owner or name is empty.
    EmptyRepository,
}

impl std::fmt::Display for FeedConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FeedConfigError::EmptyUrl => f.write_str("the update feed URL is empty"),
            FeedConfigError::NotHttp => f.write_str("the update feed URL is not http(s)"),
            FeedConfigError::UpstreamElectronFeed => {
                f.write_str("the upstream Electron/Squirrel feed cannot update this build")
            }
            FeedConfigError::BadPublicKey => {
                f.write_str("the update public key is not 64 hex characters")
            }
            FeedConfigError::EmptyRepository => {
                f.write_str("the GitHub repository owner/name is empty")
            }
        }
    }
}

impl std::error::Error for FeedConfigError {}

/// The host portion of a lowercased URL.
fn host_of(url: &str) -> &str {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.split('@').next_back().unwrap_or(host);
    host.split(':').next().unwrap_or(host)
}

/// Everything the updater needs, in one place.
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    /// The version currently running.
    pub current_version: String,
    /// Electron's platform spelling (`win32`, `darwin`, `linux`).
    pub platform: String,
    /// Electron's arch spelling (`x64`, `arm64`).
    pub arch: String,
    /// Whether this is a packaged build.
    pub packaged: bool,
    /// Whether updates are disabled in this build (`YTMD_DISABLE_UPDATES`).
    pub updates_disabled: bool,
    /// The signed feed, when one is configured. `None` by default: "updates not configured".
    pub feed: Option<FeedConfig>,
    /// The GitHub Releases source, when one is configured (the built-in default for a
    /// packaged Windows build). Mutually exclusive with [`Self::feed`].
    pub github: Option<GitHubConfig>,
    /// Where downloaded archives are staged before the restart.
    pub staging_root: PathBuf,
    /// Where a staged update is applied by [`crate::UpdateClient::install_staged_update`].
    /// `None` by default: applying an update needs an owner-chosen install directory.
    pub install_root: Option<PathBuf>,
    /// Timeout for one request (feed, download or changelog).
    pub timeout: Duration,
    /// Longest one archive download may take; an interrupted one is resumed.
    pub download_timeout: Duration,
    /// Overall deadline for one check-and-download cycle (stuck detection).
    pub check_timeout: Duration,
    /// Hard cap on a downloaded archive.
    pub max_archive_bytes: u64,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            platform: electron_platform(std::env::consts::OS).to_owned(),
            arch: electron_arch(std::env::consts::ARCH).to_owned(),
            packaged: false,
            updates_disabled: false,
            feed: None,
            github: None,
            staging_root: ytm_core::identity::cache_dir()
                .map(|dir| dir.join("updates"))
                .unwrap_or_else(|| std::env::temp_dir().join("vyro-updates")),
            install_root: None,
            timeout: DEFAULT_TIMEOUT,
            download_timeout: Duration::from_secs(30 * 60),
            check_timeout: DEFAULT_CHECK_TIMEOUT,
            max_archive_bytes: DEFAULT_MAX_ARCHIVE_BYTES,
        }
    }
}

impl UpdateConfig {
    /// Reads the documented environment variables.
    ///
    /// With nothing set this is identical to [`UpdateConfig::default`]: no feed, so
    /// [`UpdateConfig::disabled_reason`] is `Some(DisabledReason::NoFeed)` and the user-facing
    /// message is `updates not configured`.
    pub fn from_environment() -> Self {
        let packaged = env_flag(PACKAGED_ENV) || default_packaged_build();
        let mut config =
            Self { packaged, updates_disabled: env_flag(DISABLE_ENV), ..Self::default() };
        if let Ok(feed_url) = std::env::var(FEED_URL_ENV)
            && !feed_url.trim().is_empty()
        {
            let key = std::env::var(PUBLIC_KEY_ENV).ok();
            // A bad URL or key leaves the feed unset, so the updater reports "not configured"
            // instead of silently dropping the constraint the user configured.
            config.feed = FeedConfig::new(feed_url, key.as_deref()).ok();
        } else if packaged {
            // The packaged Windows build ships pointing at the public repository's GitHub
            // Releases: no token and no Authorization header are needed.
            let key = std::env::var(PUBLIC_KEY_ENV).ok();
            config.github = GitHubConfig::vyro().with_public_key_hex(key.as_deref()).ok();
        }
        config
    }

    /// Sets the GitHub Releases source (clearing any signed feed).
    pub fn with_github(mut self, github: GitHubConfig) -> Self {
        self.github = Some(github);
        self.feed = None;
        self
    }

    /// Whether the configured source is GitHub Releases.
    pub fn is_github(&self) -> bool {
        self.github.is_some()
    }

    /// Sets the feed and the staging directory in one step.
    pub fn with_feed(mut self, feed: FeedConfig) -> Self {
        self.feed = Some(feed);
        self.github = None;
        self
    }

    /// Sets the directory downloaded archives are staged in.
    pub fn with_staging_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.staging_root = root.into();
        self
    }

    /// Sets the install directory `install_staged_update`/`quit_and_install` applies to.
    pub fn with_install_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.install_root = Some(root.into());
        self
    }

    /// Sets the current version string.
    pub fn with_current_version(mut self, version: impl Into<String>) -> Self {
        self.current_version = version.into();
        self
    }

    /// Sets the platform (Electron spelling) and arch.
    pub fn with_platform(mut self, platform: impl Into<String>, arch: impl Into<String>) -> Self {
        self.platform = platform.into();
        self.arch = arch.into();
        self
    }

    /// Marks the build as packaged or not.
    pub fn with_packaged(mut self, packaged: bool) -> Self {
        self.packaged = packaged;
        self
    }

    /// Sets the timeout for every request, downloads included.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self.download_timeout = timeout;
        self
    }

    /// Sets the overall deadline for one check-and-download cycle.
    pub fn with_check_timeout(mut self, timeout: Duration) -> Self {
        self.check_timeout = timeout;
        self
    }

    /// The reason updates are disabled, or `None` when this build can check.
    ///
    /// The order matches the original's `isDisabled()`: no feed first, then unpackaged, then
    /// the build-time disable, then the platform. The first check is why a default build says
    /// "updates not configured" on every platform, before anything else is considered.
    pub fn disabled_reason(&self) -> Option<DisabledReason> {
        let feed_ok = self.feed.as_ref().is_some_and(FeedConfig::is_trusted)
            || self.github.as_ref().is_some_and(GitHubConfig::is_valid);
        if !feed_ok {
            return Some(DisabledReason::NoFeed);
        }
        if !self.packaged {
            return Some(DisabledReason::NotPackaged);
        }
        if self.updates_disabled {
            return Some(DisabledReason::BuildDisabled);
        }
        if self.platform != "win32" {
            return Some(DisabledReason::UnsupportedPlatform(unsupported_platform(&self.platform)));
        }
        None
    }

    /// The [`BuildInfo`] describing this configuration, for the UI and for parity checks.
    pub fn build_info(&self) -> BuildInfo {
        BuildInfo {
            version: self.current_version.clone(),
            // The configurable feed is not the Electron owner/repo pair, so the BuildInfo URL
            // helpers deliberately report "none" here: an upstream Electron feed URL must
            // never be derived for a rewrite build.
            feed_owner: None,
            feed_repository: None,
            packaged: self.packaged,
            updates_disabled: self.updates_disabled,
            platform: self.platform.clone(),
            arch: self.arch.clone(),
        }
    }

    /// The feed URL for `current_version`, or `None` when no feed is configured.
    pub fn feed_url(&self) -> Option<String> {
        self.feed
            .as_ref()
            .map(|feed| feed.feed_url(&self.platform, &self.arch, &self.current_version))
    }
}

/// A release build on Windows is a packaged build even when `YTMD_PACKAGED` is not set.
/// Debug builds and other platforms still require the environment variable, so tests and
/// development builds keep reporting `updates not configured`.
fn default_packaged_build() -> bool {
    cfg!(all(target_os = "windows", not(debug_assertions)))
}

/// Maps Rust's `std::env::consts::OS` to Electron's platform spelling used in feed paths.
pub fn electron_platform(os: &str) -> &'static str {
    match os {
        "windows" => "win32",
        "macos" => "darwin",
        "linux" => "linux",
        _ => "other",
    }
}

/// Maps Rust's `std::env::consts::ARCH` to Electron's arch spelling used in feed paths.
pub fn electron_arch(arch: &str) -> &'static str {
    match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "arm" => "armv7l",
        _ => "other",
    }
}

/// The platform name the original included in `UnsupportedPlatform`.
fn unsupported_platform(platform: &str) -> &'static str {
    match platform {
        "darwin" => "darwin",
        "linux" => "linux",
        _ => "other",
    }
}

/// Reads a boolean-ish environment flag (`1`, `true`, `yes`, `on`).
fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> String {
        "11".repeat(32)
    }

    #[test]
    fn the_default_config_has_no_feed_and_says_updates_not_configured() {
        let config = UpdateConfig::default();
        assert!(config.feed.is_none());
        assert_eq!(config.disabled_reason(), Some(DisabledReason::NoFeed));
        assert_eq!(config.disabled_reason().unwrap().to_string(), "updates not configured");
        assert_eq!(config.feed_url(), None);
        assert!(!config.build_info().can_update());
    }

    #[test]
    fn a_configured_feed_on_a_packaged_windows_build_can_update() {
        let feed = FeedConfig::new("https://updates.example.test/vyro", Some(&test_key())).unwrap();
        let config = UpdateConfig::default()
            .with_feed(feed)
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("2.1.0");
        assert_eq!(config.disabled_reason(), None);
        assert_eq!(
            config.feed_url().as_deref(),
            Some("https://updates.example.test/vyro/win32-x64/2.1.0")
        );
        let feed = config.feed.as_ref().unwrap();
        assert_eq!(feed.changelog_url("2.0.10"), "https://updates.example.test/vyro/win32/2.0.10");
        assert_eq!(
            feed.resolve_asset_url("vyro-2.2.0.zip"),
            "https://updates.example.test/vyro/vyro-2.2.0.zip"
        );
        assert_eq!(
            feed.resolve_asset_url("https://cdn.example.test/a.zip"),
            "https://cdn.example.test/a.zip"
        );
    }

    #[test]
    fn the_upstream_electron_feed_is_refused() {
        assert_eq!(
            FeedConfig::new("https://update.electronjs.org/example/example", Some(&test_key())),
            Err(FeedConfigError::UpstreamElectronFeed)
        );
        // Even with a userinfo or a port, the host is what matters.
        assert_eq!(
            FeedConfig::new("https://user@update.electronjs.org:443/x", Some(&test_key())),
            Err(FeedConfigError::UpstreamElectronFeed)
        );
        assert!(FeedConfig::new("http://updates.example.test", None).is_ok());
    }

    #[test]
    fn a_feed_without_a_key_is_not_trusted() {
        let feed = FeedConfig::new("https://updates.example.test", None).unwrap();
        assert!(!feed.is_trusted());
        let config = UpdateConfig::default()
            .with_feed(feed)
            .with_packaged(true)
            .with_platform("win32", "x64");
        assert_eq!(config.disabled_reason(), Some(DisabledReason::NoFeed));
    }

    #[test]
    fn a_malformed_key_or_url_is_refused() {
        assert_eq!(FeedConfig::new("", None), Err(FeedConfigError::EmptyUrl));
        assert_eq!(FeedConfig::new("ftp://x.test", None), Err(FeedConfigError::NotHttp));
        assert_eq!(
            FeedConfig::new("https://updates.example.test", Some("abcd")),
            Err(FeedConfigError::BadPublicKey)
        );
        assert_eq!(
            FeedConfig::new("https://updates.example.test", Some(&"zz".repeat(32))),
            Err(FeedConfigError::BadPublicKey)
        );
    }

    #[test]
    fn the_disable_order_matches_the_original() {
        let feed = FeedConfig::new("https://updates.example.test", Some(&test_key())).unwrap();
        let base = UpdateConfig::default()
            .with_feed(feed)
            .with_packaged(true)
            .with_platform("win32", "x64");

        let mut unpackaged = base.clone();
        unpackaged.packaged = false;
        assert_eq!(unpackaged.disabled_reason(), Some(DisabledReason::NotPackaged));

        let mut disabled = base.clone();
        disabled.updates_disabled = true;
        assert_eq!(disabled.disabled_reason(), Some(DisabledReason::BuildDisabled));

        let linux = base.clone().with_platform("linux", "x64");
        assert_eq!(linux.disabled_reason(), Some(DisabledReason::UnsupportedPlatform("linux")));
        let mac = base.clone().with_platform("darwin", "arm64");
        assert_eq!(mac.disabled_reason(), Some(DisabledReason::UnsupportedPlatform("darwin")));

        // A missing feed wins over every later reason.
        let mut no_feed = unpackaged.clone();
        no_feed.feed = None;
        assert_eq!(no_feed.disabled_reason(), Some(DisabledReason::NoFeed));
    }

    #[test]
    fn platform_and_arch_names_match_electrons_spelling() {
        assert_eq!(electron_platform("windows"), "win32");
        assert_eq!(electron_platform("macos"), "darwin");
        assert_eq!(electron_platform("linux"), "linux");
        assert_eq!(electron_arch("x86_64"), "x64");
        assert_eq!(electron_arch("aarch64"), "arm64");
    }

    #[test]
    fn build_info_never_exposes_an_upstream_feed_url() {
        let feed = FeedConfig::new("https://updates.example.test", Some(&test_key())).unwrap();
        let config = UpdateConfig::default().with_feed(feed).with_packaged(true);
        let build = config.build_info();
        assert_eq!(build.feed_url(), None);
        assert_eq!(build.feed_url_base(), None);
        assert_eq!(build.changelog_url("2.0.10"), None);
    }

    #[test]
    fn a_packaged_build_can_use_the_built_in_public_github_source() {
        let config = UpdateConfig::default()
            .with_github(GitHubConfig::vyro())
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("0.7.2");
        assert_eq!(config.disabled_reason(), None);
        assert!(config.is_github());
        assert_eq!(
            config.github.as_ref().unwrap().releases_url(),
            "https://api.github.com/repos/uintptr64/Vyro/releases?per_page=30"
        );
    }

    #[test]
    fn an_unpackaged_build_with_github_source_reports_not_packaged() {
        let config = UpdateConfig::default()
            .with_github(GitHubConfig::vyro())
            .with_packaged(false)
            .with_platform("win32", "x64");
        assert_eq!(config.disabled_reason(), Some(DisabledReason::NotPackaged));
    }

    #[test]
    fn a_github_source_with_a_bad_public_key_is_not_configured() {
        let config = UpdateConfig::default()
            .with_github(GitHubConfig::vyro())
            .with_packaged(true)
            .with_platform("win32", "x64");
        assert!(config.disabled_reason().is_none());
        let bad = GitHubConfig::vyro().with_public_key_hex(Some("zz"));
        assert!(bad.is_err());
    }
    #[test]
    fn the_workspace_version_is_bumped_past_0_7_0() {
        assert_eq!(env!("CARGO_PKG_VERSION"), "0.8.5");
        let current = crate::Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
        let previous = crate::Version::parse("0.7.1").unwrap();
        assert!(current.is_newer_than(&previous));
    }
}
