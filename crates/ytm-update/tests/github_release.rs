//! Public GitHub Releases provider tests against a local fake API server: unauthenticated
//! default requests (never an Authorization header), release/asset selection, safe
//! redirects, digest and signed-manifest verification, and error states.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use support::{Reply, TempDir, TestKey, TestServer, build_zip, signed_manifest};
use ytm_update::{
    CheckOutcome, GITHUB_OWNER, GITHUB_REPOSITORY, GitHubConfig, ManifestIssue, PRODUCT,
    UpdateClient, UpdateConfig, UpdateError, UpdateManifest, UpdateState, manifest::sha256_hex,
};

fn releases_path() -> String {
    format!("/repos/{GITHUB_OWNER}/{GITHUB_REPOSITORY}/releases?per_page=30")
}

fn archive() -> Vec<u8> {
    build_zip(&[
        ("vyro.exe", b"new vyro binary" as &[u8], true),
        ("assets/app.json", b"{\"version\":\"0.8.0\"}", true),
    ])
}

fn asset_json(name: &str, api_url: &str, bytes: &[u8], with_digest: bool) -> Value {
    let mut asset = json!({
        "name": name,
        "browser_download_url": format!("https://github.com/{GITHUB_OWNER}/{GITHUB_REPOSITORY}/releases/download/v0.8.0/{name}"),
        "url": api_url,
        "size": bytes.len(),
    });
    if with_digest {
        asset["digest"] = json!(format!("sha256:{}", sha256_hex(bytes)));
    }
    asset
}

fn release_json(tag: &str, draft: bool, prerelease: bool, assets: Vec<Value>) -> Value {
    json!({
        "tag_name": tag,
        "name": format!("Vyro {tag}"),
        "body": format!("## Vyro {tag}\n- test notes"),
        "draft": draft,
        "prerelease": prerelease,
        "published_at": "2026-12-30T00:00:00Z",
        "assets": assets,
    })
}

fn github_config(server: &TestServer) -> GitHubConfig {
    GitHubConfig::vyro().with_api_base(server.base_url()).expect("api base")
}

fn github_client(server: &TestServer, staging: &std::path::Path) -> UpdateClient {
    UpdateClient::new(
        UpdateConfig::default()
            .with_github(github_config(server))
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("0.7.2")
            .with_staging_root(staging)
            .with_timeout(Duration::from_millis(2_000)),
    )
}

fn without_authorization(reply: Reply, request: &support::RecordedRequest) -> Reply {
    if request.header("authorization").is_some() { Reply::status(401) } else { reply }
}

#[test]
fn default_public_repo_requests_are_unauthenticated_and_skip_drafts_prereleases_with_semver() {
    let bytes = archive();
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([
                    release_json(
                        "v9.0.0",
                        true,
                        false,
                        vec![asset_json(
                            "VYRO-9.0.0-windows-x64-portable.zip",
                            "http://127.0.0.1/asset-9",
                            b"draft",
                            true
                        )]
                    ),
                    release_json(
                        "v8.0.0",
                        false,
                        true,
                        vec![asset_json(
                            "VYRO-8.0.0-windows-x64-portable.zip",
                            "http://127.0.0.1/asset-8",
                            b"pre",
                            true
                        )]
                    ),
                    release_json(
                        "v0.8.0",
                        false,
                        false,
                        vec![asset_json(
                            "VYRO-0.8.0-windows-x64-portable.zip",
                            "http://127.0.0.1/asset-2",
                            b"older",
                            true
                        )]
                    ),
                    release_json(
                        "v0.8.10",
                        false,
                        false,
                        vec![asset_json(
                            "VYRO-0.8.10-windows-x64-portable.zip",
                            "/assets/10",
                            &bytes,
                            true
                        )]
                    ),
                ]);
                without_authorization(Reply::ok(serde_json::to_vec(&body).unwrap()), request)
            } else if request.path == "/assets/10" {
                without_authorization(Reply::ok(bytes.clone()), request)
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-public");
    let client = github_client(&server, &temp.0);
    let github = client.config().github.clone().expect("built-in GitHub source");
    assert_eq!(github.owner(), "uintptr64");
    assert_eq!(github.repository(), "Vyro");
    assert_eq!(github.releases_url(), format!("{}{}", server.base_url(), releases_path()));
    let debug = format!("{github:?}");
    assert!(!debug.to_ascii_lowercase().contains("token"), "{debug}");

    let CheckOutcome::Available(manifest) = client.check().expect("check") else {
        panic!("expected an update");
    };
    assert_eq!(manifest.version, "0.8.10");
    assert_eq!(manifest.name, "Vyro v0.8.10");
    assert!(manifest.notes.contains("test notes"));
    assert_eq!(manifest.sha256, sha256_hex(&bytes));
    assert_eq!(manifest.size, Some(bytes.len() as u64));
    assert_eq!(client.state(), UpdateState::Available);
    assert_eq!(client.available_update().map(|m| m.version), Some("0.8.10".into()));

    let first = &server.requests()[0];
    assert_eq!(first.path, releases_path());
    assert!(
        first.header("authorization").is_none(),
        "public release requests must not send Authorization"
    );
    assert_eq!(first.header("accept"), Some("application/vnd.github+json"));
    assert!(first.header("user-agent").unwrap_or("").starts_with("VYRO/"));
    assert!(
        server.requests().iter().all(|request| request.header("authorization").is_none()),
        "no GitHub request may carry an Authorization header"
    );

    let staged = client.download_and_stage(&manifest).expect("stage");
    assert_eq!(staged.version, "0.8.10");
    assert_eq!(client.state(), UpdateState::Downloaded);
    let asset_request = server
        .requests()
        .into_iter()
        .find(|request| request.path == "/assets/10")
        .expect("asset request");
    assert!(
        asset_request.header("authorization").is_none(),
        "asset download must not send Authorization"
    );
    assert_eq!(asset_request.header("accept"), Some("application/octet-stream"));
    assert_eq!(std::fs::read(staged.directory.join("vyro.exe")).unwrap(), b"new vyro binary");
    assert!(client.quit_and_install_target().is_some());
}

#[test]
fn github_errors_are_plain_statuses_without_token_messages() {
    let temp = TempDir::new("github-errors");
    for status in [401, 403, 404] {
        let server = TestServer::start(Reply::status(status));
        let client = github_client(&server, &temp.0);
        let error = client.check().unwrap_err();
        assert_eq!(error, UpdateError::Status(status));
        let message = error.to_string();
        let lower = message.to_ascii_lowercase();
        assert!(!lower.contains("token"), "{message}");
        assert!(!lower.contains("private"), "{message}");
        assert!(!lower.contains("settings > about"), "{message}");
        assert!(!lower.contains("bearer"), "{message}");
        assert_eq!(client.state(), UpdateState::Error);
        assert!(client.last_error().is_some());
        let requests = server.requests();
        assert_eq!(requests[0].path, releases_path());
        assert!(requests[0].header("authorization").is_none());
    }
}

#[test]
fn sha256sums_asset_is_used_when_the_github_asset_has_no_digest() {
    let bytes = archive();
    let sums = format!("{}  VYRO-0.8.0-windows-x64-portable.zip\n", sha256_hex(&bytes));
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([release_json(
                    "v0.8.0",
                    false,
                    false,
                    vec![
                        asset_json(
                            "VYRO-0.8.0-windows-x64-portable.zip",
                            "/assets/zip",
                            &bytes,
                            false
                        ),
                        asset_json("SHA256SUMS", "/assets/sums", sums.as_bytes(), false),
                    ],
                )]);
                without_authorization(Reply::ok(serde_json::to_vec(&body).unwrap()), request)
            } else if request.path == "/assets/sums" {
                without_authorization(Reply::ok(sums.clone().into_bytes()), request)
            } else if request.path == "/assets/zip" {
                without_authorization(Reply::ok(bytes.clone()), request)
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-sums");
    let client = github_client(&server, &temp.0);
    let CheckOutcome::Available(manifest) = client.check().expect("check") else { panic!() };
    assert_eq!(manifest.sha256, sha256_hex(&bytes));
    assert_eq!(manifest.signature, None);
    assert!(client.download_and_stage(&manifest).is_ok());
    assert_eq!(client.state(), UpdateState::Downloaded);
}

#[test]
fn asset_download_follows_redirects_without_any_authorization_header() {
    let bytes = archive();
    let cdn = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        move |request| {
            if request.path == "/cdn/archive.zip" {
                without_authorization(Reply::ok(bytes.clone()), request)
            } else {
                Reply::status(404)
            }
        }
    }));
    let cdn_url = format!("{}/cdn/archive.zip", cdn.base_url());
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([release_json(
                    "v0.8.0",
                    false,
                    false,
                    vec![asset_json(
                        "VYRO-0.8.0-windows-x64-portable.zip",
                        "/assets/1",
                        &bytes,
                        true
                    )],
                )]);
                without_authorization(Reply::ok(serde_json::to_vec(&body).unwrap()), request)
            } else if request.path == "/assets/1" {
                if request.header("authorization").is_some() {
                    return Reply::status(401);
                }
                let mut reply = Reply::status(302);
                reply.headers.push(format!("Location: {cdn_url}"));
                reply
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-redirect");
    let client = github_client(&server, &temp.0);
    assert!(client.check_for_updates(true));
    assert_eq!(client.state(), UpdateState::Downloaded);
    let api_asset = server
        .requests()
        .into_iter()
        .find(|request| request.path == "/assets/1")
        .expect("asset request");
    assert!(api_asset.header("authorization").is_none());
    assert_eq!(api_asset.header("accept"), Some("application/octet-stream"));
    let cdn_requests = cdn.requests();
    assert_eq!(cdn_requests.len(), 1);
    assert_eq!(cdn_requests[0].path, "/cdn/archive.zip");
    assert!(cdn_requests[0].header("authorization").is_none());
    assert_eq!(cdn_requests[0].header("accept"), Some("application/octet-stream"));
}

#[test]
fn unsafe_or_excessive_redirects_are_refused() {
    let bytes = archive();
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([release_json(
                    "v0.8.0",
                    false,
                    false,
                    vec![asset_json(
                        "VYRO-0.8.0-windows-x64-portable.zip",
                        "/assets/1",
                        &bytes,
                        true
                    )],
                )]);
                Reply::ok(serde_json::to_vec(&body).unwrap())
            } else if request.path == "/assets/1" {
                let mut reply = Reply::status(302);
                reply.headers.push("Location: file:///etc/passwd".into());
                reply
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-bad-redirect");
    let client = github_client(&server, &temp.0);
    let CheckOutcome::Available(manifest) = client.check().expect("check") else { panic!() };
    let error = client.download_and_stage(&manifest).unwrap_err();
    assert!(matches!(error, UpdateError::Redirect(_)), "got {error:?}");
    assert_eq!(client.state(), UpdateState::Error);
    assert!(!temp.0.join("pending.json").exists());
}

#[test]
fn tampered_asset_is_rejected_by_digest_or_size() {
    let bytes = archive();
    let mut tampered = bytes.clone();
    tampered[0] ^= 0xFF;
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        let tampered = tampered.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([release_json(
                    "v0.8.0",
                    false,
                    false,
                    vec![asset_json(
                        "VYRO-0.8.0-windows-x64-portable.zip",
                        "/assets/zip",
                        &bytes,
                        true
                    )],
                )]);
                Reply::ok(serde_json::to_vec(&body).unwrap())
            } else if request.path == "/assets/zip" {
                Reply::ok(tampered.clone())
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-tampered");
    let client = github_client(&server, &temp.0);
    let CheckOutcome::Available(manifest) = client.check().expect("check") else { panic!() };
    let error = client.download_and_stage(&manifest).unwrap_err();
    assert!(matches!(error, UpdateError::HashMismatch { .. }), "got {error:?}");
    assert_eq!(client.state(), UpdateState::Error);
    assert!(!temp.0.join("pending.json").exists());

    // Truncated download: size mismatch before hashing.
    let short = bytes[..bytes.len() / 2].to_vec();
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([release_json(
                    "v0.8.0",
                    false,
                    false,
                    vec![asset_json(
                        "VYRO-0.8.0-windows-x64-portable.zip",
                        "/assets/zip",
                        &bytes,
                        true
                    )],
                )]);
                Reply::ok(serde_json::to_vec(&body).unwrap())
            } else if request.path == "/assets/zip" {
                Reply::ok(short.clone())
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-truncated");
    let client = github_client(&server, &temp.0);
    let CheckOutcome::Available(manifest) = client.check().expect("check") else { panic!() };
    let error = client.download_and_stage(&manifest).unwrap_err();
    assert!(matches!(error, UpdateError::SizeMismatch { .. }), "got {error:?}");
}

#[test]
fn signed_manifest_is_preferred_and_wrong_or_missing_signatures_are_rejected() {
    let key = TestKey::new();
    let other = TestKey::new();
    let bytes = archive();
    let asset_name = "VYRO-0.8.0-windows-x64-portable.zip";
    let manifest = signed_manifest(
        &key,
        "0.8.0",
        &format!(
            "https://github.com/{GITHUB_OWNER}/{GITHUB_REPOSITORY}/releases/download/v0.8.0/{asset_name}"
        ),
        &bytes,
    );
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        let manifest_bytes = manifest_bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([release_json(
                    "v0.8.0",
                    false,
                    false,
                    vec![
                        asset_json(asset_name, "/assets/zip", &bytes, true),
                        asset_json(
                            "update-manifest.json",
                            "/assets/manifest",
                            &manifest_bytes,
                            true
                        ),
                    ],
                )]);
                without_authorization(Reply::ok(serde_json::to_vec(&body).unwrap()), request)
            } else if request.path == "/assets/manifest" {
                without_authorization(Reply::ok(manifest_bytes.clone()), request)
            } else if request.path == "/assets/zip" {
                without_authorization(Reply::ok(bytes.clone()), request)
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-signed");
    let github = github_config(&server).with_public_key_hex(Some(&key.public_hex())).unwrap();
    let client = UpdateClient::new(
        UpdateConfig::default()
            .with_github(github)
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("0.7.2")
            .with_staging_root(&temp.0)
            .with_timeout(Duration::from_millis(2_000)),
    );
    let CheckOutcome::Available(offered) = client.check().expect("check") else { panic!() };
    assert_eq!(offered.version, "0.8.0");
    assert!(offered.signature.is_some());
    assert_eq!(
        offered.download_url.as_deref(),
        Some(format!("{}/assets/zip", server.base_url()).as_str())
    );
    let staged = client.download_and_stage(&offered).expect("stage");
    assert_eq!(staged.version, "0.8.0");

    // Wrong key: signature does not verify.
    let github = github_config(&server).with_public_key_hex(Some(&other.public_hex())).unwrap();
    let client = UpdateClient::new(
        UpdateConfig::default()
            .with_github(github)
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("0.7.2")
            .with_staging_root(&temp.0)
            .with_timeout(Duration::from_millis(2_000)),
    );
    assert_eq!(client.check(), Err(UpdateError::Manifest(ManifestIssue::BadSignature)));

    // Key configured but release has no signed manifest asset: refuse rather than fall
    // back to an unsigned asset.
    let server_no_manifest = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([release_json(
                    "v0.8.0",
                    false,
                    false,
                    vec![asset_json(asset_name, "/assets/zip", &bytes, true)],
                )]);
                Reply::ok(serde_json::to_vec(&body).unwrap())
            } else {
                Reply::status(404)
            }
        }
    }));
    let github =
        github_config(&server_no_manifest).with_public_key_hex(Some(&key.public_hex())).unwrap();
    let client = UpdateClient::new(
        UpdateConfig::default()
            .with_github(github)
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("0.7.2")
            .with_staging_root(&temp.0),
    );
    let error = client.check().unwrap_err();
    assert!(matches!(error, UpdateError::Malformed(_)), "got {error:?}");
    assert!(error.to_string().contains("update-manifest.json"));
}

#[test]
fn older_same_and_prerelease_only_releases_are_not_available() {
    let bytes = archive();
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([
                    release_json(
                        "v0.7.2",
                        false,
                        false,
                        vec![asset_json(
                            "VYRO-0.7.2-windows-x64-portable.zip",
                            "/assets/1",
                            &bytes,
                            true
                        )]
                    ),
                    release_json("v0.9.0-rc.1", false, true, vec![]),
                    release_json("v0.9.0", true, false, vec![]),
                ]);
                Reply::ok(serde_json::to_vec(&body).unwrap())
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-not-available");
    let client = github_client(&server, &temp.0);
    assert_eq!(client.check(), Ok(CheckOutcome::NotAvailable));
    assert_eq!(client.state(), UpdateState::NotAvailable);
    assert!(client.available_update().is_none());
    assert!(!client.check_for_updates(true));
}

#[test]
fn signed_manifest_for_a_different_product_or_version_is_rejected() {
    let key = TestKey::new();
    let bytes = archive();
    let asset_name = "VYRO-0.8.0-windows-x64-portable.zip";
    let mut manifest: UpdateManifest = signed_manifest(
        &key,
        "0.8.0",
        &format!(
            "https://github.com/{GITHUB_OWNER}/{GITHUB_REPOSITORY}/releases/download/v0.8.0/{asset_name}"
        ),
        &bytes,
    );
    manifest.product = "other".into();
    key.sign(&mut manifest);
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let server = TestServer::start_with(Arc::new({
        let bytes = bytes.clone();
        let manifest_bytes = manifest_bytes.clone();
        move |request| {
            if request.path == releases_path() {
                let body = json!([release_json(
                    "v0.8.0",
                    false,
                    false,
                    vec![
                        asset_json(asset_name, "/assets/zip", &bytes, true),
                        asset_json(
                            "update-manifest.json",
                            "/assets/manifest",
                            &manifest_bytes,
                            true
                        ),
                    ],
                )]);
                Reply::ok(serde_json::to_vec(&body).unwrap())
            } else if request.path == "/assets/manifest" {
                Reply::ok(manifest_bytes.clone())
            } else {
                Reply::status(404)
            }
        }
    }));
    let temp = TempDir::new("github-wrong-product");
    let github = github_config(&server).with_public_key_hex(Some(&key.public_hex())).unwrap();
    let client = UpdateClient::new(
        UpdateConfig::default()
            .with_github(github)
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("0.7.2")
            .with_staging_root(&temp.0),
    );
    let error = client.check().unwrap_err();
    assert!(
        matches!(error, UpdateError::Manifest(ManifestIssue::WrongProduct { .. })),
        "got {error:?}"
    );
    let _ = PRODUCT;
}

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn set_env(name: &str, value: Option<&str>) {
    // SAFETY: environment mutation is serialised by ENV_LOCK in this test binary.
    unsafe {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

#[test]
fn packaged_environment_defaults_to_public_github_source_without_a_token() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let names = [
        "YTMD_PACKAGED",
        "YTMD_DISABLE_UPDATES",
        "YTMD_UPDATE_FEED_URL",
        "YTMD_UPDATE_PUBLIC_KEY",
        "VYRO_GITHUB_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
    ];
    let saved: Vec<(&str, Option<String>)> =
        names.iter().map(|name| (*name, std::env::var(name).ok())).collect();
    set_env("YTMD_PACKAGED", Some("1"));
    set_env("YTMD_DISABLE_UPDATES", None);
    set_env("YTMD_UPDATE_FEED_URL", None);
    set_env("YTMD_UPDATE_PUBLIC_KEY", None);
    // Stray environment tokens must be ignored entirely: the public repo needs none.
    set_env("VYRO_GITHUB_TOKEN", Some("env_token_must_not_be_sent"));
    set_env("GH_TOKEN", Some("env_token_must_not_be_sent"));
    set_env("GITHUB_TOKEN", Some("env_token_must_not_be_sent"));

    let config = UpdateConfig::from_environment().with_platform("win32", "x64");
    let github = config.github.as_ref().expect("packaged build gets GitHub source");
    assert_eq!(github.owner(), "uintptr64");
    assert_eq!(github.repository(), "Vyro");
    assert_eq!(
        github.releases_url(),
        "https://api.github.com/repos/uintptr64/Vyro/releases?per_page=30"
    );
    assert!(config.feed.is_none());
    assert_eq!(config.disabled_reason(), None);

    // The packaged config talks to a fake server with no Authorization header even when
    // the legacy token environment variables are set.
    let server = TestServer::start_with(Arc::new(|request| {
        if request.path == releases_path() && request.header("authorization").is_none() {
            Reply::ok("[]")
        } else {
            Reply::status(401)
        }
    }));
    let temp = TempDir::new("github-env-public");
    let mut live = UpdateConfig::from_environment()
        .with_platform("win32", "x64")
        .with_current_version("0.7.2")
        .with_staging_root(&temp.0);
    live.github = live.github.map(|github| github.with_api_base(server.base_url()).unwrap());
    let client = UpdateClient::new(live);
    assert_eq!(client.check(), Ok(CheckOutcome::NotAvailable));
    assert!(server.requests()[0].header("authorization").is_none());

    set_env("YTMD_DISABLE_UPDATES", Some("1"));
    let disabled = UpdateConfig::from_environment().with_platform("win32", "x64");
    assert_eq!(disabled.disabled_reason(), Some(ytm_update::DisabledReason::BuildDisabled));

    // The explicit signed feed still wins when configured.
    set_env("YTMD_DISABLE_UPDATES", None);
    set_env("YTMD_UPDATE_FEED_URL", Some("https://updates.example.test/vyro"));
    set_env("YTMD_UPDATE_PUBLIC_KEY", Some(&"11".repeat(32)));
    let feed = UpdateConfig::from_environment().with_platform("win32", "x64");
    assert!(feed.feed.is_some());
    assert!(feed.github.is_none());
    assert_eq!(feed.disabled_reason(), None);

    for (name, value) in saved {
        set_env(name, value.as_deref());
    }
}
