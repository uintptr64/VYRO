//! The update flow end to end against a local feed: not-configured default, feed URL shape,
//! check, signed download, verification failures, downgrade rejection, archive traversal,
//! timeout, changelog fallback and the staged install target.

mod support;

use std::sync::Arc;
use std::time::Duration;

use support::{Reply, TempDir, TestKey, TestServer, build_zip, signed_manifest};
use ytm_update::{
    ArchiveError, CheckOutcome, DisabledReason, FeedConfig, ManifestIssue, PRODUCT, UpdateClient,
    UpdateConfig, UpdateError, UpdateManifest, UpdateState,
};

/// An archive holding one executable-ish file and one resource.
fn release_archive() -> Vec<u8> {
    build_zip(&[
        ("vyro.exe", b"new binary" as &[u8], true),
        ("resources/app.json", b"{\"version\":\"2.2.0\"}", true),
    ])
}

fn feed_for(server: &TestServer, key: &TestKey) -> FeedConfig {
    FeedConfig::new(server.base_url(), Some(&key.public_hex())).expect("feed config")
}

fn client_with(server: &TestServer, key: &TestKey, staging: &std::path::Path) -> UpdateClient {
    UpdateClient::new(
        UpdateConfig::default()
            .with_feed(feed_for(server, key))
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("2.1.0")
            .with_staging_root(staging)
            .with_timeout(Duration::from_millis(2_000)),
    )
}

/// A feed server that routes by path: manifest on the feed URL, archive on `/asset.zip`.
fn feed_server(manifest_json: Vec<u8>, archive: Vec<u8>) -> TestServer {
    TestServer::start_with(Arc::new(move |request| {
        if request.path.ends_with("/asset.zip") {
            Reply::ok(archive.clone())
        } else if request.path.contains("/win32/") {
            // Changelog request: not served here unless a test asks; a 204 is the F338 fallback.
            Reply::status(204)
        } else {
            Reply::ok(manifest_json.clone())
        }
    }))
}

#[test]
fn f333_a_default_build_reports_updates_not_configured_and_makes_no_requests() {
    let server = TestServer::start(Reply::ok("{}"));
    // Point the feed at the test server only to prove nothing calls it; the default config
    // has no feed at all.
    let client = UpdateClient::new(
        UpdateConfig::default()
            .with_feed(FeedConfig::new(server.base_url(), None).expect("feed"))
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("2.1.0"),
    );
    assert_eq!(client.disabled_reason(), Some(DisabledReason::NoFeed));
    assert_eq!(client.disabled_reason().unwrap().to_string(), "updates not configured");
    assert!(!client.updater().is_enabled());
    assert!(client.updater().flags().disabled);
    assert_eq!(client.check(), Err(UpdateError::Disabled(DisabledReason::NoFeed)));
    assert!(!client.check_for_updates(true));
    assert!(!client.check_for_updates(false));
    assert_eq!(client.state(), UpdateState::Idle, "disabled check must not enter error state");
    assert_eq!(client.startup_gate(), ytm_update::StartupGate::Continue);
    assert!(client.quit_and_install_target().is_none());
    let changelog = client.fetch_changelog("2.0.0");
    assert_eq!(changelog.notes, "# Unable to load release notes");
    assert_eq!(
        server.requests().len(),
        0,
        "a disabled updater must not touch the network for check, startup, changelog or install"
    );

    // The plain default, with no environment at all: same answer.
    let client = UpdateClient::new(UpdateConfig::default());
    assert_eq!(client.disabled_reason().unwrap().to_string(), "updates not configured");
    assert_eq!(client.feed_url(), None);
    assert_eq!(client.state(), UpdateState::Idle);
}

#[test]
fn f334_the_feed_url_uses_the_original_path_shape_on_our_own_host() {
    let key = TestKey::new();
    let server = TestServer::start(Reply::status(204));
    let client = client_with(&server, &key, &TempDir::new("url").0);
    assert_eq!(
        client.feed_url().as_deref(),
        Some(format!("{}/win32-x64/2.1.0", server.base_url()).as_str())
    );
    assert_eq!(client.check(), Ok(CheckOutcome::NotAvailable));
    assert_eq!(server.requests()[0].path, "/win32-x64/2.1.0");
    assert_eq!(client.state(), UpdateState::NotAvailable);
    assert!(client.updater().flags().not_available);
}

#[test]
fn f336_a_check_finds_an_available_update_without_downloading_it() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let manifest_json = serde_json::to_vec(&manifest).unwrap();
    let server = feed_server(manifest_json, archive);
    let temp = TempDir::new("available");
    let client = client_with(&server, &key, &temp.0);

    let outcome = client.check().expect("check");
    let CheckOutcome::Available(offered) = outcome else { panic!("expected an update") };
    assert_eq!(offered.version, "2.2.0");
    assert_eq!(client.state(), UpdateState::Available);
    assert!(client.updater().flags().available);
    assert!(!client.quit_and_install_target().is_some());
    // Only the feed URL was requested: nothing downloaded yet.
    assert_eq!(server.requests().len(), 1);
    assert!(server.requests()[0].path.ends_with("/win32-x64/2.1.0"));
}

#[test]
fn feed_redirects_are_rejected_instead_of_followed() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let manifest_json = serde_json::to_vec(&manifest).unwrap();
    let server = TestServer::start_with(Arc::new(move |request| {
        if request.path == "/redirected" {
            Reply::ok(manifest_json.clone())
        } else {
            let mut reply = Reply::status(302);
            reply.headers.push("Location: /redirected".to_owned());
            reply
        }
    }));
    let temp = TempDir::new("redirect");
    let client = client_with(&server, &key, &temp.0);
    let error = client.check().unwrap_err();
    assert_eq!(error, UpdateError::Status(302), "redirect must not be followed");
    assert_eq!(server.requests().len(), 1, "redirect target must not be requested");
}

#[test]
fn f336_check_for_updates_true_downloads_stages_and_returns_true() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let manifest_json = serde_json::to_vec(&manifest).unwrap();
    let server = feed_server(manifest_json, archive);
    let temp = TempDir::new("wait-true");
    let client = client_with(&server, &key, &temp.0);

    assert!(client.check_for_updates(true));
    assert_eq!(client.state(), UpdateState::Downloaded);
    assert!(client.updater().flags().downloaded);
    assert!(!client.updater().flags().available);

    // F337: the staged target is the extracted directory plus the manifest.
    let staged = client.quit_and_install_target().expect("staged target");
    assert_eq!(staged.version, "2.2.0");
    assert_eq!(staged.manifest.version, "2.2.0");
    assert!(staged.directory.starts_with(&temp.0));
    assert_eq!(std::fs::read(staged.directory.join("vyro.exe")).unwrap(), b"new binary");
    assert_eq!(
        std::fs::read(staged.directory.join("resources/app.json")).unwrap(),
        b"{\"version\":\"2.2.0\"}"
    );
    assert!(temp.0.join("pending.json").exists());
}

#[test]
fn f336_check_for_updates_returns_false_on_not_available_and_on_error() {
    let key = TestKey::new();
    let temp = TempDir::new("wait-false");

    // 204 → not available.
    let server = TestServer::start(Reply::status(204));
    let client = client_with(&server, &key, &temp.0);
    assert!(!client.check_for_updates(true));
    assert_eq!(client.state(), UpdateState::NotAvailable);
    assert!(client.updater().flags().not_available);

    // 500 → error.
    let server = TestServer::start(Reply::status(500));
    let client = client_with(&server, &key, &temp.0);
    assert!(!client.check_for_updates(true));
    assert_eq!(client.state(), UpdateState::Error);
    assert!(client.updater().flags().errored);
}

#[test]
fn check_for_updates_false_returns_immediately_and_runs_in_the_background() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("wait-false-async");
    let client = client_with(&server, &key, &temp.0);
    assert!(!client.check_for_updates(false), "the non-waiting form always returns false");
    // It does work in the background; wait for the stage to appear.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while client.state() != UpdateState::Downloaded && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client.state(), UpdateState::Downloaded);
}

#[test]
fn an_unsigned_manifest_is_rejected_and_the_state_is_error() {
    let key = TestKey::new();
    let archive = release_archive();
    let mut manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    manifest.signature = None;
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("unsigned");
    let client = client_with(&server, &key, &temp.0);
    assert_eq!(client.check(), Err(UpdateError::Manifest(ManifestIssue::Unsigned)));
    assert_eq!(client.state(), UpdateState::Error);
    assert!(client.updater().flags().errored);
    assert!(!client.check_for_updates(true));
}

#[test]
fn a_manifest_signed_with_a_different_key_is_rejected() {
    let key = TestKey::new();
    let other = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&other, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("wrong-key");
    let client = client_with(&server, &key, &temp.0);
    assert_eq!(client.check(), Err(UpdateError::Manifest(ManifestIssue::BadSignature)));
    assert_eq!(client.state(), UpdateState::Error);
}

#[test]
fn a_manifest_for_another_product_is_rejected() {
    let key = TestKey::new();
    let archive = release_archive();
    let mut manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    manifest.product = "some-other-app".into();
    key.sign(&mut manifest);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("product");
    let client = client_with(&server, &key, &temp.0);
    let error = client.check().unwrap_err();
    assert_eq!(
        error,
        UpdateError::Manifest(ManifestIssue::WrongProduct { found: "some-other-app".into() })
    );
    assert_eq!(client.state(), UpdateState::Error);
}

#[test]
fn a_downgrade_manifest_is_rejected() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.0.9", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("downgrade");
    let client = client_with(&server, &key, &temp.0);
    let error = client.check().unwrap_err();
    assert!(matches!(error, UpdateError::NotNewer { .. }), "got {error:?}");
    assert_eq!(client.state(), UpdateState::Error);

    // And download_and_stage refuses a downgrade even if handed a valid signed manifest.
    let error = client.download_and_stage(&manifest).unwrap_err();
    assert!(matches!(error, UpdateError::NotNewer { .. }), "got {error:?}");
}

#[test]
fn a_same_version_manifest_is_rejected_too() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.1.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("same-version");
    let client = client_with(&server, &key, &temp.0);
    assert!(matches!(client.check(), Err(UpdateError::NotNewer { .. })));
}

#[test]
fn a_tampered_download_is_rejected_by_the_digest() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let mut tampered = archive.clone();
    // Same length, different bytes: only the SHA-256 can catch this.
    let position = tampered
        .windows(b"new binary".len())
        .position(|window| window == b"new binary")
        .unwrap_or(0);
    tampered[position] = b'X';
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), tampered);
    let temp = TempDir::new("tampered");
    let client = client_with(&server, &key, &temp.0);
    let outcome = client.check().expect("manifest itself is fine");
    let CheckOutcome::Available(manifest) = outcome else { panic!("expected available") };
    let error = client.download_and_stage(&manifest).unwrap_err();
    assert!(matches!(error, UpdateError::HashMismatch { .. }), "got {error:?}");
    assert_eq!(client.state(), UpdateState::Error);
    // Nothing staged.
    assert!(!temp.0.join("pending.json").exists());
    let staged_dirs: Vec<_> = std::fs::read_dir(&temp.0)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("ytm-update-"))
        .collect();
    assert!(staged_dirs.is_empty(), "a rejected download must not leave a staging directory");
}

#[test]
fn a_truncated_download_is_rejected_by_size() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server =
        feed_server(serde_json::to_vec(&manifest).unwrap(), archive[..archive.len() / 2].to_vec());
    let temp = TempDir::new("truncated");
    let client = client_with(&server, &key, &temp.0);
    let CheckOutcome::Available(manifest) = client.check().expect("check") else { panic!() };
    let error = client.download_and_stage(&manifest).unwrap_err();
    assert!(matches!(error, UpdateError::SizeMismatch { .. }), "got {error:?}");
    assert!(!temp.0.join("pending.json").exists());
}

#[test]
fn a_signed_archive_with_a_traversal_entry_is_rejected_before_extraction() {
    let key = TestKey::new();
    let archive = build_zip(&[
        ("vyro.exe", b"new binary" as &[u8], false),
        ("../escaped.txt", b"owned", false),
    ]);
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("traversal");
    let client = client_with(&server, &key, &temp.0);
    let CheckOutcome::Available(manifest) = client.check().expect("check") else { panic!() };
    let error = client.download_and_stage(&manifest).unwrap_err();
    assert!(matches!(error, UpdateError::Archive(ArchiveError::PathTraversal(_))), "got {error:?}");
    assert_eq!(client.state(), UpdateState::Error);
    assert!(!temp.0.join("escaped.txt").exists());
    assert!(!temp.0.join("pending.json").exists());
    assert!(!temp.0.join("ytm-update-2.2.0").exists());
}

#[test]
fn a_signed_archive_with_a_symlink_is_rejected() {
    let key = TestKey::new();
    let mut archive = build_zip(&[("link", b"/etc/passwd" as &[u8], false)]);
    let cd =
        archive.windows(4).position(|window| window == b"PK\x01\x02").expect("central directory");
    let mode: u32 = 0o120777 << 16;
    archive[cd + 38..cd + 42].copy_from_slice(&mode.to_le_bytes());
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("symlink");
    let client = client_with(&server, &key, &temp.0);
    let CheckOutcome::Available(manifest) = client.check().expect("check") else { panic!() };
    let error = client.download_and_stage(&manifest).unwrap_err();
    assert!(matches!(error, UpdateError::Archive(ArchiveError::Symlink(_))), "got {error:?}");
}

#[test]
fn a_malformed_manifest_or_feed_response_is_an_error() {
    let key = TestKey::new();
    let temp = TempDir::new("malformed");

    let server = TestServer::start(Reply::ok("{not json"));
    let client = client_with(&server, &key, &temp.0);
    assert!(matches!(client.check(), Err(UpdateError::Malformed(_))));
    assert_eq!(client.state(), UpdateState::Error);

    // Valid JSON, missing the required fields.
    let server = TestServer::start(Reply::ok("{\"name\":\"2.2.0\"}"));
    let client = client_with(&server, &key, &temp.0);
    assert!(matches!(client.check(), Err(UpdateError::Malformed(_))));

    // An unexpected status.
    let server = TestServer::start(Reply::status(404));
    let client = client_with(&server, &key, &temp.0);
    assert_eq!(client.check(), Err(UpdateError::Status(404)));
}

#[test]
fn a_hanging_feed_times_out() {
    let key = TestKey::new();
    let server = TestServer::start(Reply::hanging());
    let temp = TempDir::new("timeout");
    let client = UpdateClient::new(
        UpdateConfig::default()
            .with_feed(feed_for(&server, &key))
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_staging_root(&temp.0)
            .with_timeout(Duration::from_millis(250)),
    );
    let started = std::time::Instant::now();
    assert_eq!(client.check(), Err(UpdateError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(client.state(), UpdateState::Error);
}

#[test]
fn a_hanging_asset_download_times_out_and_enters_error() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let manifest_json = serde_json::to_vec(&manifest).unwrap();
    let server = TestServer::start_with(Arc::new(move |request| {
        if request.path.ends_with("/asset.zip") {
            Reply::hanging()
        } else if request.path.contains("/win32/") {
            Reply::status(204)
        } else {
            Reply::ok(manifest_json.clone())
        }
    }));
    let temp = TempDir::new("download-timeout");
    let client = UpdateClient::new(
        UpdateConfig::default()
            .with_feed(feed_for(&server, &key))
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("2.1.0")
            .with_staging_root(&temp.0)
            .with_timeout(Duration::from_millis(250)),
    );
    let started = std::time::Instant::now();
    assert!(!client.check_for_updates(true));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(client.state(), UpdateState::Error);
    assert_eq!(client.last_error(), Some(UpdateError::Timeout));
    assert!(!temp.0.join("pending.json").exists());
}

#[test]
fn f338_the_changelog_is_fetched_and_falls_back_on_every_failure() {
    let key = TestKey::new();
    let temp = TempDir::new("changelog");
    let previous = "2.0.10";

    // Served notes.
    let server = TestServer::start_with(Arc::new(|request| {
        if request.path.ends_with("/win32/2.0.10") {
            Reply::ok("{\"name\":\"2.2.0\",\"notes\":\"## Fixes\\n- things\"}")
        } else {
            Reply::status(204)
        }
    }));
    let client = client_with(&server, &key, &temp.0);
    let changelog = client.fetch_changelog(previous);
    assert_eq!(changelog.name, "2.2.0");
    assert_eq!(changelog.notes, "## Fixes\n- things");
    // The F338 quirk: always the win32 segment and the previous version.
    assert_eq!(server.requests()[0].path, format!("/win32/{previous}"));

    // 204 → fallback.
    let server = TestServer::start(Reply::status(204));
    let client = client_with(&server, &key, &temp.0);
    let fallback = client.fetch_changelog(previous);
    assert_eq!(fallback.name, "2.1.0");
    assert_eq!(fallback.notes, "# Unable to load release notes");

    // Non-OK → fallback.
    let server = TestServer::start(Reply::status(500));
    let client = client_with(&server, &key, &temp.0);
    assert_eq!(client.fetch_changelog(previous).notes, "# Unable to load release notes");

    // Garbage JSON → fallback.
    let server = TestServer::start_with(Arc::new(|_| Reply::ok("not json")));
    let client = client_with(&server, &key, &temp.0);
    assert_eq!(client.fetch_changelog(previous).notes, "# Unable to load release notes");

    // No feed at all → fallback, and no request can be made.
    let client = UpdateClient::new(UpdateConfig::default());
    let fallback = client.fetch_changelog(previous);
    assert_eq!(fallback.name, client.config().current_version);
    assert_eq!(fallback.notes, "# Unable to load release notes");
}

#[test]
fn realistic_large_changelog_with_escaped_newlines_is_served() {
    let key = TestKey::new();
    let temp = TempDir::new("changelog-realistic");
    let notes = format!("## Changes\n{}", "- fixed \"a\" bug\n".repeat(4000));
    assert!((60_000..ytm_update::MAX_CHANGELOG_NOTES_BYTES).contains(&notes.len()));
    let body =
        serde_json::to_string(&serde_json::json!({"name": "2.2.0", "notes": notes})).unwrap();
    let server = TestServer::start(Reply::ok(body));
    let client = client_with(&server, &key, &temp.0);
    let changelog = client.fetch_changelog("2.0.10");
    assert_eq!(changelog.name, "2.2.0");
    assert_eq!(changelog.notes, notes);
}

#[test]
fn oversized_changelog_fields_fall_back_without_rendering() {
    let key = TestKey::new();
    let temp = TempDir::new("changelog-big");
    let huge = format!("{{\"name\":\"2.2.0\",\"notes\":\"{}\"}}", "x".repeat(300 * 1024));
    let server = TestServer::start_with(Arc::new(move |_| Reply::ok(huge.clone())));
    let client = client_with(&server, &key, &temp.0);
    let changelog = client.fetch_changelog("2.0.10");
    assert_eq!(changelog.notes, "# Unable to load release notes");

    let huge_name = format!("{{\"name\":\"{}\",\"notes\":\"ok\"}}", "n".repeat(300));
    let server = TestServer::start_with(Arc::new(move |_| Reply::ok(huge_name.clone())));
    let client = client_with(&server, &key, &temp.0);
    assert_eq!(client.fetch_changelog("2.0.10").notes, "# Unable to load release notes");
}

#[test]
fn f337_a_tampered_pending_marker_is_not_trusted() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("marker");
    let client = client_with(&server, &key, &temp.0);
    assert!(client.check_for_updates(true));
    assert!(client.quit_and_install_target().is_some());

    // Edit the marker after staging to point somewhere else / change the version.
    let marker_path = temp.0.join("pending.json");
    let mut marker: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
    marker["version"] = serde_json::json!("9.9.9");
    std::fs::write(&marker_path, serde_json::to_vec(&marker).unwrap()).unwrap();
    assert!(
        client.quit_and_install_target().is_none(),
        "a marker edited on disk must not be trusted"
    );
}

#[test]
fn a_staged_update_is_readable_only_from_the_downloaded_state() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("state");
    let client = client_with(&server, &key, &temp.0);
    assert!(client.quit_and_install_target().is_none());
    assert_eq!(client.state(), UpdateState::Idle);
    let _ = client.check().expect("available");
    assert!(client.quit_and_install_target().is_none(), "Available is not Downloaded");
    let CheckOutcome::Available(manifest) = client.check().expect("available") else { panic!() };
    client.download_and_stage(&manifest).expect("stage");
    assert!(client.quit_and_install_target().is_some());
}

#[test]
fn an_absolute_asset_url_in_the_manifest_is_followed_but_a_relative_one_joins_the_feed() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("relative");
    let client = client_with(&server, &key, &temp.0);
    assert!(client.check_for_updates(true));
    let paths: Vec<String> = server.requests().into_iter().map(|request| request.path).collect();
    assert!(paths.iter().any(|path| path.ends_with("/asset.zip")), "paths: {paths:?}");
    // The join is relative to the feed base, so the path keeps the base's path prefix.
    assert!(paths.iter().any(|path| path == "/asset.zip"));
}

#[test]
fn the_manifest_type_defaults_optional_fields_and_serializes_for_the_marker() {
    // A minimal manifest JSON as a release script would write it.
    let json = format!(
        r#"{{"version":"2.2.0","url":"asset.zip","sha256":"{}","product":"{PRODUCT}","signature":"{}"}}"#,
        "ab".repeat(32),
        "cd".repeat(64)
    );
    let manifest: UpdateManifest = serde_json::from_str(&json).expect("parse");
    assert_eq!(manifest.name, "");
    assert_eq!(manifest.notes, "");
    assert_eq!(manifest.pub_date, "");
    assert_eq!(manifest.size, None);
    let round = serde_json::to_string(&manifest).unwrap();
    let again: UpdateManifest = serde_json::from_str(&round).unwrap();
    assert_eq!(again, manifest);
}

#[test]
fn a_pending_marker_pointing_outside_the_staging_root_is_rejected() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("marker-outside");
    let client = client_with(&server, &key, &temp.0);
    assert!(client.check_for_updates(true));

    let outside = TempDir::new("marker-outside-target");
    std::fs::write(outside.0.join("vyro.exe"), b"attacker binary").unwrap();
    let marker_path = temp.0.join("pending.json");
    let mut marker: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
    marker["directory"] = serde_json::json!(outside.0.to_string_lossy());
    std::fs::write(&marker_path, serde_json::to_vec(&marker).unwrap()).unwrap();
    assert!(
        client.quit_and_install_target().is_none(),
        "a marker whose directory escapes the staging root must not be trusted"
    );

    // A marker for an older version than the running build is rejected as a downgrade,
    // even if it still carries a valid signature for that older release.
    let old_archive = release_archive();
    let old_manifest = signed_manifest(&key, "2.1.0", "asset.zip", &old_archive);
    let old_dir = temp.0.join("ytm-update-2.1.0");
    std::fs::create_dir_all(&old_dir).unwrap();
    let old_marker = serde_json::json!({
        "version": "2.1.0",
        "directory": old_dir.to_string_lossy(),
        "manifest": old_manifest,
    });
    std::fs::write(&marker_path, serde_json::to_vec(&old_marker).unwrap()).unwrap();
    assert!(client.quit_and_install_target().is_none());
}

#[test]
fn a_version_with_path_or_control_characters_is_rejected() {
    for hostile in ["2.2.0-a/b", "2.2.0-a\\b", "2.2.0-\n", "2.2.0-a b", "02.2.0"] {
        assert!(ytm_update::Version::parse(hostile).is_err(), "{hostile:?} must be rejected");
    }
}

#[test]
fn f012_startup_gate_does_nothing_without_a_feed_and_stages_when_configured() {
    // Default build: no feed/key, no network, continue to the main window.
    let default_client = UpdateClient::new(UpdateConfig::default());
    assert_eq!(default_client.startup_gate(), ytm_update::StartupGate::Continue);
    assert_eq!(default_client.state(), UpdateState::Idle);
    assert_eq!(
        default_client.quit_and_install().unwrap_err(),
        UpdateError::Disabled(DisabledReason::NoFeed)
    );

    // A feed without a key is still not configured and makes no requests.
    let server = TestServer::start(Reply::ok("{}"));
    let untrusted = UpdateClient::new(
        UpdateConfig::default()
            .with_feed(FeedConfig::new(server.base_url(), None).expect("feed"))
            .with_packaged(true)
            .with_platform("win32", "x64")
            .with_current_version("2.1.0"),
    );
    assert_eq!(untrusted.startup_gate(), ytm_update::StartupGate::Continue);
    assert_eq!(server.requests().len(), 0);

    // An enabled build with a newer signed update quits to install before the main window.
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let update_server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let temp = TempDir::new("gate");
    let client = client_with(&update_server, &key, &temp.0);
    match client.startup_gate() {
        ytm_update::StartupGate::QuitAndInstall(staged) => {
            assert_eq!(staged.version, "2.2.0");
            assert!(staged.directory.is_dir());
        }
        other => panic!("expected QuitAndInstall, got {other:?}"),
    }
    assert_eq!(client.state(), UpdateState::Downloaded);

    // Nothing newer: continue without downloading.
    let idle_key = TestKey::new();
    let idle_server = TestServer::start(Reply::status(204));
    let idle_temp = TempDir::new("gate-idle");
    let idle = client_with(&idle_server, &idle_key, &idle_temp.0);
    assert_eq!(idle.startup_gate(), ytm_update::StartupGate::Continue);
    assert_eq!(idle.state(), UpdateState::NotAvailable);
}

#[test]
fn f337_quit_and_install_replaces_files_and_clears_the_staging_marker() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let staging = TempDir::new("install-stage");
    let install = TempDir::new("install-root");
    std::fs::write(install.0.join("vyro.exe"), b"old binary").unwrap();
    std::fs::create_dir_all(install.0.join("resources")).unwrap();
    std::fs::write(install.0.join("resources/app.json"), b"{\"version\":\"2.1.0\"}").unwrap();
    std::fs::write(install.0.join("keep.txt"), b"unrelated").unwrap();

    let config = UpdateConfig::default()
        .with_feed(feed_for(&server, &key))
        .with_packaged(true)
        .with_platform("win32", "x64")
        .with_current_version("2.1.0")
        .with_staging_root(staging.0.clone())
        .with_install_root(install.0.clone())
        .with_timeout(Duration::from_millis(2_000));
    let client = UpdateClient::new(config);
    assert_eq!(client.quit_and_install().unwrap_err(), UpdateError::NoStagedUpdate);
    assert!(client.check_for_updates(true));
    let installed = client.quit_and_install().expect("install staged update");
    assert_eq!(installed.version, "2.2.0");
    assert_eq!(installed.install_dir, install.0);
    assert_eq!(installed.files_replaced, 2);
    assert_eq!(installed.bytes_written, b"new binary".len() as u64 + 19);
    assert_eq!(std::fs::read(install.0.join("vyro.exe")).unwrap(), b"new binary");
    assert_eq!(
        std::fs::read(install.0.join("resources/app.json")).unwrap(),
        b"{\"version\":\"2.2.0\"}"
    );
    assert_eq!(std::fs::read(install.0.join("keep.txt")).unwrap(), b"unrelated");
    assert!(!staging.0.join("pending.json").exists(), "pending marker must be cleared");
    assert_eq!(client.state(), UpdateState::Idle);
    assert!(client.quit_and_install_target().is_none());
    assert_eq!(client.quit_and_install().unwrap_err(), UpdateError::NoStagedUpdate);
}

#[test]
fn f337_install_needs_an_install_root_and_rejects_a_missing_staged_directory() {
    let key = TestKey::new();
    let archive = release_archive();
    let manifest = signed_manifest(&key, "2.2.0", "asset.zip", &archive);
    let server = feed_server(serde_json::to_vec(&manifest).unwrap(), archive);
    let staging = TempDir::new("no-install-root");
    let client = client_with(&server, &key, &staging.0);
    assert!(client.check_for_updates(true));
    assert_eq!(client.quit_and_install().unwrap_err(), UpdateError::NoInstallRoot);
    // The staged marker survives a failed install so a retry can still use it.
    assert!(staging.0.join("pending.json").exists());
    assert!(client.quit_and_install_target().is_some());

    let target = TempDir::new("missing-stage-dir");
    assert!(matches!(
        ytm_update::apply_staged_update_files(&target.0.join("does-not-exist"), &target.0),
        Err(UpdateError::Io(_))
    ));
}
