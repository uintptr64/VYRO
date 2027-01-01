//! `ytm-update` — the auto updater (spec §23, F333–F338).
//!
//! The original delegated everything to Electron's `autoUpdater`, which talked to
//! `https://update.electronjs.org/<owner>/<repo>/<platform>-<arch>/<version>` and handed the
//! result to Squirrel on Windows. That feed publishes **Electron/Squirrel releases of the
//! original app**, so a rewrite build must never install from it: doing so would replace this
//! binary with the app it is replacing.
//!
//! This crate therefore keeps the original's user-visible contract and replaces the plumbing:
//!
//! * **The same states** — `Checking`, `Available`, `NotAvailable`, `Downloaded`, `Error`, plus
//!   the same `isDisabled()` rules in the same order: no feed, unpackaged, `YTMD_DISABLE_UPDATES`,
//!   or a platform other than Windows (F333). The flags the UI mirrors (`autoUpdaterDisabled`,
//!   `autoUpdaterChecking`, …) are [`AutoUpdaterFlags`] (F335).
//! * **The same URLs, from our own feed** — `GET <base>/<platform>-<arch>/<version>` and the
//!   F338 changelog quirk `<base>/win32/<previous_version>` (F334, F338). A custom signed feed
//!   is configured with [`config::FeedConfig`]; packaged Windows builds otherwise use GitHub
//!   Releases of the public `uintptr64/VYRO` repository without authentication. A build with
//!   no source says **`updates not configured`** instead of silently checking Electron's.
//! * **Verification Squirrel used to do** — an update is only accepted when it is for this
//!   product, signed with the configured Ed25519 key (when a key is configured), newer than
//!   the running version, and its archive matches the signed/manifest or GitHub SHA-256 and
//!   size (see [`manifest`]).
//! * **A safe stage instead of a silent install** — the archive is extracted through
//!   [`archive`], which rejects path traversal, symlinks and bombs, into a staging directory
//!   with a `pending.json` marker. [`client::UpdateClient::quit_and_install_target`] is what the
//!   apply path installs from (F337); the app downloads and stages in the background and
//!   [`apply`]s on the next quit, or at once on "Restart now".
//!
//! # Enabling it
//!
//! Packaged Windows builds use the public GitHub Releases source out of the box. A custom
//! signed feed can still be configured:
//!
//! ```sh
//! YTMD_UPDATE_FEED_URL=https://updates.example.test/vyro \
//! YTMD_UPDATE_PUBLIC_KEY=<64 hex chars> \
//! YTMD_PACKAGED=1 \
//!     vyro
//! ```
//!
//! Without a packaged mark or a configured feed, [`config::UpdateConfig::from_environment`]
//! has no source, [`Updater::disabled_reason`] is [`DisabledReason::NoFeed`], and
//! [`client::UpdateClient::check_for_updates`] returns `false` without a network request.
//!
//! # Example
//!
//! ```
//! use ytm_update::{UpdateState, Updater};
//!
//! let updater = Updater::new();
//! assert_eq!(updater.disabled_reason().map(|reason| reason.to_string()).as_deref(), Some("updates not configured"));
//! assert_eq!(updater.state(), UpdateState::Idle);
//! assert!(updater.flags().disabled);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

pub mod apply;
pub mod archive;
pub mod client;
pub mod config;
pub mod github;
pub mod manifest;
pub mod version;

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

pub use archive::{ArchiveError, ArchiveLimits, extract_zip, list_zip, safe_relative_path};
pub use client::{
    CHANGELOG_FAILURE_NOTES, Changelog, CheckOutcome, InstalledUpdate, MAX_CHANGELOG_NOTES_BYTES,
    Progress, StagedUpdate, StartupGate, UpdateClient, UpdateError,
};
pub use config::{
    DEFAULT_CHECK_TIMEOUT, DEFAULT_MAX_ARCHIVE_BYTES, DEFAULT_TIMEOUT, DISABLE_ENV, FEED_URL_ENV,
    FeedConfig, FeedConfigError, PACKAGED_ENV, PUBLIC_KEY_ENV, UpdateConfig,
};
pub use github::{
    GITHUB_API_BASE, GITHUB_MANIFEST_ASSET, GITHUB_OWNER, GITHUB_REPOSITORY, GITHUB_SUMS_ASSET,
    GITHUB_TOKEN_SECRET_KEY, GitHubConfig,
};
pub use manifest::{ManifestIssue, PRODUCT, UpdateManifest};
pub use version::{Version, VersionError};

/// Base URL of the original Electron update feed.
///
/// Kept for parity with F334 (and because the changelog URL shape is derived from it), but a
/// rewrite build refuses to download from it: see [`FeedConfig`] and
/// [`FeedConfigError::UpstreamElectronFeed`].
pub const FEED_BASE: &str = "https://update.electronjs.org";

/// Where the updater is in its cycle, as the original's `AutoUpdaterState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateState {
    /// No check has run yet.
    #[default]
    Idle,
    /// A check is in flight.
    Checking,
    /// An update is available but not downloaded.
    Available,
    /// No update for this version.
    NotAvailable,
    /// An update is downloaded and waiting for a restart.
    Downloaded,
    /// The last check or download failed.
    Error,
}

impl UpdateState {
    /// The name the original used in logs and events.
    pub const fn as_str(self) -> &'static str {
        match self {
            UpdateState::Idle => "idle",
            UpdateState::Checking => "checking",
            UpdateState::Available => "available",
            UpdateState::NotAvailable => "not-available",
            UpdateState::Downloaded => "downloaded",
            UpdateState::Error => "error",
        }
    }

    /// `true` when the settings "About" tab should offer a restart instead of a check.
    pub const fn needs_restart(self) -> bool {
        matches!(self, UpdateState::Downloaded)
    }

    /// `true` while a check or a download is in progress.
    pub const fn is_busy(self) -> bool {
        matches!(self, UpdateState::Checking)
    }
}

impl fmt::Display for UpdateState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The five `memoryStore.autoUpdater*` flags the UI reads (F335), plus `disabled`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutoUpdaterFlags {
    /// `autoUpdaterDisabled`: updates cannot run in this build.
    pub disabled: bool,
    /// `autoUpdaterChecking`: a check is in flight.
    pub checking: bool,
    /// `autoUpdaterNotAvailable`: the feed had nothing newer.
    pub not_available: bool,
    /// `autoUpdaterAvailable`: something newer was found.
    pub available: bool,
    /// `autoUpdaterDownloaded`: an update is staged and waiting for a restart.
    pub downloaded: bool,
    /// `autoUpdaterErrored`: the last attempt failed.
    pub errored: bool,
}

impl AutoUpdaterFlags {
    /// The flags for one state, mirroring the original's `reconcileMemoryStoreState()`.
    ///
    /// Exactly one state flag is true (or none, for `Idle`); `disabled` is independent and
    /// true only when updates cannot run at all.
    pub fn for_state(state: UpdateState, enabled: bool) -> Self {
        Self {
            disabled: !enabled,
            checking: enabled && state == UpdateState::Checking,
            not_available: enabled && state == UpdateState::NotAvailable,
            available: enabled && state == UpdateState::Available,
            downloaded: enabled && state == UpdateState::Downloaded,
            errored: enabled && state == UpdateState::Error,
        }
    }

    /// How many state flags are set (0 or 1).
    pub fn active_count(self) -> usize {
        [self.checking, self.not_available, self.available, self.downloaded, self.errored]
            .iter()
            .filter(|flag| **flag)
            .count()
    }
}

/// Why the updater refuses to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisabledReason {
    /// No update feed is configured, or the configured one has no signing key. The user-facing
    /// message is `updates not configured`, because the Rust build ships without a feed.
    NoFeed,
    /// The build is not packaged (development builds).
    NotPackaged,
    /// Updates are disabled in this build (`YTMD_DISABLE_UPDATES`).
    BuildDisabled,
    /// The platform does not support it (everything except Windows).
    UnsupportedPlatform(&'static str),
}

impl fmt::Display for DisabledReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DisabledReason::NoFeed => f.write_str("updates not configured"),
            DisabledReason::NotPackaged => f.write_str("not a packaged build"),
            DisabledReason::BuildDisabled => f.write_str("updates disabled in this build"),
            DisabledReason::UnsupportedPlatform(platform) => {
                write!(f, "unsupported platform: {platform}")
            }
        }
    }
}

/// Everything the updater needs to know about the build it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    /// Current application version.
    pub version: String,
    /// Feed owner (GitHub org/user), `None` when the build had none.
    pub feed_owner: Option<String>,
    /// Feed repository, `None` when the build had none.
    pub feed_repository: Option<String>,
    /// Whether the binary is a packaged release.
    pub packaged: bool,
    /// Whether the build disabled updates.
    pub updates_disabled: bool,
    /// Platform name as Electron spelled it (`win32`, `darwin`, `linux`) — it appears in the
    /// feed URL, so it must not be normalised away.
    pub platform: String,
    /// Architecture as Electron spelled it (`x64`, `arm64`).
    pub arch: String,
}

impl BuildInfo {
    /// Why updates are disabled, or `None` when they can run.
    ///
    /// The order of the checks matches the original's `isDisabled()`.
    pub fn disabled_reason(&self) -> Option<DisabledReason> {
        if self.feed_owner.as_deref().unwrap_or("").is_empty()
            || self.feed_repository.as_deref().unwrap_or("").is_empty()
        {
            return Some(DisabledReason::NoFeed);
        }
        if !self.packaged {
            return Some(DisabledReason::NotPackaged);
        }
        if self.updates_disabled {
            return Some(DisabledReason::BuildDisabled);
        }
        if self.platform != "win32" {
            return Some(DisabledReason::UnsupportedPlatform(if self.platform == "darwin" {
                "darwin"
            } else if self.platform == "linux" {
                "linux"
            } else {
                "other"
            }));
        }
        None
    }

    /// `true` when the updater may check.
    pub fn can_update(&self) -> bool {
        self.disabled_reason().is_none()
    }

    /// `https://update.electronjs.org/<owner>/<repo>`, used by the changelog window.
    ///
    /// The rewrite's own feed is [`FeedConfig`]; this helper exists for parity (F334) and is
    /// never used to fetch an update in a rewrite build.
    pub fn feed_url_base(&self) -> Option<String> {
        let owner = self.feed_owner.as_deref().filter(|s| !s.is_empty())?;
        let repository = self.feed_repository.as_deref().filter(|s| !s.is_empty())?;
        Some(format!("{FEED_BASE}/{owner}/{repository}"))
    }

    /// The platform-specific feed URL the original polled.
    pub fn feed_url(&self) -> Option<String> {
        Some(format!("{}/{}-{}", self.feed_url_base()?, self.platform, self.arch))
    }

    /// The URL the original's changelog window fetched release notes from.
    ///
    /// The original used the `win32` segment regardless of the running platform and the
    /// *previous* version from `metadata.appVersion`; both quirks are reproduced because the
    /// changelog content depends on them (F338).
    pub fn changelog_url(&self, previous_version: &str) -> Option<String> {
        Some(format!("{}/win32/{previous_version}", self.feed_url_base()?))
    }
}

/// The updater's state machine: no I/O, so it is fully testable.
#[derive(Debug, Default)]
pub struct Updater {
    state: Mutex<UpdateState>,
    build: Mutex<Option<BuildInfo>>,
    disabled: Mutex<Option<DisabledReason>>,
    configured: AtomicBool,
}

impl Updater {
    /// Creates an idle updater with no build information yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the build description (once, at startup).
    pub fn configure(&self, build: BuildInfo) {
        let disabled = build.disabled_reason();
        *self.build.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(build);
        *self.disabled.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = disabled;
        self.configured.store(true, Ordering::SeqCst);
        *self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = UpdateState::Idle;
    }

    /// Records a [`config::UpdateConfig`], which is what the binary uses.
    ///
    /// Differs from [`Updater::configure`] only in where the disabled reason comes from: the
    /// configurable feed replaces the Electron owner/repository pair, so a feed with no base
    /// URL or no signing key means [`DisabledReason::NoFeed`].
    pub fn configure_config(&self, config: &config::UpdateConfig) {
        let disabled = config.disabled_reason();
        *self.build.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(config.build_info());
        *self.disabled.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = disabled;
        self.configured.store(true, Ordering::SeqCst);
        *self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = UpdateState::Idle;
    }

    /// The current state.
    pub fn state(&self) -> UpdateState {
        *self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The build description, once configured.
    pub fn build_info(&self) -> Option<BuildInfo> {
        self.build.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// Why updates are disabled; `None` when they can run.
    ///
    /// An updater that was never configured reports [`DisabledReason::NoFeed`], because a build
    /// with no feed is exactly the default state of this application.
    pub fn disabled_reason(&self) -> Option<DisabledReason> {
        if !self.configured.load(Ordering::SeqCst) {
            return Some(DisabledReason::NoFeed);
        }
        self.disabled.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// Moves the state machine forward, rejecting transitions the original never made.
    ///
    /// Returns whether the transition was accepted.
    pub fn transition(&self, next: UpdateState) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let allowed = match (*state, next) {
            (_, UpdateState::Idle) => true,
            (UpdateState::Available, UpdateState::Downloaded) => true,
            (UpdateState::Idle, UpdateState::Downloaded) => false,
            (from, to) => from != to,
        };
        if allowed {
            *state = next;
        }
        allowed
    }

    /// Whether updates are available for this build.
    pub fn is_enabled(&self) -> bool {
        self.configured.load(Ordering::SeqCst) && self.disabled_reason().is_none()
    }

    /// The five `memoryStore` flags plus `disabled`, for the current state (F335).
    pub fn flags(&self) -> AutoUpdaterFlags {
        AutoUpdaterFlags::for_state(self.state(), self.is_enabled())
    }

    /// Whether the "Check for updates" button should be disabled.
    pub fn button_disabled(&self) -> bool {
        !self.is_enabled() || self.state().is_busy() || self.state().needs_restart()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows_build() -> BuildInfo {
        BuildInfo {
            version: "2.1.0".into(),
            feed_owner: Some("example".into()),
            feed_repository: Some("example".into()),
            packaged: true,
            updates_disabled: false,
            platform: "win32".into(),
            arch: "x64".into(),
        }
    }

    #[test]
    fn windows_packaged_build_can_update() {
        let build = windows_build();
        assert!(build.can_update());
        assert_eq!(
            build.feed_url().as_deref(),
            Some("https://update.electronjs.org/example/example/win32-x64")
        );
        assert_eq!(
            build.feed_url_base().as_deref(),
            Some("https://update.electronjs.org/example/example")
        );
        assert_eq!(
            build.changelog_url("2.0.10").as_deref(),
            Some("https://update.electronjs.org/example/example/win32/2.0.10")
        );
    }

    #[test]
    fn disable_reasons_match_the_original_order() {
        let mut build = windows_build();
        build.feed_owner = None;
        assert_eq!(build.disabled_reason(), Some(DisabledReason::NoFeed));
        assert_eq!(build.disabled_reason().unwrap().to_string(), "updates not configured");

        let mut build = windows_build();
        build.feed_repository = Some(String::new());
        assert_eq!(build.disabled_reason(), Some(DisabledReason::NoFeed));

        let mut build = windows_build();
        build.packaged = false;
        assert_eq!(build.disabled_reason(), Some(DisabledReason::NotPackaged));

        let mut build = windows_build();
        build.updates_disabled = true;
        assert_eq!(build.disabled_reason(), Some(DisabledReason::BuildDisabled));

        let mut build = windows_build();
        build.platform = "linux".into();
        assert_eq!(build.disabled_reason(), Some(DisabledReason::UnsupportedPlatform("linux")));
        build.platform = "darwin".into();
        assert_eq!(build.disabled_reason(), Some(DisabledReason::UnsupportedPlatform("darwin")));
        assert!(!build.can_update());
    }

    #[test]
    fn a_build_without_a_feed_has_no_urls() {
        let mut build = windows_build();
        build.feed_owner = None;
        assert_eq!(build.feed_url(), None);
        assert_eq!(build.feed_url_base(), None);
        assert_eq!(build.changelog_url("2.0.10"), None);
    }

    #[test]
    fn state_machine_accepts_the_real_transitions() {
        let updater = Updater::new();
        updater.configure(windows_build());
        assert_eq!(updater.state(), UpdateState::Idle);
        assert!(updater.transition(UpdateState::Checking));
        assert!(updater.button_disabled());
        assert!(updater.transition(UpdateState::Available));
        assert!(!updater.state().needs_restart());
        assert!(updater.transition(UpdateState::Downloaded));
        assert!(updater.state().needs_restart());
        assert!(updater.button_disabled());
        assert!(updater.transition(UpdateState::Idle));
        assert!(!updater.button_disabled());
    }

    #[test]
    fn state_machine_rejects_downloading_without_an_available_update() {
        let updater = Updater::new();
        updater.configure(windows_build());
        assert!(!updater.transition(UpdateState::Downloaded));
        assert_eq!(updater.state(), UpdateState::Idle);
    }

    #[test]
    fn a_disabled_build_never_enables_update_ui() {
        let updater = Updater::new();
        assert!(!updater.is_enabled());
        assert!(updater.button_disabled());
        let mut build = windows_build();
        build.platform = "linux".into();
        updater.configure(build);
        assert!(!updater.is_enabled());
        assert!(updater.button_disabled());
    }

    #[test]
    fn an_unconfigured_updater_reports_updates_not_configured() {
        let updater = Updater::new();
        assert_eq!(updater.disabled_reason(), Some(DisabledReason::NoFeed));
        assert_eq!(updater.disabled_reason().unwrap().to_string(), "updates not configured");
        assert_eq!(updater.state(), UpdateState::Idle);
        assert!(updater.flags().disabled);
        assert_eq!(updater.flags().active_count(), 0);
    }

    #[test]
    fn the_configurable_feed_reports_updates_not_configured_by_default() {
        let updater = Updater::new();
        let config = config::UpdateConfig::default();
        updater.configure_config(&config);
        assert_eq!(updater.disabled_reason(), Some(DisabledReason::NoFeed));
        assert_eq!(updater.state(), UpdateState::Idle);
        assert!(!updater.is_enabled());
    }

    #[test]
    fn f335_flags_mirror_exactly_one_state() {
        let updater = Updater::new();
        updater.configure(windows_build());
        for state in [
            UpdateState::Idle,
            UpdateState::Checking,
            UpdateState::Available,
            UpdateState::NotAvailable,
            UpdateState::Downloaded,
            UpdateState::Error,
        ] {
            updater.transition(state);
            let flags = updater.flags();
            assert!(!flags.disabled);
            let expected = match state {
                UpdateState::Idle => 0,
                _ => 1,
            };
            assert_eq!(flags.active_count(), expected, "state {state:?}");
            assert_eq!(flags.checking, state == UpdateState::Checking);
            assert_eq!(flags.available, state == UpdateState::Available);
            assert_eq!(flags.not_available, state == UpdateState::NotAvailable);
            assert_eq!(flags.downloaded, state == UpdateState::Downloaded);
            assert_eq!(flags.errored, state == UpdateState::Error);
        }
    }

    #[test]
    fn f335_a_disabled_build_has_only_the_disabled_flag() {
        let updater = Updater::new();
        updater.configure(config::UpdateConfig::default().build_info());
        let flags = updater.flags();
        assert!(flags.disabled);
        assert_eq!(flags.active_count(), 0);
        assert_eq!(AutoUpdaterFlags::for_state(UpdateState::Available, false).active_count(), 0);
    }

    #[test]
    fn state_names_match_the_original_events() {
        assert_eq!(UpdateState::Checking.as_str(), "checking");
        assert_eq!(UpdateState::NotAvailable.as_str(), "not-available");
        assert_eq!(UpdateState::Downloaded.to_string(), "downloaded");
        assert_eq!(UpdateState::default(), UpdateState::Idle);
    }
}
