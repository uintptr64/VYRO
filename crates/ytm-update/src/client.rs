//! The network and staging side of the updater: check, download, verify, stage, changelog.
//!
//! The original's five-state machine lived around Electron's `autoUpdater`: the library did the
//! HTTP, Squirrel did the install, and this app mirrored events into `memoryStore.autoUpdater*`
//! booleans. The rewrite has no Squirrel and no Electron feed, so the whole cycle is here, and
//! every step that Squirrel used to protect is now explicit:
//!
//! 1. [`UpdateClient::check`] — a signed feed `GET <feed>/<platform>-<arch>/<version>`, or the
//!    public `uintptr64/Vyro` GitHub Releases API without authentication; `204`/no newer
//!    release is "up to date", and an offered version's signature (when a key is configured),
//!    product name and version ordering are checked before its state becomes `Available`;
//! 2. [`UpdateClient::download_and_stage`] — downloads the archive, checks its size and
//!    SHA-256 against the signed manifest, extracts it through [`crate::archive`] (which
//!    refuses traversal, symlinks and bombs), and writes a `pending.json` marker;
//! 3. [`UpdateClient::check_for_updates`] — the original's `checkForUpdates(wait)`: `false`
//!    immediately when disabled; with `wait`, `true` only once a download is staged (`F336`);
//! 4. [`UpdateClient::fetch_changelog`] — the F338 fallback `{name, notes}` when the feed has
//!    no notes;
//! 5. [`UpdateClient::startup_gate`] — the pre-window updater gate (F012): disabled builds
//!    return [`StartupGate::Continue`] with no network, and an enabled build that stages an
//!    update returns [`StartupGate::QuitAndInstall`] before the main window exists;
//! 6. [`UpdateClient::quit_and_install_target`] and [`UpdateClient::install_staged_update`] —
//!    the staged directory/manifest the restart path installs from (F337), and the file swap
//!    into [`UpdateConfig::install_root`]. On Windows a running executable cannot be replaced
//!    by itself, so the app calls this after exiting or from a small helper process.
//!
//! Every failure transition goes through [`Updater`] so the UI's state and flags always agree
//! with what happened.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::apply::{PAYLOAD_EXE, finish, no_fault, payload_root, swap_files};
use crate::archive::{ArchiveError, ArchiveLimits, extract_zip};
use crate::config::{FeedConfig, UpdateConfig};
use crate::github::{
    GITHUB_MANIFEST_ASSET, GITHUB_SUMS_ASSET, GitHubConfig, GitHubRelease, asset_named,
    best_release, origin_of, parse_asset_digest, parse_releases, parse_sha256sums,
    resolve_redirect, select_update_asset,
};
use crate::manifest::{ManifestIssue, PRODUCT, UpdateManifest, sha256_hex};
use crate::version::Version;
use crate::{DisabledReason, UpdateState, Updater};

/// What a check found.
///
/// Boxed so the enum is pointer-sized: every caller passes it around by value and the manifest
/// is several hundred bytes, which is not worth widening every match arm for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The feed has nothing newer (HTTP 204).
    NotAvailable,
    /// The feed offers a newer, correctly signed manifest.
    Available(Box<UpdateManifest>),
}

/// The release notes the changelog window shows (F338).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changelog {
    /// Release name (usually the version the release notes belong to).
    pub name: String,
    /// Markdown notes.
    pub notes: String,
}

/// Largest release-notes name accepted from the changelog endpoint.
pub const MAX_CHANGELOG_NAME_BYTES: usize = 200;
/// Largest release-notes body accepted from the changelog endpoint.
pub const MAX_CHANGELOG_NOTES_BYTES: usize = 256 * 1024;
/// Cap on the JSON envelope around the bounded notes/name fields. JSON escaping of
/// quotes/newlines can roughly double the note size, so allow that before enforcing the
/// field limits.
const MAX_CHANGELOG_RESPONSE_BYTES: u64 = (MAX_CHANGELOG_NOTES_BYTES * 2 + 8192) as u64;

/// The notes shown when the feed cannot answer (F338's fallback text).
pub const CHANGELOG_FAILURE_NOTES: &str = "# Unable to load release notes";

impl Changelog {
    /// The F338 fallback: `{name: version, notes: CHANGELOG_FAILURE_NOTES}`.
    pub fn failed(version: impl Into<String>) -> Self {
        Self { name: version.into(), notes: CHANGELOG_FAILURE_NOTES.to_owned() }
    }
}

/// The result of the pre-window updater gate (F012).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupGate {
    /// Continue starting the app (updates disabled, up to date, or the check failed).
    Continue,
    /// A verified update is staged: install it and exit before creating the main window.
    QuitAndInstall(Box<StagedUpdate>),
}

/// A downloaded, verified and extracted update waiting for the restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedUpdate {
    /// The version staged.
    pub version: String,
    /// Where the archive was extracted.
    pub directory: PathBuf,
    /// The manifest it was verified against.
    pub manifest: UpdateManifest,
}

/// What [`UpdateClient::install_staged_update`] replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledUpdate {
    /// The version that was installed.
    pub version: String,
    /// The directory the files were copied into.
    pub install_dir: PathBuf,
    /// Number of regular files replaced.
    pub files_replaced: usize,
    /// Total bytes written.
    pub bytes_written: u64,
}

/// The marker written after staging, read back by [`UpdateClient::quit_and_install_target`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingMarker {
    version: String,
    directory: PathBuf,
    manifest: UpdateManifest,
}

/// Why an update step failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateError {
    /// Updates are disabled for this build.
    #[error("{0}")]
    Disabled(DisabledReason),
    /// The request failed at the transport level.
    #[error("request to the update feed failed: {0}")]
    Http(String),
    /// The request timed out.
    #[error("the update request did not finish in time")]
    Timeout,
    /// The server answered with an unexpected status.
    #[error("the update feed answered with HTTP {0}")]
    Status(u16),
    /// The response body was not what the protocol expects.
    #[error("the update feed sent an unexpected response: {0}")]
    Malformed(String),
    /// A redirect was invalid or exceeded the safe redirect limit.
    #[error("the update download redirect was refused: {0}")]
    Redirect(String),
    /// The manifest failed verification (unsigned, wrong product, bad signature, …).
    #[error("{0}")]
    Manifest(#[from] ManifestIssue),
    /// The offered version is not newer than the running one (a downgrade or a re-offer).
    #[error("the offered version {offered} is not newer than the installed {current}")]
    NotNewer {
        /// The running version.
        current: String,
        /// The offered version.
        offered: String,
    },
    /// The downloaded bytes do not match the manifest's SHA-256.
    #[error("the downloaded file's SHA-256 is {actual}, but the manifest promised {expected}")]
    HashMismatch {
        /// The digest the manifest promised.
        expected: String,
        /// The digest of what was actually downloaded.
        actual: String,
    },
    /// The downloaded length does not match the manifest's size.
    #[error("the downloaded file is {actual} bytes, but the manifest promised {expected}")]
    SizeMismatch {
        /// The size the manifest promised.
        expected: u64,
        /// The size actually downloaded.
        actual: u64,
    },
    /// The download is larger than the configured cap.
    #[error("the download is larger than the configured {limit}-byte cap")]
    TooLarge {
        /// The configured cap.
        limit: u64,
    },
    /// The archive was refused by the safe extractor.
    #[error("{0}")]
    Archive(#[from] ArchiveError),
    /// Writing the staging directory failed.
    #[error("could not write update files: {0}")]
    Io(String),
    /// No feed is configured.
    #[error("no update feed is configured")]
    NotConfigured,
    /// No verified staged update is waiting (nothing downloaded, or the marker was rejected).
    #[error("there is no verified staged update to apply")]
    NoStagedUpdate,
    /// Applying an update needs an install directory in [`UpdateConfig::install_root`].
    #[error("no install directory is configured to receive the update")]
    NoInstallRoot,
}

impl UpdateError {
    /// The safe, user-facing text for the last failure (never contains secrets).
    pub fn user_message(&self) -> String {
        self.to_string()
    }
}

/// What the download is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Receiving the archive.
    Downloading {
        /// Bytes on disk so far.
        done: u64,
        /// Bytes expected.
        total: u64,
    },
    /// Checking and unpacking it.
    Verifying,
}

/// The updater's network client.
///
/// Cheap to clone (one `Arc`): `check_for_updates(false)` hands a clone to a worker thread.
#[derive(Clone)]
pub struct UpdateClient {
    inner: Arc<Inner>,
}

struct Inner {
    config: RwLock<UpdateConfig>,
    updater: Updater,
    /// Built on the first network call: a disabled or unconfigured updater must
    /// not construct a TLS client during startup.
    agent: OnceLock<ureq::Agent>,
    /// The last failure, kept so the settings window can explain it (HTTP status,
    /// digest mismatch, …).
    last_error: Mutex<Option<UpdateError>>,
    /// The newest offered manifest, so the About tab can show version and notes.
    available: Mutex<Option<UpdateManifest>>,
    progress: Mutex<Option<Progress>>,
}

impl std::fmt::Debug for UpdateClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateClient")
            .field("disabled", &self.disabled_reason())
            .field("state", &self.inner.updater.state())
            .finish_non_exhaustive()
    }
}

impl UpdateClient {
    /// Builds a client and configures its updater from `config`.
    ///
    /// Construction always succeeds: a disabled or unconfigured build still builds a client so
    /// the UI can ask it questions (`disabled_reason`, `check_for_updates` returning `false`).
    pub fn new(config: UpdateConfig) -> Self {
        let updater = Updater::new();
        updater.configure_config(&config);
        Self {
            inner: Arc::new(Inner {
                config: RwLock::new(config),
                updater,
                agent: OnceLock::new(),
                last_error: Mutex::new(None),
                available: Mutex::new(None),
                progress: Mutex::new(None),
            }),
        }
    }

    fn agent(&self) -> &ureq::Agent {
        self.inner.agent.get_or_init(|| build_agent(&self.config()))
    }

    /// The configuration in force.
    pub fn config(&self) -> UpdateConfig {
        self.inner.config.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Whether the configured source is GitHub Releases.
    pub fn is_github_source(&self) -> bool {
        self.config().is_github()
    }

    /// The last check or download failure, if the state is `Error`.
    pub fn last_error(&self) -> Option<UpdateError> {
        self.inner.last_error.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The version waiting to be installed, while the state is `Downloaded`.
    pub fn staged_version(&self) -> Option<String> {
        self.quit_and_install_target().map(|staged| staged.version)
    }

    /// The running download's progress.
    pub fn progress(&self) -> Option<Progress> {
        *self.inner.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_progress(&self, progress: Option<Progress>) {
        *self.inner.progress.lock().unwrap_or_else(PoisonError::into_inner) = progress;
    }

    /// Takes an already staged, re-verified update as `Downloaded` (a start after the
    /// download finished but before it was applied).
    pub fn adopt_pending(&self) -> Option<StagedUpdate> {
        let staged = self.pending_staged_update()?;
        *self.inner.available.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(staged.manifest.clone());
        self.inner.updater.transition(UpdateState::Available);
        self.inner.updater.transition(UpdateState::Downloaded);
        Some(staged)
    }

    /// The newest update manifest offered by the last check, if one is known.
    pub fn available_update(&self) -> Option<UpdateManifest> {
        self.inner.available.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The state machine, flags included.
    pub fn updater(&self) -> &Updater {
        &self.inner.updater
    }

    /// Why updates are disabled, or `None` when a check may run.
    pub fn disabled_reason(&self) -> Option<DisabledReason> {
        self.config().disabled_reason()
    }

    /// The current state.
    pub fn state(&self) -> UpdateState {
        self.inner.updater.state()
    }

    /// The feed URL for the running version, when a signed feed is configured.
    pub fn feed_url(&self) -> Option<String> {
        self.config().feed_url()
    }

    /// Checks the source for a newer version, verifying its signature/product (or the
    /// GitHub asset digest when no signing key is configured).
    ///
    /// Drives the state machine `Checking` → `Available` | `NotAvailable` | `Error`.
    pub fn check(&self) -> Result<CheckOutcome, UpdateError> {
        let config = self.config();
        if let Some(reason) = config.disabled_reason() {
            return Err(UpdateError::Disabled(reason));
        }
        *self.inner.last_error.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.inner.updater.transition(UpdateState::Checking);
        let outcome = if let Some(feed) = config.feed.as_ref() {
            let url = feed.feed_url(&config.platform, &config.arch, &config.current_version);
            self.check_feed(feed, &url, &config)
        } else if let Some(github) = config.github.as_ref() {
            self.check_github(github, &config)
        } else {
            Err(UpdateError::Disabled(DisabledReason::NoFeed))
        };
        match &outcome {
            Ok(CheckOutcome::Available(manifest)) => {
                *self.inner.available.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some((**manifest).clone());
                self.inner.updater.transition(UpdateState::Available);
            }
            Ok(CheckOutcome::NotAvailable) => {
                *self.inner.available.lock().unwrap_or_else(PoisonError::into_inner) = None;
                self.inner.updater.transition(UpdateState::NotAvailable);
            }
            Err(error) => {
                *self.inner.last_error.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(error.clone());
                *self.inner.available.lock().unwrap_or_else(PoisonError::into_inner) = None;
                self.inner.updater.transition(UpdateState::Error);
            }
        }
        outcome
    }

    fn check_feed(
        &self,
        feed: &FeedConfig,
        url: &str,
        config: &UpdateConfig,
    ) -> Result<CheckOutcome, UpdateError> {
        let response = get(self.agent(), url)?;
        let status = response.status().as_u16();
        match status {
            204 => Ok(CheckOutcome::NotAvailable),
            200 => {
                let body = read_limited(response, 1024 * 1024)?;
                let manifest: UpdateManifest = serde_json::from_slice(&body)
                    .map_err(|error| UpdateError::Malformed(error.to_string()))?;
                // Signature, product, version syntax and digest shape all live in verify().
                let key = feed.public_key().unwrap_or(&[]);
                let offered = manifest.verify(key)?;
                let current = current_version(config)?;
                if !offered.is_newer_than(&current) {
                    return Err(UpdateError::NotNewer {
                        current: current.to_string(),
                        offered: offered.to_string(),
                    });
                }
                Ok(CheckOutcome::Available(Box::new(manifest)))
            }
            other => Err(UpdateError::Status(other)),
        }
    }

    fn check_github(
        &self,
        github: &GitHubConfig,
        config: &UpdateConfig,
    ) -> Result<CheckOutcome, UpdateError> {
        let url = github.releases_url();
        let response = self.github_request(&url, "application/vnd.github+json")?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(UpdateError::Status(status));
        }
        let body = read_limited(response, 4 * 1024 * 1024)?;
        let releases = parse_releases(&body).map_err(UpdateError::Malformed)?;
        let Some((version, release)) = best_release(&releases) else {
            return Ok(CheckOutcome::NotAvailable);
        };
        let current = current_version(config)?;
        if !version.is_newer_than(&current) {
            return Ok(CheckOutcome::NotAvailable);
        }
        let manifest = self.build_github_manifest(github, release, &version, config)?;
        let offered = verify_manifest_for_config(config, &manifest)?;
        if !offered.is_newer_than(&current) {
            return Err(UpdateError::NotNewer {
                current: current.to_string(),
                offered: offered.to_string(),
            });
        }
        Ok(CheckOutcome::Available(Box::new(manifest)))
    }

    fn build_github_manifest(
        &self,
        github: &GitHubConfig,
        release: &GitHubRelease,
        version: &Version,
        config: &UpdateConfig,
    ) -> Result<UpdateManifest, UpdateError> {
        if let Some(key) = github.public_key() {
            let manifest_asset = asset_named(release, GITHUB_MANIFEST_ASSET).ok_or_else(|| {
                UpdateError::Malformed(format!(
                    "release {} is missing the signed {GITHUB_MANIFEST_ASSET} asset required by the configured update key",
                    release.tag_name
                ))
            })?;
            let bytes = self
                .github_download_bytes(&asset_download_url(manifest_asset, github), 1024 * 1024)?;
            let mut manifest: UpdateManifest = serde_json::from_slice(&bytes)
                .map_err(|error| UpdateError::Malformed(error.to_string()))?;
            let offered = manifest.verify(key)?;
            if offered.to_string() != version.to_string() {
                return Err(UpdateError::Malformed(format!(
                    "signed manifest offers {offered}, but release tag is {}",
                    release.tag_name
                )));
            }
            let target = target_asset_for_manifest(release, &manifest, version, config)
                .ok_or_else(|| {
                    UpdateError::Malformed(format!(
                        "release {} has no matching update asset for {}-{}",
                        release.tag_name, config.platform, config.arch
                    ))
                })?;
            if let (Some(digest), expected) =
                (parse_asset_digest(target.digest.as_deref()), manifest.sha256_lowercase())
                && digest != expected
            {
                return Err(UpdateError::HashMismatch { expected, actual: digest });
            }
            if let (Some(size), Some(expected)) = (target.size, manifest.size)
                && size != expected
            {
                return Err(UpdateError::SizeMismatch { expected, actual: size });
            }
            if manifest.size.is_none() {
                manifest.size = target.size;
            }
            manifest.download_url = Some(asset_download_url(target, github));
            Ok(manifest)
        } else {
            let asset = select_update_asset(release, version, &config.platform, &config.arch)
                .ok_or_else(|| {
                    UpdateError::Malformed(format!(
                        "release {} has no portable ZIP asset for {}-{}",
                        release.tag_name, config.platform, config.arch
                    ))
                })?;
            let digest = if let Some(digest) = parse_asset_digest(asset.digest.as_deref()) {
                digest
            } else if let Some(sums_asset) = asset_named(release, GITHUB_SUMS_ASSET) {
                let bytes = self
                    .github_download_bytes(&asset_download_url(sums_asset, github), 1024 * 1024)?;
                let text = String::from_utf8(bytes).map_err(|_| {
                    UpdateError::Malformed(format!("{GITHUB_SUMS_ASSET} is not UTF-8"))
                })?;
                parse_sha256sums(&text, &asset.name).ok_or_else(|| {
                    UpdateError::Malformed(format!(
                        "{GITHUB_SUMS_ASSET} has no SHA-256 for {}",
                        asset.name
                    ))
                })?
            } else {
                return Err(UpdateError::Malformed(format!(
                    "release asset {} has no GitHub sha256 digest and no {GITHUB_SUMS_ASSET} asset",
                    asset.name
                )));
            };
            let size = asset.size.ok_or_else(|| {
                UpdateError::Malformed(format!("release asset {} has no size", asset.name))
            })?;
            let manifest = UpdateManifest {
                version: version.to_string(),
                name: release.name.clone().unwrap_or_else(|| release.tag_name.clone()),
                notes: release.body.clone().unwrap_or_default(),
                pub_date: release.published_at.clone().unwrap_or_default(),
                url: asset_download_url(asset, github),
                download_url: None,
                sha256: digest,
                size: Some(size),
                product: PRODUCT.to_owned(),
                signature: None,
            };
            manifest.verify_sha_only()?;
            Ok(manifest)
        }
    }

    /// Sends a public GitHub API request, following a bounded number of safe redirects.
    /// No `Authorization` header is ever attached: the release repository is public.
    fn github_request(
        &self,
        url: &str,
        accept: &str,
    ) -> Result<ureq::http::Response<ureq::Body>, UpdateError> {
        self.github_send(url, accept, None, None)
    }

    fn github_send(
        &self,
        url: &str,
        accept: &str,
        range: Option<&str>,
        download_timeout: Option<Duration>,
    ) -> Result<ureq::http::Response<ureq::Body>, UpdateError> {
        let mut current = url.to_owned();
        for _ in 0..=5 {
            let _origin =
                origin_of(&current).ok_or_else(|| UpdateError::Redirect(current.clone()))?;
            let request = self
                .agent()
                .get(&current)
                .header("User-Agent", concat!("VYRO/", env!("CARGO_PKG_VERSION")))
                .header("Accept", accept)
                .header("X-GitHub-Api-Version", "2022-11-28");
            let request = match range {
                Some(range) => request.header("Range", range),
                None => request,
            };
            let request = match download_timeout {
                Some(limit) => request.config().timeout_global(Some(limit)).build(),
                None => request,
            };
            let response = request.call().map_err(map_ureq_error)?;
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        UpdateError::Redirect(format!("HTTP {status} without a Location header"))
                    })?;
                let next = resolve_redirect(&current, &location)
                    .ok_or_else(|| UpdateError::Redirect(location.clone()))?;
                let next_origin =
                    origin_of(&next).ok_or_else(|| UpdateError::Redirect(next.clone()))?;
                if !redirect_origin_allowed(&next_origin) {
                    return Err(UpdateError::Redirect(next));
                }
                current = next;
                continue;
            }
            return Ok(response);
        }
        Err(UpdateError::Redirect(format!("too many redirects starting at {url}")))
    }

    fn github_download_bytes(&self, url: &str, limit: u64) -> Result<Vec<u8>, UpdateError> {
        let response = self.github_request(url, "application/octet-stream")?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(UpdateError::Status(status));
        }
        read_limited(response, limit)
    }

    /// Downloads, verifies and stages the archive described by `manifest`.
    ///
    /// Re-verifies the manifest (a caller could pass anything), rejects a downgrade, checks
    /// the size and SHA-256, extracts safely and only then moves the state to `Downloaded`
    /// and writes `pending.json`.
    pub fn download_and_stage(
        &self,
        manifest: &UpdateManifest,
    ) -> Result<StagedUpdate, UpdateError> {
        let config = self.config();
        if let Some(reason) = config.disabled_reason() {
            return Err(UpdateError::Disabled(reason));
        }
        *self.inner.last_error.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let staged = self.stage_inner(&config, manifest);
        self.set_progress(None);
        match &staged {
            Ok(_) => {
                *self.inner.available.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(manifest.clone());
                self.inner.updater.transition(UpdateState::Available);
                self.inner.updater.transition(UpdateState::Downloaded);
            }
            Err(error) => {
                *self.inner.last_error.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(error.clone());
                self.inner.updater.transition(UpdateState::Error);
            }
        }
        staged
    }

    fn stage_inner(
        &self,
        config: &UpdateConfig,
        manifest: &UpdateManifest,
    ) -> Result<StagedUpdate, UpdateError> {
        let offered = verify_manifest_for_config(config, manifest)?;
        let current = current_version(config)?;
        if !offered.is_newer_than(&current) {
            return Err(UpdateError::NotNewer {
                current: current.to_string(),
                offered: offered.to_string(),
            });
        }
        let root = &config.staging_root;
        std::fs::create_dir_all(root).map_err(|error| UpdateError::Io(error.to_string()))?;
        let part = root.join(format!("download-{offered}.part"));
        self.download(config, manifest, &part)?;
        self.set_progress(Some(Progress::Verifying));
        let bytes = std::fs::read(&part).map_err(|error| UpdateError::Io(error.to_string()))?;
        // Whatever is wrong with a complete file, the next try starts over.
        let _ = std::fs::remove_file(&part);
        if let Some(expected) = manifest.size
            && bytes.len() as u64 != expected
        {
            return Err(UpdateError::SizeMismatch { expected, actual: bytes.len() as u64 });
        }
        let digest = sha256_hex(&bytes);
        if digest != manifest.sha256_lowercase() {
            return Err(UpdateError::HashMismatch {
                expected: manifest.sha256_lowercase(),
                actual: digest,
            });
        }
        let temp = root.join(format!(".staging-{}-{}", offered, std::process::id()));
        if temp.exists() {
            let _ = std::fs::remove_dir_all(&temp);
        }
        if let Err(error) = extract_zip(&bytes, &temp, &ArchiveLimits::default()) {
            let _ = std::fs::remove_dir_all(&temp);
            return Err(UpdateError::Archive(error));
        }
        if payload_root(&temp).is_none() {
            let _ = std::fs::remove_dir_all(&temp);
            return Err(UpdateError::Malformed(format!("the update has no {PAYLOAD_EXE}")));
        }
        let directory = root.join(format!("ytm-update-{offered}"));
        if directory.exists() {
            std::fs::remove_dir_all(&directory)
                .map_err(|error| UpdateError::Io(error.to_string()))?;
        }
        if let Err(error) = std::fs::rename(&temp, &directory) {
            let _ = std::fs::remove_dir_all(&temp);
            return Err(UpdateError::Io(error.to_string()));
        }
        let marker = PendingMarker {
            version: offered.to_string(),
            directory: directory.clone(),
            manifest: manifest.clone(),
        };
        let marker_json = serde_json::to_vec_pretty(&marker)
            .map_err(|error| UpdateError::Io(error.to_string()))?;
        let marker_path = root.join("pending.json");
        let marker_tmp = root.join("pending.json.tmp");
        std::fs::write(&marker_tmp, &marker_json)
            .map_err(|error| UpdateError::Io(error.to_string()))?;
        std::fs::rename(&marker_tmp, &marker_path)
            .map_err(|error| UpdateError::Io(error.to_string()))?;
        Ok(StagedUpdate { version: offered.to_string(), directory, manifest: manifest.clone() })
    }

    /// Fetches the archive into `part`, continuing an interrupted download when the
    /// server honours a byte range.
    fn download(
        &self,
        config: &UpdateConfig,
        manifest: &UpdateManifest,
        part: &Path,
    ) -> Result<(), UpdateError> {
        let total = manifest.size.unwrap_or(0);
        let limit = config.max_archive_bytes.min(manifest.size.unwrap_or(u64::MAX));
        if manifest.size.is_some_and(|size| size > config.max_archive_bytes) {
            return Err(UpdateError::TooLarge { limit: config.max_archive_bytes });
        }
        let mut have = std::fs::metadata(part).map(|meta| meta.len()).unwrap_or(0);
        if have > limit {
            have = 0;
        }
        if have > 0 && have == total {
            return Ok(());
        }
        let url = if let Some(feed) = config.feed.as_ref() {
            feed.resolve_asset_url(&manifest.url)
        } else if config.github.is_some() {
            manifest.download_url.as_deref().unwrap_or(&manifest.url).to_owned()
        } else {
            return Err(UpdateError::Disabled(DisabledReason::NoFeed));
        };
        let range = (have > 0).then(|| format!("bytes={have}-"));
        let mut response = if config.feed.is_some() {
            let mut request = self
                .agent()
                .get(&url)
                .header("User-Agent", concat!("VYRO/", env!("CARGO_PKG_VERSION")));
            if let Some(range) = &range {
                request = request.header("Range", range);
            }
            request
                .config()
                .timeout_global(Some(config.download_timeout))
                .build()
                .call()
                .map_err(map_ureq_error)?
        } else {
            let limit = Some(config.download_timeout);
            self.github_send(&url, "application/octet-stream", range.as_deref(), limit)?
        };
        match response.status().as_u16() {
            200 => have = 0,
            206 if have > 0 => {}
            416 => {
                let _ = std::fs::remove_file(part);
                return Err(UpdateError::Status(416));
            }
            other => return Err(UpdateError::Status(other)),
        }
        let io = |error: std::io::Error| UpdateError::Io(error.to_string());
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(have > 0)
            .truncate(have == 0)
            .open(part)
            .map_err(io)?;
        let mut reader = response.body_mut().as_reader();
        let mut buffer = [0u8; 16 * 1024];
        let mut done = have;
        loop {
            self.set_progress(Some(Progress::Downloading { done, total }));
            let read = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => return Err(map_io_error(&error)),
            };
            done += read as u64;
            if done > limit {
                drop(file);
                let _ = std::fs::remove_file(part);
                return Err(UpdateError::TooLarge { limit });
            }
            file.write_all(&buffer[..read]).map_err(io)?;
        }
        // The part file stays, so the next try continues it.
        if done < total {
            return Err(UpdateError::SizeMismatch { expected: total, actual: done });
        }
        Ok(())
    }

    /// The original's `checkForUpdates(wait)` (F336).
    ///
    /// * disabled or not configured → `false` immediately, with no network request;
    /// * `wait = true` → runs the check and, when something newer is offered, downloads and
    ///   stages it; returns `true` only when the update is `Downloaded`;
    /// * `wait = false` → starts the same work on a worker thread and returns `false` at once.
    pub fn check_for_updates(&self, wait: bool) -> bool {
        if self.disabled_reason().is_some() {
            return false;
        }
        if wait {
            return self.check_once();
        }
        let clone = self.clone();
        let _ = std::thread::Builder::new().name("ytm-update-check".to_owned()).spawn(move || {
            clone.check_once();
        });
        false
    }

    /// One full check-and-stage cycle; `true` when a download is staged.
    fn check_once(&self) -> bool {
        match self.check() {
            Ok(CheckOutcome::Available(manifest)) => self.download_and_stage(&manifest).is_ok(),
            Ok(CheckOutcome::NotAvailable) | Err(_) => false,
        }
    }

    /// The pre-window updater gate (F012, spec §3.11).
    ///
    /// Mirrors the original startup check: when updates are disabled (including the
    /// default build with no feed/key) this returns [`StartupGate::Continue`] without
    /// touching the network; when enabled it runs the blocking check/download and returns
    /// [`StartupGate::QuitAndInstall`] only if a verified update reached `Downloaded`.
    pub fn startup_gate(&self) -> StartupGate {
        if self.disabled_reason().is_some() {
            return StartupGate::Continue;
        }
        if !self.check_for_updates(true) {
            return StartupGate::Continue;
        }
        match self.quit_and_install_target() {
            Some(staged) => StartupGate::QuitAndInstall(Box::new(staged)),
            None => StartupGate::Continue,
        }
    }

    /// Fetches release notes for `previous_version` (F338).
    ///
    /// `GET <feed>/win32/<previous_version>` expecting `{name, notes}` for a signed feed;
    /// for GitHub Releases the newest release's name and notes are used. A 204, a non-200,
    /// a parse failure, a transport error, or no configured source all produce
    /// `{name: current_version, notes: CHANGELOG_FAILURE_NOTES}`, matching the old
    /// updater's fallback shape.
    pub fn fetch_changelog(&self, previous_version: &str) -> Changelog {
        let config = self.config();
        let fallback = Changelog::failed(config.current_version.clone());
        if config.disabled_reason().is_some() {
            return fallback;
        }
        if let Some(feed) = config.feed.as_ref() {
            let url = feed.changelog_url(previous_version);
            let Ok(response) = get(self.agent(), &url) else {
                return fallback;
            };
            if response.status().as_u16() != 200 {
                return fallback;
            }
            let Ok(body) = read_limited(response, MAX_CHANGELOG_RESPONSE_BYTES) else {
                return fallback;
            };
            let Ok(changelog) = serde_json::from_slice::<Changelog>(&body) else {
                return fallback;
            };
            if changelog.name.len() > MAX_CHANGELOG_NAME_BYTES
                || changelog.notes.len() > MAX_CHANGELOG_NOTES_BYTES
            {
                return fallback;
            }
            return changelog;
        }
        let Some(github) = config.github.as_ref() else {
            return fallback;
        };
        if let Some(manifest) = self.available_update() {
            let name = if manifest.name.is_empty() {
                manifest.version.clone()
            } else {
                manifest.name.clone()
            };
            if name.len() <= MAX_CHANGELOG_NAME_BYTES
                && manifest.notes.len() <= MAX_CHANGELOG_NOTES_BYTES
            {
                return Changelog { name, notes: manifest.notes.clone() };
            }
        }
        let url = github.releases_url();
        let Ok(response) = self.github_request(&url, "application/vnd.github+json") else {
            return fallback;
        };
        if response.status().as_u16() != 200 {
            return fallback;
        }
        let Ok(body) = read_limited(response, MAX_CHANGELOG_RESPONSE_BYTES) else {
            return fallback;
        };
        let Ok(releases) = parse_releases(&body) else {
            return fallback;
        };
        let Some((version, release)) = best_release(&releases) else {
            return fallback;
        };
        let name = release.name.clone().unwrap_or_else(|| release.tag_name.clone());
        let notes = release.body.clone().unwrap_or_default();
        if name.len() > MAX_CHANGELOG_NAME_BYTES || notes.len() > MAX_CHANGELOG_NOTES_BYTES {
            return fallback;
        }
        let _ = version;
        Changelog { name, notes }
    }

    /// The staged update the app should install on the next restart, if any (F337).
    ///
    /// Only answers when the state is `Downloaded`. The marker is re-verified against the
    /// configured source, so a marker edited on disk is not trusted either.
    pub fn quit_and_install_target(&self) -> Option<StagedUpdate> {
        if self.state() != UpdateState::Downloaded {
            return None;
        }
        self.pending_staged_update()
    }

    /// The verified staged update in the marker, regardless of the in-memory state.
    ///
    /// Used by the restart helper process, which starts fresh after the app exits and
    /// must finish installing the already-staged update.
    pub fn pending_staged_update(&self) -> Option<StagedUpdate> {
        let config = self.config();
        let marker_path = config.staging_root.join("pending.json");
        let bytes = std::fs::read(&marker_path).ok()?;
        let marker: PendingMarker = serde_json::from_slice(&bytes).ok()?;
        let offered = verify_manifest_for_config(&config, &marker.manifest).ok()?;
        if offered.to_string() != marker.version {
            return None;
        }
        let current = current_version(&config).ok()?;
        if !offered.is_newer_than(&current) {
            return None;
        }
        // The marker's directory field is not covered by the manifest signature, so it
        // must be exactly the staging directory this version would have produced and
        // must still resolve inside the configured staging root.
        let root = &config.staging_root;
        let expected = root.join(format!("ytm-update-{offered}"));
        if marker.directory != expected || !expected.is_dir() {
            return None;
        }
        let root_canon = root.canonicalize().ok()?;
        let dir_canon = expected.canonicalize().ok()?;
        if !dir_canon.starts_with(&root_canon) {
            return None;
        }
        Some(StagedUpdate {
            version: marker.version,
            directory: expected,
            manifest: marker.manifest,
        })
    }

    /// Applies the staged update to [`UpdateConfig::install_root`] (F337).
    ///
    /// Re-verifies the pending marker through [`Self::quit_and_install_target`], copies
    /// every regular file from the staged directory over the install directory (atomic
    /// rename per file), removes `pending.json`, and returns the updater to `Idle`. The
    /// staged directory is left for the caller's cleanup. It does nothing without an
    /// owner-provided feed/key (or GitHub source) and an install root. On Windows the app
    /// must call this after its own executable has exited (or from a helper process),
    /// because a running exe cannot be replaced.
    pub fn install_staged_update(&self) -> Result<InstalledUpdate, UpdateError> {
        if let Some(reason) = self.disabled_reason() {
            return Err(UpdateError::Disabled(reason));
        }
        let staged = self.quit_and_install_target().ok_or(UpdateError::NoStagedUpdate)?;
        self.apply_staged(staged)
    }

    /// Applies the verified pending marker without requiring the in-memory `Downloaded`
    /// state; used by the Windows restart helper after the app has exited.
    pub fn install_pending_update(&self) -> Result<InstalledUpdate, UpdateError> {
        if let Some(reason) = self.disabled_reason() {
            return Err(UpdateError::Disabled(reason));
        }
        let staged = self.pending_staged_update().ok_or(UpdateError::NoStagedUpdate)?;
        self.apply_staged(staged)
    }

    /// Records a failure for the About tab and moves the state to `Error`.
    pub fn record_error(&self, error: &UpdateError) {
        *self.inner.last_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.clone());
        self.inner.updater.transition(UpdateState::Error);
    }

    /// Removes the pending staging marker without installing it.
    ///
    /// Used after a failed install so the next startup does not retry stale files in a
    /// loop; the staged directory may remain for diagnostics. A `Downloaded` state returns
    /// to `Idle`, while an `Error` state stays visible in the UI.
    pub fn discard_pending_update(&self) {
        let marker_path = self.config().staging_root.join("pending.json");
        let _ = std::fs::remove_file(marker_path);
        if self.state() == UpdateState::Downloaded {
            self.inner.updater.transition(UpdateState::Idle);
        }
    }

    fn apply_staged(&self, staged: StagedUpdate) -> Result<InstalledUpdate, UpdateError> {
        let config = self.config();
        let install_root = config.install_root.clone().ok_or(UpdateError::NoInstallRoot)?;
        let payload = payload_root(&staged.directory)
            .ok_or_else(|| UpdateError::Io(format!("the update has no {PAYLOAD_EXE}")))?;
        let (files_replaced, bytes_written) =
            swap_files(&config.staging_root, &payload, &install_root, PAYLOAD_EXE, &no_fault)
                .map_err(|error| UpdateError::Io(error.to_string()))?;
        finish(&config.staging_root);
        let marker_path = config.staging_root.join("pending.json");
        match std::fs::remove_file(&marker_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(UpdateError::Io(error.to_string())),
        }
        self.inner.updater.transition(UpdateState::Idle);
        Ok(InstalledUpdate {
            version: staged.version,
            install_dir: install_root,
            files_replaced,
            bytes_written,
        })
    }

    /// The original `quitAndInstall()` name for [`Self::install_staged_update`].
    pub fn quit_and_install(&self) -> Result<InstalledUpdate, UpdateError> {
        self.install_staged_update()
    }
}

/// The URL to fetch an asset from: the API asset endpoint when present (public repos also
/// serve `Accept: application/octet-stream` there), else the browser URL.
fn asset_download_url(asset: &crate::github::ReleaseAsset, github: &GitHubConfig) -> String {
    let raw = if !asset.url.trim().is_empty() {
        asset.url.trim()
    } else {
        asset.browser_download_url.trim()
    };
    if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_owned()
    } else if raw.starts_with('/') {
        format!("{}{raw}", github.api_base_url())
    } else {
        format!("{}/{raw}", github.api_base_url())
    }
}

/// Chooses the release asset a signed manifest refers to: by matching URL/name first,
/// otherwise the platform's portable ZIP (whose digest must agree when GitHub reports one).
fn target_asset_for_manifest<'a>(
    release: &'a GitHubRelease,
    manifest: &UpdateManifest,
    version: &Version,
    config: &UpdateConfig,
) -> Option<&'a crate::github::ReleaseAsset> {
    let expected = manifest.sha256_lowercase();
    let by_url = release.assets.iter().find(|asset| {
        (!asset.browser_download_url.is_empty() && asset.browser_download_url == manifest.url)
            || (!asset.url.is_empty() && asset.url == manifest.url)
            || manifest
                .url
                .rsplit('/')
                .next()
                .is_some_and(|name| name == asset.name && !asset.name.is_empty())
    });
    if let Some(asset) = by_url {
        return Some(asset);
    }
    let by_digest = release
        .assets
        .iter()
        .find(|asset| parse_asset_digest(asset.digest.as_deref()) == Some(expected.clone()));
    if let Some(asset) = by_digest {
        return Some(asset);
    }
    select_update_asset(release, version, &config.platform, &config.arch)
}

/// Verifies a manifest according to the configured source: Ed25519 for a signed feed or
/// a GitHub source with a key; shape + SHA-256 only for a GitHub source without a key.
fn verify_manifest_for_config(
    config: &UpdateConfig,
    manifest: &UpdateManifest,
) -> Result<Version, UpdateError> {
    if let Some(feed) = config.feed.as_ref() {
        return Ok(manifest.verify(feed.public_key().unwrap_or(&[]))?);
    }
    if let Some(github) = config.github.as_ref() {
        return match github.public_key() {
            Some(key) => Ok(manifest.verify(key)?),
            None => Ok(manifest.verify_sha_only()?),
        };
    }
    Err(UpdateError::Disabled(DisabledReason::NoFeed))
}

fn current_version(config: &UpdateConfig) -> Result<Version, UpdateError> {
    Version::parse(&config.current_version)
        .map_err(|error| UpdateError::Malformed(error.to_string()))
}

/// Redirects may go to HTTPS or to a loopback HTTP test server, never to a plain-HTTP
/// remote host. No authorization header is ever attached, including across redirects.
fn redirect_origin_allowed(origin: &str) -> bool {
    if origin.starts_with("https://") {
        return true;
    }
    let host = origin.strip_prefix("http://").unwrap_or("").split('/').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Builds the `ureq` agent with the same TLS configuration as the rest of the workspace.
/// Redirects are refused. The documented publisher (`scripts/publish-local.py`) writes
/// manifest, archive and changelog URLs directly under the configured base URL, so that
/// host must serve them without redirects; unrestricted redirects could escape the
/// feed's HTTPS/host expectations. If GitHub release hosting is added later, allow only
/// an explicit HTTPS host allowlist for signed asset downloads.
fn build_agent(config: &UpdateConfig) -> ureq::Agent {
    use ureq::tls::{TlsConfig, TlsProvider};
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(crypto_provider())
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(config.timeout))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into()
}

/// rustls with `ring`: needs only a C compiler, unlike aws-lc-rs.
#[allow(deprecated)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Sends a GET with the updater's user agent.
fn get(agent: &ureq::Agent, url: &str) -> Result<ureq::http::Response<ureq::Body>, UpdateError> {
    agent
        .get(url)
        .header("User-Agent", concat!("VYRO/", env!("CARGO_PKG_VERSION")))
        .header("Accept", "application/json")
        .call()
        .map_err(map_ureq_error)
}

/// Reads a response body up to `limit` bytes, returning [`UpdateError::TooLarge`] past it.
fn read_limited(
    response: ureq::http::Response<ureq::Body>,
    limit: u64,
) -> Result<Vec<u8>, UpdateError> {
    let mut response = response;
    let mut reader = response.body_mut().as_reader();
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => return Err(map_io_error(&error)),
        };
        if bytes.len() as u64 + read as u64 > limit {
            return Err(UpdateError::TooLarge { limit });
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    Ok(bytes)
}

fn map_ureq_error(error: ureq::Error) -> UpdateError {
    match error {
        ureq::Error::StatusCode(status) => UpdateError::Status(status),
        ureq::Error::Timeout(_) => UpdateError::Timeout,
        ureq::Error::Io(error) if is_timeout(&error) => UpdateError::Timeout,
        other => UpdateError::Http(other.to_string()),
    }
}

fn map_io_error(error: &std::io::Error) -> UpdateError {
    if error.kind() == std::io::ErrorKind::TimedOut || is_timeout(error) {
        UpdateError::Timeout
    } else {
        UpdateError::Http(error.to_string())
    }
}

fn is_timeout(error: &std::io::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        let text = current.to_string();
        if text.contains("timed out") || text.contains("timeout") {
            return true;
        }
        source = current.source();
    }
    false
}
