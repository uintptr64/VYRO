//! GitHub Releases update source for the public `uintptr64/VYRO` repository.
//!
//! Public repository releases need no authentication: the app polls the public GitHub
//! Releases API and downloads the release asset without a token or an `Authorization`
//! header. There is no token field, token environment variable or stored secret; the
//! legacy `updates.githubToken` secret is retired on open and never read.
//!
//! The provider polls the repository's releases list, ignores drafts and prereleases,
//! selects the highest semantic version, and builds an [`UpdateManifest`] from the
//! release asset. When an Ed25519 public key is configured it requires the signed
//! `update-manifest.json` asset; otherwise it verifies the release asset's SHA-256 from
//! the GitHub asset `digest` (or a `SHA256SUMS` asset) and its size before staging.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::FeedConfigError;
use crate::manifest::{PUBLIC_KEY_BYTES, is_public_key_hex, is_sha256_hex};
use crate::version::Version;

/// Default GitHub repository owner for VYRO releases.
pub const GITHUB_OWNER: &str = "uintptr64";
/// Default GitHub repository name for VYRO releases.
pub const GITHUB_REPOSITORY: &str = "VYRO";
/// Default GitHub API base URL.
pub const GITHUB_API_BASE: &str = "https://api.github.com";
/// Legacy secret-store key of the removed GitHub update token.
///
/// Kept only so the secret store can retire it on open; the app never reads or writes it.
pub const GITHUB_TOKEN_SECRET_KEY: &str = "updates.githubToken";
/// Signed manifest asset name expected in a release when a key is configured.
pub const GITHUB_MANIFEST_ASSET: &str = "update-manifest.json";
/// Checksum list asset name used when the GitHub asset has no `digest` field.
pub const GITHUB_SUMS_ASSET: &str = "SHA256SUMS";

/// Configuration of the GitHub Releases source.
///
/// `api_base_url` is configurable for local fake-server tests; production uses
/// [`GITHUB_API_BASE`]. No access token is stored or sent: the release repository is
/// public.
#[derive(Clone, PartialEq, Eq)]
pub struct GitHubConfig {
    api_base_url: String,
    owner: String,
    repository: String,
    public_key: Option<Vec<u8>>,
}

impl fmt::Debug for GitHubConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubConfig")
            .field("api_base_url", &self.api_base_url)
            .field("owner", &self.owner)
            .field("repository", &self.repository)
            .field("public_key_set", &self.public_key.is_some())
            .finish()
    }
}

impl GitHubConfig {
    /// Configures a repository at the default GitHub API base URL.
    pub fn new(
        owner: impl Into<String>,
        repository: impl Into<String>,
    ) -> Result<Self, FeedConfigError> {
        let owner = owner.into().trim().to_owned();
        let repository = repository.into().trim().to_owned();
        if owner.is_empty() || repository.is_empty() {
            return Err(FeedConfigError::EmptyRepository);
        }
        Ok(Self { api_base_url: GITHUB_API_BASE.to_owned(), owner, repository, public_key: None })
    }

    /// The built-in public `uintptr64/VYRO` source.
    pub fn vyro() -> Self {
        Self::new(GITHUB_OWNER, GITHUB_REPOSITORY).expect("built-in GitHub repository is valid")
    }

    /// Sets the API base URL (without a trailing slash). Must be `http(s)://`.
    pub fn with_api_base(mut self, base_url: impl Into<String>) -> Result<Self, FeedConfigError> {
        let base = base_url.into().trim_end_matches('/').to_owned();
        if base.is_empty() {
            return Err(FeedConfigError::EmptyUrl);
        }
        let lower = base.to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            return Err(FeedConfigError::NotHttp);
        }
        self.api_base_url = base;
        Ok(self)
    }

    /// Sets the optional Ed25519 public key (64 hex characters) that must sign
    /// `update-manifest.json` in the release.
    pub fn with_public_key_hex(mut self, key_hex: Option<&str>) -> Result<Self, FeedConfigError> {
        self.public_key = parse_public_key(key_hex)?;
        Ok(self)
    }

    /// The API base URL.
    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    /// The repository owner.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The repository name.
    pub fn repository(&self) -> &str {
        &self.repository
    }

    /// The configured Ed25519 public key, when one is set.
    pub fn public_key(&self) -> Option<&[u8]> {
        self.public_key.as_deref()
    }

    /// Whether the source is usable (valid API base and key shape).
    pub fn is_valid(&self) -> bool {
        let lower = self.api_base_url.to_ascii_lowercase();
        let base_ok = (lower.starts_with("https://") || lower.starts_with("http://"))
            && !self.owner.is_empty()
            && !self.repository.is_empty();
        let key_ok = match &self.public_key {
            None => true,
            Some(key) => key.len() == PUBLIC_KEY_BYTES,
        };
        base_ok && key_ok
    }

    /// The URL of the releases list endpoint (newest first; drafts/prereleases are
    /// filtered locally so semantic versions are compared properly).
    pub fn releases_url(&self) -> String {
        format!(
            "{}/repos/{}/{}/releases?per_page=30",
            self.api_base_url, self.owner, self.repository
        )
    }
}

fn parse_public_key(key_hex: Option<&str>) -> Result<Option<Vec<u8>>, FeedConfigError> {
    let Some(hex_text) = key_hex else { return Ok(None) };
    let trimmed = hex_text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !is_public_key_hex(trimmed) {
        return Err(FeedConfigError::BadPublicKey);
    }
    let bytes = hex::decode(trimmed).map_err(|_| FeedConfigError::BadPublicKey)?;
    Ok(Some(bytes))
}

/// One GitHub release asset, as returned by the Releases API.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ReleaseAsset {
    /// File name shown on the release.
    #[serde(default)]
    pub name: String,
    /// Public browser download URL (`https://github.com/.../releases/download/...`).
    #[serde(default)]
    pub browser_download_url: String,
    /// API asset URL (`https://api.github.com/repos/.../releases/assets/<id>`).
    #[serde(default)]
    pub url: String,
    /// Size in bytes.
    #[serde(default)]
    pub size: Option<u64>,
    /// GitHub's digest field, `sha256:<hex>` when present.
    #[serde(default)]
    pub digest: Option<String>,
    /// Content type, when present.
    #[serde(default)]
    pub content_type: Option<String>,
}

/// One GitHub release.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct GitHubRelease {
    /// Git tag, e.g. `v0.8.0`.
    #[serde(default)]
    pub tag_name: String,
    /// Release display name.
    #[serde(default)]
    pub name: Option<String>,
    /// Markdown release notes.
    #[serde(default)]
    pub body: Option<String>,
    /// Draft releases are never offered.
    #[serde(default)]
    pub draft: bool,
    /// Prereleases are never offered as stable updates.
    #[serde(default)]
    pub prerelease: bool,
    /// Publication timestamp.
    #[serde(default)]
    pub published_at: Option<String>,
    /// Release assets.
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// Parses either a single release object or a release list from the API.
pub(crate) fn parse_releases(bytes: &[u8]) -> Result<Vec<GitHubRelease>, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    match value {
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(|item| {
                serde_json::from_value::<GitHubRelease>(item).map_err(|error| error.to_string())
            })
            .collect(),
        serde_json::Value::Object(_) => serde_json::from_value::<GitHubRelease>(value)
            .map(|release| vec![release])
            .map_err(|error| error.to_string()),
        _ => Err("expected a GitHub release object or list".to_owned()),
    }
}

/// The highest stable (non-draft, non-prerelease) release with a valid semantic tag.
pub(crate) fn best_release(releases: &[GitHubRelease]) -> Option<(Version, &GitHubRelease)> {
    let mut best: Option<(Version, &GitHubRelease)> = None;
    for release in releases {
        if release.draft || release.prerelease {
            continue;
        }
        let Ok(version) = Version::parse(&release.tag_name) else {
            continue;
        };
        if version.is_prerelease() {
            continue;
        }
        let newer = best.as_ref().is_none_or(|(current, _)| &version > current);
        if newer {
            best = Some((version, release));
        }
    }
    best
}

/// Chooses the update archive asset for `platform`/`arch`, preferring the portable ZIP
/// named for `version`.
pub(crate) fn select_update_asset<'a>(
    release: &'a GitHubRelease,
    version: &Version,
    platform: &str,
    arch: &str,
) -> Option<&'a ReleaseAsset> {
    let platform_token = match platform {
        "win32" => "windows",
        "darwin" => "macos",
        "linux" => "linux",
        other => other,
    };
    let arch_token = arch.to_ascii_lowercase();
    let version_text = version.to_string();
    let mut candidates: Vec<(u8, usize, &ReleaseAsset)> = release
        .assets
        .iter()
        .filter(|asset| {
            let lower = asset.name.to_ascii_lowercase();
            lower.ends_with(".zip")
                && !lower.contains("setup")
                && lower.contains(platform_token)
                && lower.contains(&arch_token)
        })
        .map(|asset| {
            let lower = asset.name.to_ascii_lowercase();
            let score =
                u8::from(lower.contains(&version_text)) * 2 + u8::from(lower.contains("portable"));
            (score, asset.name.len(), asset)
        })
        .collect();
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    candidates.into_iter().next().map(|(_, _, asset)| asset)
}

/// Finds an asset by case-insensitive exact name.
pub(crate) fn asset_named<'a>(release: &'a GitHubRelease, name: &str) -> Option<&'a ReleaseAsset> {
    release.assets.iter().find(|asset| asset.name.eq_ignore_ascii_case(name))
}

/// Parses `sha256:<hex>` (or a bare 64-hex digest) into lowercase hex.
pub(crate) fn parse_asset_digest(digest: Option<&str>) -> Option<String> {
    let text = digest?.trim();
    let hex_part = text.strip_prefix("sha256:").unwrap_or(text).trim();
    let lower = hex_part.to_ascii_lowercase();
    is_sha256_hex(&lower).then_some(lower)
}

/// Parses a `SHA256SUMS` body for `asset_name`.
pub(crate) fn parse_sha256sums(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(digest) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let name = name.trim_start_matches('*');
        if name == asset_name {
            let lower = digest.to_ascii_lowercase();
            if is_sha256_hex(&lower) {
                return Some(lower);
            }
        }
    }
    None
}

/// The origin (`scheme://host[:port]`, lowercased, default ports removed) of a URL.
pub(crate) fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    let lower = host_port.to_ascii_lowercase();
    let normalized = if scheme == "http" && lower.ends_with(":80") {
        lower.trim_end_matches(":80").to_owned()
    } else if scheme == "https" && lower.ends_with(":443") {
        lower.trim_end_matches(":443").to_owned()
    } else {
        lower
    };
    Some(format!("{scheme}://{normalized}"))
}

/// Resolves a redirect `Location` against the request URL. Only absolute or relative
/// `http(s)` targets are accepted.
pub(crate) fn resolve_redirect(base: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty()
        || location.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
        || location.contains('\\')
    {
        return None;
    }
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(location.to_owned());
    }
    if location.contains("://") {
        return None;
    }
    let (scheme, rest) = base.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    if let Some(rest_path) = location.strip_prefix("//") {
        return Some(format!("{scheme}://{rest_path}"));
    }
    if location.starts_with('/') {
        return Some(format!("{scheme}://{authority}{location}"));
    }
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let directory = path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    Some(format!("{scheme}://{authority}{directory}/{location}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, draft: bool, prerelease: bool) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.to_owned(),
            name: Some(tag.to_owned()),
            body: Some("notes".into()),
            draft,
            prerelease,
            published_at: Some("2026-12-30T00:00:00Z".into()),
            assets: Vec::new(),
        }
    }

    #[test]
    fn the_built_in_repository_and_urls_are_uintptr64_vyro() {
        let config = GitHubConfig::vyro();
        assert_eq!(config.owner(), "uintptr64");
        assert_eq!(config.repository(), "VYRO");
        assert_eq!(config.api_base_url(), "https://api.github.com");
        assert_eq!(
            config.releases_url(),
            "https://api.github.com/repos/uintptr64/VYRO/releases?per_page=30"
        );
        assert!(config.is_valid());
        let text = format!("{config:?}");
        assert!(!text.contains("token"), "{text}");
    }

    #[test]
    fn the_public_key_is_validated_when_present() {
        let key = "11".repeat(32);
        let config = GitHubConfig::vyro().with_public_key_hex(Some(&key)).unwrap();
        assert_eq!(config.public_key().map(|key| key.len()), Some(32));
        assert_eq!(
            GitHubConfig::vyro().with_public_key_hex(Some("abcd")),
            Err(FeedConfigError::BadPublicKey)
        );
        assert!(GitHubConfig::vyro().with_api_base("ftp://x.test").is_err());
        assert!(GitHubConfig::new("", "vyro").is_err());
    }

    #[test]
    fn best_release_skips_drafts_and_prereleases_and_compares_semver() {
        let releases = vec![
            release("v0.9.0", true, false),
            release("v0.9.0", false, true),
            release("v0.8.0", false, false),
            release("v0.7.20", false, false),
            release("v0.8.10", false, false),
            release("not-a-version", false, false),
        ];
        let (version, chosen) = best_release(&releases).expect("a release");
        assert_eq!(version.to_string(), "0.8.10");
        assert_eq!(chosen.tag_name, "v0.8.10");
    }

    #[test]
    fn update_asset_selection_prefers_the_named_portable_zip() {
        let version = Version::parse("0.7.2").unwrap();
        let release = GitHubRelease {
            tag_name: "v0.7.2".into(),
            assets: vec![
                ReleaseAsset {
                    name: "VYRO-0.7.2-windows-x64-setup.exe".into(),
                    ..Default::default()
                },
                ReleaseAsset {
                    name: "VYRO-0.7.2-windows-x64-portable.zip".into(),
                    ..Default::default()
                },
                ReleaseAsset {
                    name: "VYRO-0.7.2-windows-arm64-portable.zip".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let chosen = select_update_asset(&release, &version, "win32", "x64").unwrap();
        assert_eq!(chosen.name, "VYRO-0.7.2-windows-x64-portable.zip");
        let chosen = select_update_asset(&release, &version, "win32", "arm64").unwrap();
        assert_eq!(chosen.name, "VYRO-0.7.2-windows-arm64-portable.zip");
    }

    #[test]
    fn digest_and_sums_parsing() {
        let hex = "ab".repeat(32);
        assert_eq!(parse_asset_digest(Some(&format!("sha256:{hex}"))), Some(hex.clone()));
        assert_eq!(parse_asset_digest(Some(&hex.to_ascii_uppercase())), Some(hex.clone()));
        assert_eq!(parse_asset_digest(Some("md5:abc")), None);
        let sums = format!("# comment\n{hex}  VYRO-0.7.2-windows-x64-portable.zip\n");
        assert_eq!(
            parse_sha256sums(&sums, "VYRO-0.7.2-windows-x64-portable.zip"),
            Some(hex.clone())
        );
        assert_eq!(parse_sha256sums(&sums, "other.zip"), None);
    }

    #[test]
    fn redirects_resolve_and_keep_the_origin_distinguishable() {
        assert_eq!(
            resolve_redirect("https://api.github.com/repos/a/b", "/x/y").as_deref(),
            Some("https://api.github.com/x/y")
        );
        assert_eq!(
            resolve_redirect("https://api.github.com/repos/a/b", "https://evil.test/z").as_deref(),
            Some("https://evil.test/z")
        );
        assert!(resolve_redirect("https://api.github.com/a", "file:///etc/passwd").is_none());
        assert_eq!(
            origin_of("https://API.GitHub.com:443/x").as_deref(),
            Some("https://api.github.com")
        );
        assert_ne!(
            origin_of("https://api.github.com/x"),
            origin_of("https://objects.githubusercontent.com/x")
        );
    }
}
