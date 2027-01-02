//! App-level public GitHub Releases update flow: unauthenticated check, background
//! download, apply on quit or on "Restart now", no update loop, and failure paths that
//! keep the app running with a visible state.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    FakeHost, RecordingSink, RecordingWindowBackend, TempDir, TestApi, TestPlayer, wait_until,
};
use ytm_api::MusicApi;
use ytm_app::controller::HostControl;
use ytm_app::driver::AppDriver;
use ytm_app::runtime::{Runtime, RuntimeConfig};
use ytm_app::services::ServiceOptions;
use ytm_app::session::SessionSink;
use ytm_app::{ThreadTaskRunner, UiChannel};
use ytm_companion::CompanionConfig;
use ytm_core::PlayerBackend;
use ytm_state::StateStore;
use ytm_store::SettingsStore;
use ytm_ui::UiEvent;
use ytm_ui::windows::model::UpdateViewState;
use ytm_update::{
    GITHUB_OWNER, GITHUB_REPOSITORY, GitHubConfig, UpdateConfig, manifest::sha256_hex,
};

const WAIT: Duration = Duration::from_secs(8);
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        directory.extend_from_slice(b"PK\x01\x02");
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&crc.to_le_bytes());
        directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u32.to_le_bytes());
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&directory);
    let cd_size = directory.len() as u32;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

type RecordedRequests = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

struct FakeGitHub {
    base_url: String,
    requests: RecordedRequests,
}

impl FakeGitHub {
    fn start(archive: Vec<u8>, release_version: &str) -> Self {
        Self::start_inner(archive, release_version, 200)
    }

    fn with_asset_status(archive: Vec<u8>, release_version: &str, asset_status: u16) -> Self {
        Self::start_inner(archive, release_version, asset_status)
    }

    fn with_release_delay(archive: Vec<u8>, release_version: &str, delay: Duration) -> Self {
        Self::start_inner_with_delay(archive, release_version, 200, delay)
    }

    fn start_inner(archive: Vec<u8>, release_version: &str, asset_status: u16) -> Self {
        Self::start_inner_with_delay(archive, release_version, asset_status, Duration::ZERO)
    }

    fn start_inner_with_delay(
        archive: Vec<u8>,
        release_version: &str,
        asset_status: u16,
        release_delay: Duration,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let asset_name = format!("VYRO-{release_version}-windows-x64-portable.zip");
        let digest = sha256_hex(&archive);
        let tag = format!("v{release_version}");
        let release = serde_json::json!([{
            "tag_name": tag,
            "name": format!("Vyro {release_version}"),
            "body": format!("## Vyro {release_version}\n- GitHub update flow"),
            "draft": false,
            "prerelease": false,
            "published_at": "2026-12-30T00:00:00Z",
            "assets": [{
                "name": asset_name,
                "browser_download_url": format!("https://github.com/{GITHUB_OWNER}/{GITHUB_REPOSITORY}/releases/download/{tag}/{asset_name}"),
                "url": "/assets/zip",
                "size": archive.len(),
                "digest": format!("sha256:{digest}"),
            }]
        }]);
        let release_bytes = serde_json::to_vec(&release).unwrap();
        std::thread::spawn(move || {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let release_bytes = release_bytes.clone();
                        let archive = archive.clone();
                        let recorded = Arc::clone(&recorded);
                        std::thread::spawn(move || {
                            serve(
                                stream,
                                &release_bytes,
                                &archive,
                                asset_status,
                                release_delay,
                                recorded,
                            )
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { base_url: format!("http://127.0.0.1:{port}"), requests }
    }
}

fn serve(
    mut stream: TcpStream,
    release_bytes: &[u8],
    archive: &[u8],
    asset_status: u16,
    release_delay: Duration,
    recorded: RecordedRequests,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(clone) = stream.try_clone() else { return };
    let mut reader = BufReader::new(clone);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let path = request_line.split_whitespace().nth(1).unwrap_or("").to_owned();
    if let Ok(mut recorded) = recorded.lock() {
        recorded.push((path.clone(), headers.clone()));
    }
    let authorized = headers.iter().any(|(name, _)| name == "authorization");
    let expected_releases =
        format!("/repos/{GITHUB_OWNER}/{GITHUB_REPOSITORY}/releases?per_page=30");
    let (status, body): (u16, Vec<u8>) = if path == expected_releases {
        if authorized { (401, Vec::new()) } else { (200, release_bytes.to_vec()) }
    } else if path == "/assets/zip" {
        if authorized {
            (401, Vec::new())
        } else if asset_status == 200 {
            (200, archive.to_vec())
        } else {
            (asset_status, Vec::new())
        }
    } else {
        (404, Vec::new())
    };
    if path == expected_releases && !release_delay.is_zero() {
        std::thread::sleep(release_delay);
    }
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

struct Fixture {
    _dir: TempDir,
    runtime: Arc<Runtime>,
    driver: AppDriver,
    store: SettingsStore,
    install_root: PathBuf,
    staging_root: PathBuf,
    _player: Arc<TestPlayer>,
}

impl Fixture {
    fn new(name: &str, server: &FakeGitHub) -> Self {
        Self::new_with_broken_install(name, server, false)
    }

    fn new_with_broken_install(name: &str, server: &FakeGitHub, broken_install: bool) -> Self {
        Self::new_with_update(name, server, broken_install, |config| config)
    }

    fn new_with_update(
        name: &str,
        server: &FakeGitHub,
        broken_install: bool,
        configure: impl FnOnce(UpdateConfig) -> UpdateConfig,
    ) -> Self {
        let dir = TempDir::new(name);
        let store = SettingsStore::in_memory(ytm_store::DEFAULT_APP_VERSION);
        let state = StateStore::load(store.clone());
        let channel = UiChannel::new();
        let window = Arc::new(RecordingWindowBackend::new());
        let api = TestApi::new();
        let player = TestPlayer::new();
        let sink = RecordingSink::new();
        let host = FakeHost::new();
        let staging = dir.path().join("updates");
        let install = dir.path().join("install");
        if broken_install {
            // A regular file where the install directory should be makes the staged
            // file copy fail even for a normal user.
            std::fs::write(&install, b"not a directory").expect("write blocking file");
        } else {
            std::fs::create_dir_all(&install).expect("install dir");
        }
        let github = GitHubConfig::vyro().with_api_base(&server.base_url).expect("api base");
        let update_config = configure(
            UpdateConfig::default()
                .with_github(github)
                .with_packaged(true)
                .with_platform("win32", "x64")
                .with_current_version(ytm_store::DEFAULT_APP_VERSION)
                .with_staging_root(staging.clone())
                .with_install_root(install.clone())
                .with_timeout(Duration::from_secs(3)),
        );
        let options = ServiceOptions {
            enable_os: false,
            companion_config: CompanionConfig::for_tests(dir.path().join("ipc")),
            update_config,
            ..ServiceOptions::default()
        };
        let runtime = Arc::new(
            Runtime::new(RuntimeConfig {
                api: api as Arc<dyn MusicApi>,
                backend: player.clone() as Arc<dyn PlayerBackend>,
                engine: None,
                store: store.clone(),
                state,
                session_sink: sink as Arc<dyn SessionSink>,
                host: host as Arc<dyn HostControl>,
                window: window.clone(),
                channel,
                runner: Arc::new(ThreadTaskRunner),
                home_cache: None,
                start_hidden: false,
                app_version: ytm_store::DEFAULT_APP_VERSION.into(),
                service_options: options,
                restart_policy: Default::default(),
                early_instance: None,
                request_sink: None,
                initial_requests: Vec::new(),
                legacy_offer: None,
                force_terminate: None,
                panic_hook: None,
            })
            .expect("runtime"),
        );
        runtime.services().start_async();
        assert!(wait_until(WAIT, || runtime.services().wait_idle(Duration::from_millis(20))));
        let driver = AppDriver::new(runtime.clone(), ytm_ui::ViewModel::default());
        Self {
            _dir: dir,
            runtime,
            driver,
            store,
            install_root: install,
            staging_root: staging,
            _player: player,
        }
    }

    fn wait_view(
        &self,
        mut condition: impl FnMut(&ytm_ui::windows::model::SettingsView) -> bool,
    ) -> bool {
        wait_until(WAIT, || condition(&self.driver.settings_view()))
    }

    fn all_requests_unauthenticated(&self, server: &FakeGitHub) -> bool {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(_, headers)| headers.iter().all(|(name, _)| name != "authorization"))
    }

    fn shutdown(&self) {
        let report = self.runtime.shutdown(Duration::from_secs(3));
        assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
    }
}

/// Runs the background check and waits for the download to be ready.
fn check_until_ready(f: &Fixture) -> Vec<String> {
    let mut ready = Vec::new();
    assert!(!f.runtime.services().check_updates_after_first_frame());
    assert!(wait_until(WAIT, || {
        for event in f.runtime.drain_events() {
            if let UiEvent::UpdateReady(version) = event {
                ready.push(version);
            }
        }
        !ready.is_empty()
    }));
    ready
}

fn exe(f: &Fixture) -> Vec<u8> {
    std::fs::read(f.install_root.join("vyro.exe")).unwrap()
}

#[test]
fn a_new_release_downloads_quietly_and_installs_when_the_app_closes() {
    let _serial = serial();
    let archive = build_zip(&[("Vyro/vyro.exe", b"new binary"), ("Vyro/assets/app.json", b"{}")]);
    let server = FakeGitHub::start(archive, "0.9.0");
    let mut f = Fixture::new("github-update-quit", &server);
    std::fs::write(f.install_root.join("vyro.exe"), b"old binary").unwrap();

    assert_eq!(check_until_ready(&f), ["0.9.0"]);
    // In use: nothing is replaced, closed or opened.
    assert_eq!(exe(&f), b"old binary");
    assert!(!f.runtime.restart_requested() && !f.runtime.quit_requested());
    f.driver.apply_events();
    assert!(!f.driver.settings_open && !f.driver.main_window_modal());
    let view = f.driver.settings_view();
    assert_eq!(view.update_state, UpdateViewState::Downloaded);
    assert_eq!(view.update_available_version.as_deref(), Some("0.9.0"));
    assert!(f.all_requests_unauthenticated(&server));

    f.shutdown();
    assert!(!f.runtime.services().apply_update_on_quit(false));
    assert_eq!(exe(&f), b"new binary");
    assert_eq!(std::fs::read(f.install_root.join("assets/app.json")).unwrap(), b"{}");
    assert!(!f.install_root.join("VYRO").exists(), "the wrapping folder is not copied");
    assert!(!f.staging_root.join("pending.json").exists());
    assert!(!f.runtime.restart_requested(), "closing does not start it again");
}

#[test]
fn restart_now_installs_and_asks_for_the_relaunch() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::start(archive, "0.9.0");
    let mut f = Fixture::new("github-update-now", &server);
    std::fs::write(f.install_root.join("vyro.exe"), b"old binary").unwrap();
    check_until_ready(&f);

    f.driver.handle_settings_action(ytm_ui::windows::settings::SettingsAction::RestartToUpdate);
    assert!(f.runtime.restart_requested() && f.runtime.quit_requested());
    assert_eq!(exe(&f), b"new binary");
    f.shutdown();
}

/// A staging folder in which installing 0.9.0 already failed once.
fn failed_before(config: UpdateConfig) -> UpdateConfig {
    let attempt = ytm_update::apply::Attempt::new("0.9.0", ytm_store::DEFAULT_APP_VERSION);
    ytm_update::apply::write_attempt(&config.staging_root, &attempt).unwrap();
    config
}

#[test]
fn a_version_that_failed_once_is_not_retried_until_asked() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::start(archive, "0.9.0");
    let mut f = Fixture::new_with_update("github-update-blocked", &server, false, failed_before);
    std::fs::write(f.install_root.join("vyro.exe"), b"old binary").unwrap();

    assert!(!f.runtime.services().check_updates_after_first_frame());
    assert!(wait_until(WAIT, || {
        server.requests.lock().unwrap().iter().any(|(path, _)| path.contains("/releases"))
    }));
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !server.requests.lock().unwrap().iter().any(|(path, _)| path == "/assets/zip"),
        "no automatic download of a failed version"
    );
    assert!(!f.runtime.services().apply_update_on_quit(false));
    assert_eq!(exe(&f), b"old binary");
    let view = f.driver.settings_view();
    assert_eq!(view.update_state, UpdateViewState::Failed);
    assert_eq!(view.update_available_version.as_deref(), Some("0.9.0"));
    assert!(!f.driver.shell.update_ready && !f.runtime.restart_requested());

    f.driver.handle_settings_action(ytm_ui::windows::settings::SettingsAction::RetryUpdate);
    assert!(f.wait_view(|view| view.update_state == UpdateViewState::Downloaded));
    assert_eq!(exe(&f), b"old binary", "still waits for Restart now or quit");
    f.shutdown();
}

#[test]
fn same_version_release_does_not_restart_or_loop() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::start(archive, ytm_store::DEFAULT_APP_VERSION);
    let mut f = Fixture::new("github-update-same", &server);
    std::fs::write(f.install_root.join("vyro.exe"), b"old binary").unwrap();

    assert!(!f.runtime.services().check_updates_after_first_frame());
    assert!(wait_until(WAIT, || {
        f.runtime.services().update_state() == ytm_update::UpdateState::NotAvailable
    }));
    f.driver.apply_events();
    assert_eq!(
        f.driver.settings_view().update_state,
        UpdateViewState::Idle,
        "a background startup check must leave the About tab idle until the user clicks"
    );
    assert!(!f.runtime.restart_requested());
    assert!(!f.runtime.quit_requested());
    assert!(f.runtime.lifecycle().window_alive());
    assert_eq!(std::fs::read(f.install_root.join("vyro.exe")).unwrap(), b"old binary");
    assert!(!f.staging_root.join("pending.json").exists());
    let requests = server.requests.lock().unwrap().clone();
    assert!(requests.iter().any(|(path, _)| path.contains("/releases")), "{requests:?}");
    assert!(
        !requests.iter().any(|(path, _)| path == "/assets/zip"),
        "same version must not download: {requests:?}"
    );
    f.shutdown();
}

#[test]
fn failed_download_shows_error_and_keeps_the_app_running() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::with_asset_status(archive, "0.9.0", 500);
    let f = Fixture::new("github-update-download-fail", &server);
    std::fs::write(f.install_root.join("vyro.exe"), b"old binary").unwrap();

    assert!(!f.runtime.services().check_updates_after_first_frame());
    assert!(wait_until(WAIT, || {
        f.runtime.services().update_state() == ytm_update::UpdateState::Error
    }));
    assert!(f.runtime.lifecycle().window_alive(), "the app must keep running");
    assert!(!f.runtime.quit_requested());
    assert!(!f.runtime.restart_requested());
    assert_eq!(std::fs::read(f.install_root.join("vyro.exe")).unwrap(), b"old binary");
    assert!(!f.staging_root.join("pending.json").exists());
    assert!(f.all_requests_unauthenticated(&server));
    assert!(f.wait_view(|view| {
        view.update_state == UpdateViewState::Error
            && view.update_error.as_deref().is_some_and(|error| error.contains("HTTP 500"))
    }));
    f.shutdown();
}

#[test]
fn a_failed_install_keeps_the_app_running_and_blocks_that_version() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::start(archive, "0.9.0");
    let mut f = Fixture::new_with_broken_install("github-update-install-fail", &server, true);
    check_until_ready(&f);

    f.driver.handle_settings_action(ytm_ui::windows::settings::SettingsAction::RestartToUpdate);
    assert!(f.runtime.lifecycle().window_alive(), "the app must keep running");
    assert!(!f.runtime.quit_requested() && !f.runtime.restart_requested());
    let events = f.runtime.drain_events();
    assert!(events.iter().any(|e| matches!(e, UiEvent::UpdateFailed(v) if v == "0.9.0")));
    assert!(
        !events.iter().any(|e| matches!(e, UiEvent::Notice(ytm_ui::Notice::Failed(_)))),
        "one message for a failed update"
    );
    assert!(!f.staging_root.join("pending.json").exists());
    assert_eq!(f.driver.settings_view().update_state, UpdateViewState::Failed);
    let attempt = ytm_update::apply::read_attempt(&f.staging_root).unwrap();
    assert_eq!(attempt.status, ytm_update::apply::AttemptStatus::Failed);
    f.shutdown();
}

#[test]
fn manual_check_reaches_error_without_token_ui_or_reminder() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::with_asset_status(archive, "0.9.0", 404);
    let mut f = Fixture::new("github-update-manual-fail", &server);
    assert_eq!(f.driver.settings_view().update_state, UpdateViewState::Idle);

    f.driver.handle_settings_action(ytm_ui::windows::settings::SettingsAction::CheckForUpdates);
    assert_eq!(f.driver.settings_view().update_state, UpdateViewState::Checking);
    assert!(wait_until(WAIT, || {
        f.runtime.services().update_state() == ytm_update::UpdateState::Error
    }));
    f.driver.apply_events();
    let view = f.driver.settings_view();
    assert_eq!(view.update_state, UpdateViewState::Error);
    assert!(view.update_error.as_deref().is_some_and(|error| error.contains("HTTP 404")));
    assert!(
        !view.update_error.as_deref().unwrap_or("").to_ascii_lowercase().contains("token"),
        "{:?}",
        view.update_error
    );
    assert!(
        f.store.secrets().get("updates.githubToken").ok().flatten().is_none(),
        "no GitHub token is stored or needed"
    );
    assert!(f.runtime.lifecycle().window_alive());
    f.shutdown();
}

#[test]
fn background_check_with_no_update_is_completely_silent() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    // Same version: the check finishes with nothing to install.
    let server = FakeGitHub::with_release_delay(
        archive,
        ytm_store::DEFAULT_APP_VERSION,
        Duration::from_millis(150),
    );
    let mut f = Fixture::new("github-background-silent", &server);
    let before = f.driver.settings_view();
    assert_eq!(before.update_state, UpdateViewState::Idle);
    assert!(before.update_error.is_none());
    assert!(!f.driver.shell.update_ready);
    // Clear events queued during construction.
    let _ = f.runtime.drain_events();
    let pushes_before = f.runtime.channel().pushes();
    let wakes_before = f.runtime.channel().wakes();

    assert!(!f.runtime.services().check_updates_after_first_frame());
    assert!(wait_until(WAIT, || {
        f.runtime.services().update_state() == ytm_update::UpdateState::NotAvailable
    }));
    f.driver.apply_events();

    // No UpdaterState event, no UI wake from the updater, and no visible change.
    let events = f.runtime.drain_events();
    assert!(
        !events.iter().any(|event| matches!(event, UiEvent::UpdaterState(_))),
        "a silent background check must not emit updater UI events: {events:?}"
    );
    assert_eq!(
        f.runtime.channel().pushes(),
        pushes_before,
        "a silent background check must not queue UI events"
    );
    assert_eq!(
        f.runtime.channel().wakes(),
        wakes_before,
        "a silent background check must not wake/repaint the UI"
    );
    let after = f.driver.settings_view();
    assert_eq!(after.update_state, UpdateViewState::Idle, "{after:?}");
    assert_eq!(after.update_error, None);
    assert_eq!(after.update_available_version, None);
    assert!(!f.driver.shell.update_ready, "title bar must stay unchanged");
    assert!(!f.driver.settings_open, "no popup/window may open");
    assert!(!f.driver.main_window_modal());
    f.shutdown();
}

#[test]
fn background_check_finding_update_only_publishes_actionable_states() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary"), ("assets/app.json", b"{}")]);
    let server = FakeGitHub::with_release_delay(archive, "0.9.0", Duration::from_millis(120));
    let f = Fixture::new("github-background-available", &server);
    std::fs::write(f.install_root.join("vyro.exe"), b"old binary").unwrap();
    let _ = f.runtime.drain_events();

    assert!(!f.runtime.services().check_updates_after_first_frame());
    // The published updater view only reaches actionable states, never the transient
    // checking/not-available ones, and nothing restarts.
    let mut seen_states = Vec::new();
    assert!(wait_until(WAIT, || {
        for event in f.runtime.drain_events() {
            if let UiEvent::UpdaterState(view) = event {
                seen_states.push(view.state.clone());
            }
        }
        seen_states.last().is_some_and(|state| state == "downloaded")
    }));
    assert!(
        seen_states
            .iter()
            .all(|state| ["available", "verifying", "downloaded"].contains(&state.as_str())),
        "background check published a non-actionable state: {seen_states:?}"
    );
    assert_eq!(std::fs::read(f.install_root.join("vyro.exe")).unwrap(), b"old binary");
    assert!(!f.runtime.quit_requested() && !f.runtime.restart_requested());
    f.shutdown();
}

#[test]
fn manual_check_still_shows_progress_and_clears_to_result() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::with_release_delay(
        archive,
        ytm_store::DEFAULT_APP_VERSION,
        Duration::from_millis(400),
    );
    let mut f = Fixture::new("github-manual-progress", &server);
    let _ = f.runtime.drain_events();

    f.driver.handle_settings_action(ytm_ui::windows::settings::SettingsAction::CheckForUpdates);
    assert_eq!(f.driver.settings_view().update_state, UpdateViewState::Checking);
    assert!(wait_until(WAIT, || {
        f.runtime.services().update_state() == ytm_update::UpdateState::NotAvailable
    }));
    f.driver.apply_events();
    let view = f.driver.settings_view();
    assert_eq!(view.update_state, UpdateViewState::NotAvailable, "{view:?}");
    assert!(view.update_error.is_none());
    assert!(!f.driver.shell.update_ready);
    f.shutdown();
}

#[test]
fn auto_startup_check_keeps_about_idle_until_clicked_and_adopts_the_click() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::with_release_delay(
        archive,
        ytm_store::DEFAULT_APP_VERSION,
        Duration::from_millis(800),
    );
    let mut f = Fixture::new("github-auto-idle", &server);
    let initial = f.driver.settings_view();
    assert_eq!(initial.update_state, UpdateViewState::Idle);
    assert!(initial.update_disabled_reason.is_none());
    assert!(initial.update_error.is_none());

    assert!(!f.runtime.services().check_updates_after_first_frame());
    assert!(
        wait_until(WAIT, || f.runtime.services().update_state()
            == ytm_update::UpdateState::Checking),
        "the background check should be in flight"
    );
    f.driver.apply_events();
    assert_eq!(
        f.driver.settings_view().update_state,
        UpdateViewState::Idle,
        "a background startup check must not show the manual button as Checking"
    );
    assert!(f.driver.settings_view().update_error.is_none());

    // Clicking while the startup check is still in flight adopts it and shows progress.
    f.driver.handle_settings_action(ytm_ui::windows::settings::SettingsAction::CheckForUpdates);
    assert_eq!(f.driver.settings_view().update_state, UpdateViewState::Checking);
    assert!(
        wait_until(WAIT, || f.runtime.services().update_state()
            == ytm_update::UpdateState::NotAvailable),
        "raw state: {:?}, settings: {:?}",
        f.runtime.services().update_state(),
        f.driver.settings_view()
    );
    f.driver.apply_events();
    let view = f.driver.settings_view();
    assert_eq!(view.update_state, UpdateViewState::NotAvailable, "{view:?}");
    assert!(view.update_error.is_none(), "{view:?}");
    f.shutdown();
}

#[test]
fn hung_update_check_times_out_to_error_and_can_be_retried() {
    let _serial = serial();
    let archive = build_zip(&[("vyro.exe", b"new binary")]);
    let server = FakeGitHub::with_release_delay(archive, "0.9.0", Duration::from_secs(2));
    let mut f = Fixture::new_with_update("github-hung-timeout", &server, false, |config| {
        config
            .with_timeout(Duration::from_millis(500))
            .with_check_timeout(Duration::from_millis(200))
    });
    assert_eq!(f.driver.settings_view().update_state, UpdateViewState::Idle);

    f.driver.handle_settings_action(ytm_ui::windows::settings::SettingsAction::CheckForUpdates);
    assert_eq!(f.driver.settings_view().update_state, UpdateViewState::Checking);
    assert!(f.wait_view(|view| {
        view.update_state == UpdateViewState::Error
            && view
                .update_error
                .as_deref()
                .is_some_and(|error| error.contains("did not finish in time"))
    }));
    assert_eq!(f.runtime.services().update_state(), ytm_update::UpdateState::Error);

    // The button is usable again after the timeout.
    f.driver.handle_settings_action(ytm_ui::windows::settings::SettingsAction::CheckForUpdates);
    assert_eq!(f.driver.settings_view().update_state, UpdateViewState::Checking);
    assert!(f.wait_view(|view| {
        view.update_state == UpdateViewState::Error
            && view
                .update_error
                .as_deref()
                .is_some_and(|error| error.contains("did not finish in time"))
    }));
    f.shutdown();
}
