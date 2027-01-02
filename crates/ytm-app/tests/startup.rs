mod common;

use std::time::Duration;

use common::TempDir;
use ytm_api::Session;
use ytm_api::{Artwork, HomePage, Shelf};
use ytm_app::cache::{CACHE_FILE, HomeCache, MAX_SNAPSHOT_BYTES};
use ytm_app::startup::{
    CliCommand, StartupTrace, apply_legacy_import, detect_legacy_import, parse_cli,
};
use ytm_store::{SettingsStore, StorePaths};

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|value| value.to_string()).collect()
}

#[test]
fn cli_parses_diagnostics_and_hidden_start() {
    assert_eq!(parse_cli(&args(&["exe", "--version"])), CliCommand::Version);
    assert_eq!(parse_cli(&args(&["exe", "-h"])), CliCommand::Help);
    assert_eq!(parse_cli(&args(&["exe", "--print-config-path"])), CliCommand::PrintConfigPath);
    assert_eq!(parse_cli(&args(&["exe", "--check"])), CliCommand::Check);
    assert_eq!(
        parse_cli(&args(&["exe", "--register-protocol"])),
        CliCommand::RegisterProtocol { force: false }
    );
    assert_eq!(
        parse_cli(&args(&["exe", "--register-protocol", "--force-protocol"])),
        CliCommand::RegisterProtocol { force: true }
    );
    assert_eq!(parse_cli(&args(&["exe", "--unregister-protocol"])), CliCommand::UnregisterProtocol);
    match parse_cli(&args(&["exe", "--hidden", "ytmd://play/abc"])) {
        CliCommand::Run(options) => {
            assert!(options.start_hidden);
            assert_eq!(options.raw_args.len(), 3);
        }
        other => panic!("expected Run, got {other:?}"),
    }
    match parse_cli(&args(&["exe", "--minimized"])) {
        CliCommand::Run(options) => assert!(options.start_hidden),
        other => panic!("expected Run, got {other:?}"),
    }
}

#[test]
fn old_app_import_is_offered_once_and_never_changes_the_source() {
    let dir = TempDir::new("legacy-import");
    let ours = dir.path().join("vyro");
    let old = dir.path().join("youtube-music-desktop-app");
    std::fs::create_dir_all(&old).unwrap();
    let old_value = ytm_store::import_v1::sample_v1_config();
    let old_path = old.join("config.json");
    let bytes = serde_json::to_vec_pretty(&old_value).unwrap();
    std::fs::write(&old_path, &bytes).unwrap();
    let before = std::fs::read(&old_path).unwrap();

    let paths = StorePaths::from_user_data(&ours);
    let store = SettingsStore::load(paths.clone()).expect("load settings");
    let offer = detect_legacy_import(&store, &paths).expect("detect").expect("offer");
    assert!(offer.keys.iter().any(|key| key == "settings-page-zoom"));
    assert_eq!(store.get_number("appearance.zoom"), Some(100), "nothing copied before the answer");
    assert!(paths.v1_marker_file().exists());
    assert!(detect_legacy_import(&store, &paths).expect("second detect").is_none());
    let summary = apply_legacy_import(&store, &offer).expect("apply");
    assert!(summary.applied.iter().any(|key| key == "appearance.zoom"));
    assert!(summary.applied.iter().any(|key| key == "integrations.companionServerEnabled"));
    assert_eq!(store.get_number("appearance.zoom"), Some(125));
    assert_eq!(store.get_bool("integrations.companionServerEnabled"), Some(true));
    assert_eq!(std::fs::read(&old_path).unwrap(), before, "old file must not change");
}

#[test]
fn a_folder_copied_from_the_renamed_build_is_not_asked_again() {
    let dir = TempDir::new("legacy-marker-copied");
    let ours = dir.path().join("vyro");
    let old = dir.path().join("youtube-music-desktop-app");
    std::fs::create_dir_all(&ours).unwrap();
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(
        old.join("config.json"),
        serde_json::to_vec(&ytm_store::import_v1::sample_v1_config()).unwrap(),
    )
    .unwrap();
    // The previous build had already written the marker into its own folder.
    std::fs::write(ours.join(".first-run"), b"").unwrap();
    let paths = StorePaths::from_user_data(&ours);
    let store = SettingsStore::load(paths.clone()).expect("load settings");
    assert!(detect_legacy_import(&store, &paths).expect("detect").is_none());
}

#[test]
fn home_cache_is_bounded_and_fail_open() {
    let dir = TempDir::new("home-cache");
    let cache = HomeCache::new(dir.path().join(CACHE_FILE));
    let session = Session::from_cookie_header("");
    assert!(cache.load_for_session(&session).is_none());
    let home = HomePage {
        shelves: vec![Shelf {
            title: "Cached".into(),
            subtitle: None,
            items: Vec::new(),
            continuation: None,
        }],
        continuation: None,
    };
    cache.save_for_session(&session, &home).expect("save cache");
    assert_eq!(cache.load_for_session(&session), Some(home));

    std::fs::write(cache.path(), b"{not json").unwrap();
    assert!(cache.load_for_session(&session).is_none(), "corrupt cache must be ignored");

    let oversized = vec![b' '; MAX_SNAPSHOT_BYTES + 16];
    std::fs::write(cache.path(), oversized).unwrap();
    assert!(cache.load_for_session(&session).is_none(), "oversized cache must be ignored");

    let _ = Artwork::generated(1, 1);
}

#[test]
fn startup_trace_records_each_phase() {
    let trace = StartupTrace::with_enabled(false);
    trace.mark("args");
    std::thread::sleep(Duration::from_millis(2));
    trace.mark("settings");
    trace.mark("state");
    let phases = trace.timings();
    assert_eq!(
        phases.iter().map(|phase| phase.name).collect::<Vec<_>>(),
        vec!["args", "settings", "state"]
    );
    assert!(phases.windows(2).all(|pair| pair[1].at_ms >= pair[0].at_ms));
    assert!(phases.last().unwrap().at_ms >= 1.0);
}

#[test]
fn pre_ready_crash_exits_with_code_one_and_original_heading() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_vyro"))
        .env("YTMD_TEST_PRE_READY_PANIC", "1")
        .env("YTMD_CRASH_DIALOG", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run binary");
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Vyro stopped unexpectedly"), "{stderr}");
    assert!(stderr.contains("It happened while starting."), "{stderr}");
}
