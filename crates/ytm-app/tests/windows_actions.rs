mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{
    FakeHost, RecordingSink, RecordingWindowBackend, TempDir, TestApi, TestPlayer, wait_until,
};
use ytm_api::{
    CreatePlaylistRequest, LibraryTarget, LikeState, LikeTarget, MusicApi, PlaylistEdit, Session,
};
use ytm_app::controller::HostControl;
use ytm_app::driver::AppDriver;
use ytm_app::lifecycle::WindowCommand;
use ytm_app::runtime::{Runtime, RuntimeConfig};
use ytm_app::services::ServiceOptions;
use ytm_app::session::SessionSink;
use ytm_app::{ThreadTaskRunner, UiChannel};
use ytm_companion::{AuthorizationRequest, Authorizer, CompanionConfig};
use ytm_core::{Event, Integration, PlayerBackend, Rect, VideoState, ViewStatus};
use ytm_os::{Launch, NativeWindow};
use ytm_state::StateStore;
use ytm_store::{SettingsStore, StorePaths};
use ytm_ui::shell::ShellAction;
use ytm_ui::view_model::IntegrationErrorView as UiIntegrationError;
use ytm_ui::windows::dialogs::{AuthorizeAction, ImportAction, IntegrationErrorAction};
use ytm_ui::windows::miniplayer::MiniplayerAction;
use ytm_ui::windows::model::{ImportDialogKind, SettingsView};
use ytm_ui::windows::screens::{CrashAction, OfflineAction, SplashAction};
use ytm_ui::windows::settings::SettingsAction;
use ytm_ui::windows::{ChangelogAction, OfflineView};
use ytm_ui::{Toast, ToastKind, UiAction, UiEvent, ViewModel};

const WAIT: Duration = Duration::from_secs(6);

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Fixture {
    _dir: TempDir,
    runtime: Arc<Runtime>,
    driver: AppDriver,
    store: SettingsStore,
    player: Arc<TestPlayer>,
    window: Arc<RecordingWindowBackend>,
}

impl Fixture {
    fn new(name: &str, legacy_offer: Option<ytm_app::startup::LegacyImportOffer>) -> Self {
        Self::with_lyrics_base(name, legacy_offer, None)
    }

    fn with_lyrics_base(
        name: &str,
        legacy_offer: Option<ytm_app::startup::LegacyImportOffer>,
        lyrics_base: Option<String>,
    ) -> Self {
        let dir = TempDir::new(name);
        let store = SettingsStore::in_memory("2.1.0");
        let state = StateStore::load(store.clone());
        let channel = UiChannel::new();
        let window = Arc::new(RecordingWindowBackend::new());
        let api = TestApi::new();
        let player = TestPlayer::new();
        let sink = RecordingSink::new();
        let host = FakeHost::new();
        let mut options = ServiceOptions {
            enable_os: false,
            companion_config: CompanionConfig::for_tests(dir.path().join("ipc")),
            ..ServiceOptions::default()
        };
        if let Some(base) = lyrics_base {
            options.lyrics_config = options.lyrics_config.with_base_url(base);
        }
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
                app_version: "2.1.0".into(),
                service_options: options,
                restart_policy: Default::default(),
                early_instance: None,
                request_sink: None,
                initial_requests: Vec::new(),
                legacy_offer,
                force_terminate: None,
                panic_hook: None,
            })
            .expect("runtime"),
        );
        runtime.services().start_async();
        assert!(wait_until(WAIT, || runtime.services().wait_idle(Duration::from_millis(20))));
        let driver = AppDriver::new(runtime.clone(), ViewModel::default());
        Self { _dir: dir, runtime, driver, store, player, window }
    }

    fn settings(&mut self, action: SettingsAction) {
        self.driver.handle_settings_action(action);
    }

    fn set_bool(&mut self, key: &'static str, value: bool) {
        self.settings(SettingsAction::SetBool { key, value });
    }

    fn wait_config<F: FnMut() -> bool>(&self, mut condition: F) -> bool {
        wait_until(WAIT, || {
            self.runtime.services().reconcile_now();
            condition()
        })
    }

    fn shutdown(&self) {
        let report = self.runtime.shutdown(Duration::from_secs(3));
        assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
    }
}

#[test]
fn every_settings_control_reaches_the_store_and_has_its_live_effect() {
    let _serial = serial();
    let mut f = Fixture::new("settings-controls", None);
    assert!(wait_until(WAIT, || f.driver.settings_view().safe_storage_available));

    // Every boolean control.
    f.set_bool("general.hideToTrayOnClose", true);
    assert_eq!(f.store.get_bool("general.hideToTrayOnClose"), Some(true));
    assert_eq!(f.runtime.lifecycle().request_close(None, None), ytm_app::CloseDecision::HideToTray);
    let _ = f.runtime.lifecycle().show_window();
    f.set_bool("general.startOnBoot", true);
    assert!(f.wait_config(|| f.runtime.services().os().config().start_on_boot));
    f.set_bool("general.disableHardwareAcceleration", true);
    assert_eq!(f.store.get_bool("general.disableHardwareAcceleration"), Some(true));
    assert!(f.driver.settings_state.restart_banner);
    f.set_bool("appearance.alwaysShowVolumeSlider", true);
    assert_eq!(f.store.get_bool("appearance.alwaysShowVolumeSlider"), Some(true));
    f.set_bool("appearance.customCSSEnabled", true);
    assert_eq!(f.store.get_bool("appearance.customCSSEnabled"), Some(true));
    f.settings(SettingsAction::SetInteger { key: "appearance.zoom", value: 130 });
    assert_eq!(f.store.get_number("appearance.zoom"), Some(130));
    f.settings(SettingsAction::SetInteger { key: "appearance.trayIconStyle", value: 2 });
    assert!(f.wait_config(|| f.runtime.services().os().config().tray_icon_style == 2));
    f.settings(SettingsAction::SetNumber { key: "playback.speed", value: 1.5 });
    assert_eq!(f.store.get_f64("playback.speed"), Some(1.5));
    assert_eq!(f.driver.settings_view().audio.speed, 1.5);
    assert_eq!(f.store.get_bool("playback.loudnessNormalization"), Some(true));
    assert_eq!(f.store.get_f64("playback.loudnessTargetLufs"), Some(-14.0));
    f.settings(SettingsAction::SetBool { key: "playback.loudnessNormalization", value: false });
    assert_eq!(f.store.get_bool("playback.loudnessNormalization"), Some(false));
    assert!(!f.driver.settings_view().audio.loudness_normalization);
    f.settings(SettingsAction::SetNumber { key: "playback.loudnessTargetLufs", value: -18.0 });
    assert_eq!(f.store.get_f64("playback.loudnessTargetLufs"), Some(-18.0));
    assert_eq!(f.driver.settings_view().audio.loudness_target_lufs, -18.0);
    f.settings(SettingsAction::SetNumber { key: "playback.loudnessTargetLufs", value: -99.0 });
    assert_eq!(
        f.store.get_f64("playback.loudnessTargetLufs"),
        Some(-18.0),
        "out-of-range rejected"
    );
    f.set_bool("playback.continueWhereYouLeftOff", false);
    assert_eq!(f.store.get_bool("playback.continueWhereYouLeftOff"), Some(false));
    f.set_bool("playback.continueWhereYouLeftOffPaused", false);
    assert_eq!(f.store.get_bool("playback.continueWhereYouLeftOffPaused"), Some(false));
    f.set_bool("playback.enableSpeakerFill", true);
    assert_eq!(f.store.get_bool("playback.enableSpeakerFill"), Some(true));
    f.set_bool("playback.progressInTaskbar", true);
    assert!(f.wait_config(|| f.runtime.services().os().config().progress_in_taskbar));
    f.set_bool("playback.ratioVolume", true);
    assert_eq!(f.store.get_bool("playback.ratioVolume"), Some(true));
    f.set_bool("playback.reportHistory", false);
    assert_eq!(f.store.get_bool("playback.reportHistory"), Some(false));
    f.set_bool("playback.reportHistory", true);
    assert_eq!(f.store.get_bool("playback.reportHistory"), Some(true));
    f.set_bool("integrations.companionServerCORSWildcardEnabled", false);
    assert_eq!(f.store.get_bool("integrations.companionServerCORSWildcardEnabled"), Some(false));
    f.set_bool("integrations.discordPresenceEnabled", true);
    assert!(f.wait_config(|| f.runtime.services().discord().is_enabled()));
    f.set_bool("integrations.discordPresenceEnabled", false);
    assert!(f.wait_config(|| !f.runtime.services().discord().is_enabled()));
    f.set_bool("integrations.companionServerEnabled", true);
    assert!(f.wait_config(|| f.runtime.services().companion().status().http_addr().is_some()));
    f.settings(SettingsAction::SetCompanionAuthWindowEnabled(true));
    assert!(f.runtime.services().companion().is_auth_window_enabled());
    let token = ytm_companion::create_auth_token(f.store.secrets(), "app1", "1.0.0", "App 1")
        .expect("token");
    assert_eq!(token.len(), 512);
    assert_eq!(ytm_companion::load_tokens(f.store.secrets()).len(), 1);
    f.settings(SettingsAction::RevokeCompanion { app_id: "app1".into() });
    assert!(wait_until(WAIT, || ytm_companion::load_tokens(f.store.secrets()).is_empty()));
    assert!(wait_until(WAIT, || f.driver.settings_view().companion_tokens.is_empty()));
    f.settings(SettingsAction::RetryCompanionServer);
    assert!(f.wait_config(|| f.runtime.services().companion().status().http_addr().is_some()));
    f.set_bool("integrations.companionServerEnabled", false);
    assert!(f.wait_config(|| !f.runtime.services().companion().is_enabled()));
    f.set_bool("integrations.enhancedMediaServiceEnabled", false);
    assert!(f.wait_config(|| !f.runtime.services().os().config().enhanced_media));
    f.settings(SettingsAction::SetString {
        key: "shortcuts.playPause",
        value: "CmdOrCtrl+Shift+P".into(),
    });
    assert!(f.wait_config(|| {
        f.runtime.services().os().config().shortcuts.play_pause == "CmdOrCtrl+Shift+P"
    }));
    for (index, slot) in ytm_ui::windows::model::ALL_SHORTCUT_SLOTS.iter().enumerate() {
        let value = format!("Ctrl+Alt+Shift+F{}", index + 1);
        f.settings(SettingsAction::SetString { key: slot.store_key(), value: value.clone() });
        assert_eq!(f.store.get_string(slot.store_key()).as_deref(), Some(value.as_str()));
    }
    f.settings(SettingsAction::SetNullableString {
        key: "appearance.customCSSPath",
        value: Some("/tmp/theme.css".into()),
    });
    assert_eq!(f.store.get_string("appearance.customCSSPath").as_deref(), Some("/tmp/theme.css"));
    f.settings(SettingsAction::SetNullableString { key: "appearance.customCSSPath", value: None });
    assert_eq!(f.store.get_string("appearance.customCSSPath"), None);

    // Player-bar speed changes persist and update the player view.
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::SetPlaybackSpeed(0.75)));
    assert_eq!(f.store.get_f64("playback.speed"), Some(0.75));
    assert_eq!(f.driver.shell.vm.player.speed, 0.75);
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::SetPlaybackSpeed(9.0)));
    assert_eq!(f.store.get_f64("playback.speed"), Some(0.75), "out-of-range rejected");

    // Updater and other actions.
    f.settings(SettingsAction::CheckForUpdates);
    let events = f.runtime.drain_events();
    assert!(events.iter().any(|event| matches!(event, UiEvent::UpdaterState(_))));
    f.settings(SettingsAction::RetryDiscord);
    assert!(wait_until(WAIT, || f.runtime.services().discord().is_enabled()));
    f.settings(SettingsAction::OpenUrl("https://evil.test/".into()));
    assert!(wait_until(WAIT, || {
        f.runtime.drain_events().iter().any(|event| matches!(
        event,
        UiEvent::Toast(toast) if toast.kind == ToastKind::Error && toast.message.contains("link can't be opened")
    ))
    }));
    f.settings(SettingsAction::Close);
    assert!(!f.driver.settings_open);
    f.driver.handle_shell_action(ShellAction::RestartToUpdate);
    assert!(f.runtime.restart_requested());

    // Every setting action must have changed something; verify the view reflects the store.
    let view: SettingsView = f.driver.settings_view();
    assert_eq!(view.tray_icon_style, 2);
    assert!(!view.enhanced_media_service_enabled);
    assert!(view.report_history);
    assert_eq!(view.shortcuts[0], "Ctrl+Alt+Shift+F1");
    f.shutdown();
}

#[test]
fn every_shell_window_and_overlay_action_is_handled() {
    let _serial = serial();
    let mut f = Fixture::new("window-actions", None);

    // ShellAction variants.
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::OpenSettings));
    assert!(f.driver.settings_open);
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::CloseSettings));
    assert!(!f.driver.settings_open);
    f.driver.handle_shell_action(ShellAction::OpenMiniplayer);
    assert!(f.driver.miniplayer_open);
    f.driver.handle_miniplayer_action(MiniplayerAction::Close);
    assert!(!f.driver.miniplayer_open);
    f.driver.shell.vm.push_toast(Toast::info("dismiss me"));
    f.driver.handle_shell_action(ShellAction::DismissToast(0));
    assert!(f.driver.shell.vm.toasts.is_empty());
    f.driver.handle_shell_action(ShellAction::SetSidebarCollapsed(true));
    assert!(f.driver.shell.sidebar_collapsed);
    assert_eq!(f.store.get_bool("appearance.sidebarCollapsed"), Some(true));
    f.driver.handle_shell_action(ShellAction::SetSidebarWidth(9999));
    assert_eq!(f.store.get_number("appearance.sidebarWidth"), Some(480));
    f.driver.handle_shell_action(ShellAction::SetSidebarView(ytm_ui::SidebarView::List));
    assert_eq!(f.store.get_string("appearance.sidebarView").as_deref(), Some("list"));
    f.driver.shell.offline = Some(OfflineView::default());
    f.driver.handle_shell_action(ShellAction::Offline(OfflineAction::Retry));
    assert!(f.driver.shell.offline.is_none());
    f.driver.handle_shell_action(ShellAction::Offline(OfflineAction::OpenSettings));
    assert!(f.driver.settings_open);
    f.driver.settings_open = false;
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::PlayPause));
    assert!(wait_until(WAIT, || f.player.executed().contains(&ytm_core::Command::PlayPause)));
    // Miniplayer actions all reach the player/controller.
    f.player.set_state(ytm_core::PlayerState {
        track_state: VideoState::Playing,
        track: Some(ytm_core::Track::placeholder("v1")),
        ..ytm_core::PlayerState::default()
    });
    f.driver.handle_miniplayer_action(MiniplayerAction::SetPinned(false));
    assert!(!f.driver.miniplayer_pinned);
    assert!(!f.driver.miniplayer_view().pinned);
    for action in [
        MiniplayerAction::SeekTo(12.0),
        MiniplayerAction::SetVolume(42),
        MiniplayerAction::ToggleMute,
        MiniplayerAction::Previous,
        MiniplayerAction::PlayPause,
        MiniplayerAction::Next,
        MiniplayerAction::CycleRepeat,
    ] {
        f.driver.handle_miniplayer_action(action);
    }
    assert!(wait_until(WAIT, || f.player.executed().len() >= 8));
    let executed = f.player.executed();
    for expected in [
        ytm_core::Command::SeekTo(12.0),
        ytm_core::Command::SetVolume(42),
        ytm_core::Command::ToggleMute,
        ytm_core::Command::Previous,
        ytm_core::Command::PlayPause,
        ytm_core::Command::Next,
        ytm_core::Command::CycleRepeatMode,
    ] {
        assert!(executed.contains(&expected), "missing {expected:?}");
    }

    // Authorization allow/deny resolves the broker future.
    let broker = f.runtime.services().authorizer().clone();
    let request = AuthorizationRequest {
        request_id: "req-1".into(),
        app_id: "app".into(),
        app_name: "App".into(),
        app_version: "1".into(),
        code: "1234".into(),
    };
    let broker_for_thread = broker.clone();
    let thread = std::thread::spawn(move || {
        ytm_core::testing::block_on(broker_for_thread.authorize(request))
    });
    assert!(wait_until(WAIT, || !broker.pending().is_empty()));
    assert!(!f.driver.authorization_views().is_empty());
    f.driver.handle_authorize_action("req-1", AuthorizeAction::Allow);
    assert!(thread.join().unwrap());
    assert!(broker.pending().is_empty());
    let request = AuthorizationRequest {
        request_id: "req-2".into(),
        app_id: "app".into(),
        app_name: "App".into(),
        app_version: "1".into(),
        code: "4321".into(),
    };
    let broker_for_thread = broker.clone();
    let thread = std::thread::spawn(move || {
        ytm_core::testing::block_on(broker_for_thread.authorize(request))
    });
    assert!(wait_until(WAIT, || !broker.pending().is_empty()));
    f.driver.handle_authorize_action("req-2", AuthorizeAction::Deny);
    assert!(!thread.join().unwrap());

    // Integration error dialog.
    f.runtime.channel().push(UiEvent::IntegrationError(UiIntegrationError {
        name: "discord-presence".into(),
        display_name: "Discord Rich Presence".into(),
        detail: "boom".into(),
    }));
    f.driver.apply_events();
    assert!(f.driver.integration_error().is_some());
    f.driver
        .handle_integration_error_action("discord-presence", IntegrationErrorAction::Acknowledge);
    f.driver.apply_events();
    assert!(f.driver.integration_error().is_none());

    // Changelog close writes the current version; OpenUrl refusal is visible.
    f.store.set("metadata.appVersion", serde_json::Value::String("2.0.10".into())).unwrap();
    assert!(f.runtime.lifecycle().maybe_open_changelog());
    f.driver.handle_changelog_action(ChangelogAction::Close);
    assert!(!f.runtime.lifecycle().changelog_visible());
    assert_eq!(f.store.get_string("metadata.appVersion").as_deref(), Some("2.1.0"));
    f.driver.handle_changelog_action(ChangelogAction::OpenUrl("https://evil.test".into()));
    assert!(wait_until(WAIT, || f.runtime.drain_events().iter().any(|event| matches!(
        event,
        UiEvent::Toast(toast) if toast.message.contains("link can't be opened")
    ))));

    // Offline overlay direct handler.
    f.driver.shell.offline = Some(OfflineView::default());
    f.driver.handle_offline_action(OfflineAction::OpenSettings);
    assert!(f.driver.settings_open);

    // Crash screen continue/exit actions.
    f.runtime.handle_panic("test crash");
    assert!(f.runtime.lifecycle().is_crashed());
    f.driver.handle_crash_action(CrashAction::Continue);
    assert!(!f.runtime.lifecycle().is_crashed());
    f.runtime.handle_panic("test crash 2");
    f.driver.handle_crash_action(CrashAction::CopyAndContinue);
    assert!(!f.runtime.lifecycle().is_crashed());
    f.runtime.handle_panic("test crash 3");
    f.driver.handle_crash_action(CrashAction::Exit);
    assert!(f.window.commands().contains(&ytm_app::WindowCommand::Close));

    // Updater window view maps the disabled default.
    assert!(matches!(
        f.driver.updater_view(),
        ytm_ui::windows::model::UpdateWindowView::NotConfigured(_)
    ));
    f.shutdown();
}

#[test]
fn old_app_import_dialog_actions_follow_the_choice_and_keep_the_source() {
    let _serial = serial();
    let dir = TempDir::new("import-driver");
    let ours = dir.path().join("vyro");
    let old = dir.path().join("youtube-music-desktop-app");
    std::fs::create_dir_all(&old).unwrap();
    let old_bytes = serde_json::to_vec_pretty(&ytm_store::import_v1::sample_v1_config()).unwrap();
    std::fs::write(old.join("config.json"), &old_bytes).unwrap();
    let paths = StorePaths::from_user_data(&ours);
    let store = SettingsStore::load(paths.clone()).expect("store");
    let offer =
        ytm_app::startup::detect_legacy_import(&store, &paths).expect("detect").expect("offer");
    let mut f = Fixture::new("import-driver-runtime", Some(offer));
    assert!(f.runtime.legacy_offer_prompt().is_some());
    f.driver.import_dialog = Some(ytm_ui::windows::model::ImportDialogView {
        kind: ImportDialogKind::Ask,
        preview_keys: f.runtime.legacy_offer_prompt().unwrap(),
    });
    f.driver.handle_import_action(ImportAction::Skip);
    assert!(f.driver.import_dialog.is_none());
    assert!(f.runtime.legacy_offer_prompt().is_none());
    assert_eq!(std::fs::read(old.join("config.json")).unwrap(), old_bytes);
    f.shutdown();

    // Accepting copies through the store and still leaves the old file unchanged.
    let offer = {
        let import = ytm_store::V1Import::new(paths.clone());
        let legacy = import.load().ok().flatten().expect("old config");
        ytm_app::startup::LegacyImportOffer { keys: import.preview().expect("preview"), legacy }
    };
    let mut f = Fixture::new("import-driver-accept", Some(offer));
    let keys = f.runtime.legacy_offer_prompt().unwrap();
    f.driver.import_dialog = Some(ytm_ui::windows::model::ImportDialogView {
        kind: ImportDialogKind::Ask,
        preview_keys: keys,
    });
    f.driver.handle_import_action(ImportAction::Migrate);
    assert!(matches!(
        f.driver.import_dialog.as_ref().map(|dialog| &dialog.kind),
        Some(ImportDialogKind::Success)
    ));
    assert_eq!(f.store.get_number("appearance.zoom"), Some(125));
    assert_eq!(std::fs::read(old.join("config.json")).unwrap(), old_bytes);
    f.driver.handle_import_action(ImportAction::Acknowledge);
    assert!(f.driver.import_dialog.is_none());
    f.shutdown();
}

#[test]
fn restart_actions_request_relaunch_and_offline_failure_sets_overlay() {
    let _serial = serial();
    let mut f = Fixture::new("restart-actions", None);
    f.driver.handle_settings_action(SettingsAction::RestartApp);
    assert!(f.runtime.restart_requested());
    f.shutdown();
    let mut f = Fixture::new("restart-update", None);
    f.driver.handle_settings_action(SettingsAction::RestartToUpdate);
    assert!(f.runtime.restart_requested());
    f.shutdown();

    let mut f = Fixture::new("offline-overlay", None);
    f.runtime.channel().push(UiEvent::PageFailed {
        route: ytm_ui::Route::Home,
        error: ytm_api::ApiError::Offline,
    });
    f.driver.apply_events();
    assert!(f.driver.shell.offline.is_some());
    f.runtime.channel().push(UiEvent::PageLoaded {
        route: ytm_ui::Route::Home,
        page: ytm_ui::LoadedPage::Home(ytm_api::HomePage {
            shelves: Vec::new(),
            continuation: None,
        }),
    });
    f.driver.apply_events();
    assert!(f.driver.shell.offline.is_none());
    f.shutdown();
}

#[test]
fn miniplayer_window_lifecycle_hides_main_and_restores_it_on_close_and_second_instance() {
    let _serial = serial();
    let mut f = Fixture::new("miniplayer-lifecycle", None);
    assert_eq!(
        ytm_app::driver::miniplayer_initial_bounds(&f.runtime),
        Rect { x: 340, y: 160, width: 600, height: 400 }
    );
    f.runtime.state().set_miniplayer_bounds(Rect { x: 10, y: 20, width: 300, height: 300 });
    assert_eq!(
        ytm_app::driver::miniplayer_initial_bounds(&f.runtime),
        Rect { x: 10, y: 20, width: 300, height: 300 }
    );

    // Opening the miniplayer hides the main window (F052).
    f.driver.handle_shell_action(ShellAction::OpenMiniplayer);
    assert!(f.driver.miniplayer_open);
    assert!(f.runtime.is_miniplayer_open());
    assert!(!f.runtime.lifecycle().is_visible());
    assert!(f.window.commands().contains(&ytm_app::WindowCommand::Hide));
    assert!(f.runtime.take_miniplayer_focus_request());
    let hides = f.window.commands().iter().filter(|c| **c == ytm_app::WindowCommand::Hide).count();

    // Opening again focuses the existing window instead of creating a second (F053).
    f.driver.handle_shell_action(ShellAction::OpenMiniplayer);
    assert!(f.driver.miniplayer_open);
    assert!(f.runtime.take_miniplayer_focus_request());
    let hides_again =
        f.window.commands().iter().filter(|c| **c == ytm_app::WindowCommand::Hide).count();
    assert_eq!(hides, hides_again);

    // Closing shows and focuses the main window (F051).
    f.driver.handle_miniplayer_action(MiniplayerAction::Close);
    assert!(!f.driver.miniplayer_open);
    assert!(!f.runtime.is_miniplayer_open());
    assert!(f.runtime.lifecycle().is_visible());
    assert!(f.window.commands().contains(&ytm_app::WindowCommand::Show));

    // A second instance closes the miniplayer and brings the main window back (F005).
    f.driver.handle_shell_action(ShellAction::OpenMiniplayer);
    f.runtime.handle_os_request(ytm_os::OsRequest::SecondInstance(Launch::default()));
    f.driver.apply_events();
    assert!(!f.driver.miniplayer_open);
    assert!(f.runtime.lifecycle().is_visible());

    // Tray Show/Hide closes the miniplayer instead of toggling the main window (F324).
    f.driver.handle_shell_action(ShellAction::OpenMiniplayer);
    f.runtime
        .handle_os_request(ytm_os::OsRequest::TrayAction(ytm_os::tray::TrayAction::ShowHideWindow));
    f.driver.apply_events();
    assert!(!f.driver.miniplayer_open);
    assert!(f.runtime.lifecycle().is_visible());
    f.shutdown();
}

#[test]
fn view_status_unresponsive_and_quit_requests_reach_the_shell() {
    let _serial = serial();
    let mut f = Fixture::new("view-state", None);
    f.runtime.bus().publish(&Event::ViewStatus(ViewStatus::Hooking));
    f.runtime.bus().publish(&Event::ViewUnresponsive(true));
    f.driver.apply_events();
    assert_eq!(f.runtime.view_status(), Some(ViewStatus::Hooking));
    assert!(f.runtime.view_unresponsive());
    assert!(f.driver.shell.unresponsive);
    f.runtime.bus().publish(&Event::ViewUnresponsive(false));
    f.runtime.bus().publish(&Event::ViewStatus(ViewStatus::Ready));
    f.driver.apply_events();
    assert!(!f.driver.shell.unresponsive);
    assert_eq!(f.runtime.view_status(), Some(ViewStatus::Ready));

    f.runtime.request_quit();
    assert!(f.runtime.quit_requested());
    assert!(f.window.commands().contains(&ytm_app::WindowCommand::Close));
    f.shutdown();
}

#[test]
fn shortcut_failures_are_surfaced_and_cleared_in_the_settings_view() {
    let _serial = serial();
    let mut f = Fixture::new("shortcut-failures", None);
    f.settings(SettingsAction::SetString {
        key: "shortcuts.playPause",
        value: "Ctrl+DefinitelyNotAKey".into(),
    });
    assert!(f.wait_config(|| f.driver.settings_view().shortcut_failures[0].is_some()));
    let view = f.driver.settings_view();
    assert_eq!(
        view.shortcut_failures[0].as_ref().map(|failure| failure.kind),
        Some(ytm_ui::windows::model::ShortcutFailureKind::Unmappable)
    );
    f.settings(SettingsAction::SetString { key: "shortcuts.playPause", value: String::new() });
    assert!(f.wait_config(|| f.driver.settings_view().shortcut_failures[0].is_none()));
    f.shutdown();
}

#[test]
fn native_window_handle_and_real_about_values_are_passed_through() {
    let _serial = serial();
    let f = Fixture::new("native-window-about", None);
    f.runtime.services().set_native_window(Some(NativeWindow::X11(42)));
    assert!(f.wait_config(|| {
        f.runtime.services().os().config().window == Some(NativeWindow::X11(42))
    }));

    let view = f.driver.settings_view();
    let build = ytm_app::build_info::current();
    assert_eq!(view.about.version, build.version);
    assert_eq!(view.about.branch, build.branch);
    assert_eq!(view.about.commit, build.commit);
    assert_eq!(view.about.platform, build.platform);
    f.shutdown();
}

#[test]
fn every_pages_action_is_handled_and_artwork_and_feeds_are_wired() {
    let _serial = serial();
    let mut f = Fixture::new("pages-actions", None);
    assert!(!f.driver.artwork_started());
    assert!(!f.driver.pages_ready());
    f.driver.start_artwork();
    assert!(f.driver.artwork_started());
    assert!(f.driver.pages_ready());
    f.driver.start_artwork();

    // Playlist choices are fed from the controller's signed-in library.
    f.runtime.controller().set_session(Session::from_cookie_header("SAPISID=test"));
    assert!(wait_until(WAIT, || {
        f.driver.apply_events();
        !f.driver.pages_playlist_titles().is_empty()
    }));

    // Hidden for the delay releases once per spell; a quick toggle releases nothing,
    // and showing again leaves the pages in place.
    let ctx = egui::Context::default();
    let after = Duration::from_secs(15);
    let start = Instant::now();
    assert_eq!(f.driver.offload_tick(&ctx, true, start, after), Some(after));
    assert_eq!(f.driver.offload_tick(&ctx, false, start + after / 2, after), None);
    assert_eq!(f.driver.artwork_clear_count(), 0);
    for spell in 1..=2 {
        let start = start + after * 3 * spell;
        assert_eq!(f.driver.offload_tick(&ctx, true, start, after), Some(after));
        assert_eq!(f.driver.offload_tick(&ctx, true, start + after, after), None);
        assert_eq!(f.driver.offload_tick(&ctx, true, start + after * 2, after), None);
        assert_eq!(f.driver.artwork_clear_count(), u64::from(spell));
        assert!(f.driver.offloaded());
        f.driver.offload_tick(&ctx, false, start + after * 2, after);
        assert!(!f.driver.offloaded());
        assert!(f.driver.pages_ready() && f.driver.artwork_started());
    }

    // Every action the pages and widgets can emit goes through the app driver.
    let actions = vec![
        UiAction::Navigate(ytm_ui::Route::Home),
        UiAction::Back,
        UiAction::Forward,
        UiAction::Refresh,
        UiAction::LoadMore,
        UiAction::PlayPause,
        UiAction::Play,
        UiAction::Pause,
        UiAction::Next,
        UiAction::Previous,
        UiAction::SeekTo(5.0),
        UiAction::SetVolume(40),
        UiAction::ToggleMute,
        UiAction::ToggleShuffle,
        UiAction::CycleRepeatMode,
        UiAction::PlayTrack {
            video_id: "demo_track_01".into(),
            playlist_id: Some("PLdemo_roadtrip".into()),
            queue_index: Some(0),
            as_video: false,
        },
        UiAction::QueueAdd { video_id: "demo_track_02".into() },
        UiAction::QueueRemove { index: 0 },
        UiAction::SetLike {
            target: LikeTarget::Track { video_id: "demo_track_01".into() },
            state: LikeState::Liked,
        },
        UiAction::AddToPlaylist {
            playlist_id: "PLdemo_roadtrip".into(),
            video_id: "demo_track_01".into(),
        },
        UiAction::CreatePlaylist(CreatePlaylistRequest::new("Pages Playlist")),
        UiAction::EditPlaylist {
            playlist_id: "PLdemo_roadtrip".into(),
            edit: PlaylistEdit::UpdateDetails {
                title: Some("Renamed".into()),
                description: None,
                privacy: None,
            },
        },
        UiAction::SetLibrary {
            target: LibraryTarget::Track { video_id: "demo_track_01".into() },
            add: true,
        },
        UiAction::OpenSignIn,
        UiAction::SignOut,
        UiAction::RetryAccountVerification,
        UiAction::OpenSettings,
        UiAction::CloseSettings,
        UiAction::MinimizeWindow,
        UiAction::ToggleMaximizeWindow,
    ];
    for action in actions {
        f.driver.handle_shell_action(ShellAction::Ui(action));
    }
    assert!(wait_until(WAIT, || f.player.executed().contains(&ytm_core::Command::PlayPause)));
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::CloseWindow));
    assert!(f.window.commands().contains(&ytm_app::WindowCommand::Close));
    f.shutdown();
}

#[test]
fn artwork_prefetch_reuses_its_request_list_and_never_uploads_before_drawing() {
    let _serial = serial();
    let mut f = Fixture::new("artwork-prefetch-cache", None);
    f.driver.start_artwork();
    let ctx = egui::Context::default();
    for _ in 0..2 {
        ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
    }
    let before = f.driver.artwork_prefetch_builds();
    for _ in 0..6 {
        f.driver.prefetch_artwork(&ctx);
    }
    assert_eq!(
        f.driver.artwork_prefetch_builds() - before,
        1,
        "the view-model artwork request list must be cached, not rebuilt every frame"
    );
    let mut output = ctx.run_ui(Default::default(), |_| {});
    assert!(
        output.textures_delta.set.is_empty(),
        "prefetch queued textures before drawing: {}",
        output.textures_delta.set.len()
    );
    output.textures_delta.clear();
    f.shutdown();
}

#[test]
fn lyrics_document_is_fed_from_services_to_the_pages_state() {
    let _serial = serial();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind lyrics server");
    let addr = listener.local_addr().expect("addr");
    let body = r#"{"contents":{"elementRenderer":{"newElement":{"type":{"componentType":{"model":{"timedLyricsModel":{"lyricsData":{"sourceMessage":"Source: Test","timedLyricsData":[{"lyricLine":"first line","cueRange":{"startTimeMilliseconds":0,"endTimeMilliseconds":1000}}]}}}}}}}}}"#;
    let body = body.to_string();
    listener.set_nonblocking(true).expect("nonblocking listener");
    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buffer = [0u8; 8192];
        let _ = stream.read(&mut buffer);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    let mut f = Fixture::with_lyrics_base("lyrics-feed", None, Some(format!("http://{addr}")));
    f.driver.start_artwork();
    let mut track = ytm_core::Track::placeholder("demo_track_02");
    track.title = "Lyrics Track".into();
    f.player.set_state(ytm_core::PlayerState {
        track_state: VideoState::Playing,
        track: Some(track),
        ..ytm_core::PlayerState::default()
    });
    assert!(wait_until(WAIT, || {
        f.driver.apply_events();
        f.driver.pages_lyrics_video_id().as_deref() == Some("demo_track_02")
    }));
    server.join().expect("lyrics server thread");
    f.shutdown();
}

#[test]
fn review_fixes_keep_changelog_off_the_ui_thread_and_order_player_commands() {
    let _serial = serial();
    let mut f = Fixture::new("review-order", None);
    // Changelog starts as an empty placeholder, then the cached background result appears.
    let first = f.driver.changelog_view();
    assert!(first.notes.is_empty());
    let previous = f.store.get_string("metadata.appVersion").unwrap_or_default();
    assert!(wait_until(WAIT, || f.runtime.services().cached_changelog(&previous).is_some()));
    let loaded = f.driver.changelog_view();
    assert!(!loaded.notes.is_empty());

    // Rapid player commands run on one ordered worker.
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::PlayTrack {
        video_id: "demo_track_01".into(),
        playlist_id: None,
        queue_index: None,
        as_video: false,
    }));
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::SetVolume(30)));
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::Next));
    assert!(wait_until(WAIT, || {
        let executed = f.player.executed();
        executed.iter().any(|command| matches!(command, ytm_core::Command::Navigate(_)))
            && executed.iter().any(|command| matches!(command, ytm_core::Command::SetVolume(30)))
            && executed.iter().any(|command| matches!(command, ytm_core::Command::Next))
    }));
    let executed = f.player.executed();
    let navigate = executed
        .iter()
        .position(|command| matches!(command, ytm_core::Command::Navigate(_)))
        .expect("navigate");
    let volume = executed
        .iter()
        .position(|command| matches!(command, ytm_core::Command::SetVolume(30)))
        .expect("volume");
    let next = executed
        .iter()
        .position(|command| matches!(command, ytm_core::Command::Next))
        .expect("next");
    assert!(navigate < volume && volume < next, "out of order: {executed:?}");

    // A typed host failure surfaces as an unavailable player + toast.
    f.runtime.controller().report_host_failure("player host crashed 3 times".into());
    let events = f.runtime.drain_events();
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::PlayerAvailability(ytm_ui::PlayerAvailability::Unavailable { reason })
            if reason.contains("crashed 3 times")
    )));
    f.shutdown();
}

#[test]
fn changelog_link_policy_allows_exact_https_github_hosts_and_keeps_music_view_isolated() {
    let _serial = serial();
    let mut f = Fixture::new("changelog-links", None);
    assert!(
        ytm_os::ExternalLinkPolicy::Changelog
            .allows("https://github.com/uintptr64/VYRO/releases/tag/v0.8.2")
    );
    assert!(
        !ytm_os::ExternalLinkPolicy::Changelog
            .allows("http://github.com/uintptr64/VYRO/releases/tag/v0.8.2")
    );
    assert!(!ytm_os::ExternalLinkPolicy::Changelog.allows("https://evil.test/release"));
    assert!(
        !ytm_os::ExternalLinkPolicy::MusicView
            .allows("https://github.com/uintptr64/VYRO/releases/tag/v0.8.2")
    );
    // The driver still refuses a foreign URL through the changelog action.
    f.driver.handle_changelog_action(ChangelogAction::OpenUrl("https://evil.test".into()));
    assert!(wait_until(WAIT, || f.runtime.drain_events().iter().any(|event| matches!(
        event,
        UiEvent::Toast(toast) if toast.message.contains("link can't be opened")
    ))));
    f.shutdown();
}

#[test]
fn crash_view_redacts_secrets_and_stack_and_actions_keep_crash_state() {
    let _serial = serial();
    let mut f = Fixture::new("crash-actions", None);
    f.runtime.handle_panic(
        "Cookie: SID=super-secret; token=abc123; https://music.youtube.com/watch?v=SECRETVISIBLE",
    );
    let view = f.driver.crash_view();
    let report = ytm_app::crash::crash_report_text(&view);
    assert!(!report.contains("super-secret"), "{report}");
    assert!(!report.contains("abc123"), "{report}");
    assert!(!report.contains("SECRETVISIBLE"), "{report}");
    assert!(!view.stack.is_empty(), "crash stack should be captured");
    f.driver.handle_crash_action(CrashAction::CopyAndExit);
    assert!(f.runtime.lifecycle().is_crashed());
    assert!(f.window.commands().contains(&WindowCommand::Close));
    assert_eq!(
        ytm_app::crash::exit_code_for_shell_result(Ok(()), f.runtime.lifecycle().is_crashed()),
        std::process::ExitCode::FAILURE
    );
    f.runtime.lifecycle().clear_crash_screen();
    f.shutdown();
}

#[test]
fn splash_load_failure_refresh_clears_error_and_restarts_the_view() {
    let _serial = serial();
    let mut f = Fixture::new("splash-refresh", None);
    f.runtime.bus().publish(&Event::ViewLoadFailed {
        code: -2,
        description: "ERR_INTERNET_DISCONNECTED".into(),
    });
    f.driver.apply_events();
    assert_eq!(f.runtime.view_load_error().as_deref(), Some("ERR_INTERNET_DISCONNECTED (-2)"));
    let starts_before = f.player.start_calls();
    f.driver.handle_splash_action(SplashAction::Refresh);
    assert!(f.runtime.view_load_error().is_none());
    assert_eq!(f.runtime.view_status(), Some(ViewStatus::Loading));
    assert!(f.player.start_calls() > starts_before);
    f.shutdown();
}

#[test]
fn authorization_requests_flash_the_taskbar_and_settings_changelog_are_modal() {
    let _serial = serial();
    let mut f = Fixture::new("attention-modal", None);
    assert!(!f.driver.main_window_modal());
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::OpenSettings));
    assert!(f.driver.main_window_modal());
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::CloseSettings));
    assert!(!f.driver.main_window_modal());

    f.store.set("metadata.appVersion", serde_json::Value::String("2.0.10".into())).unwrap();
    assert!(f.runtime.lifecycle().maybe_open_changelog());
    assert!(f.driver.main_window_modal());
    f.driver.handle_changelog_action(ChangelogAction::Close);
    assert!(!f.driver.main_window_modal());

    let broker = f.runtime.services().authorizer().clone();
    let request = AuthorizationRequest {
        request_id: "req-attention".into(),
        app_id: "app".into(),
        app_name: "App".into(),
        app_version: "1".into(),
        code: "1234".into(),
    };
    let broker_for_thread = broker.clone();
    let thread = std::thread::spawn(move || {
        ytm_core::testing::block_on(broker_for_thread.authorize(request))
    });
    assert!(wait_until(WAIT, || !broker.pending().is_empty()));
    f.driver.apply_events();
    assert!(f.window.commands().contains(&WindowCommand::RequestAttention(true)));
    f.driver.handle_authorize_action("req-attention", AuthorizeAction::Deny);
    assert!(!thread.join().unwrap());
    f.shutdown();
}

#[test]
fn controller_publishes_playlist_created_and_deleted_events() {
    let _serial = serial();
    let mut f = Fixture::new("playlist-events", None);
    let seen = Arc::new(Mutex::new(Vec::<Event>::new()));
    let seen_for_bus = Arc::clone(&seen);
    let _subscription = f.runtime.controller().bus().subscribe(move |event| {
        seen_for_bus.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(event.clone());
    });
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::CreatePlaylist(
        CreatePlaylistRequest::new("Events Playlist"),
    )));
    assert!(wait_until(WAIT, || seen.lock().unwrap().iter().any(|event| matches!(
        event,
        Event::PlaylistCreated { title, .. } if title == "Events Playlist"
    ))));
    let created_id = seen
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            Event::PlaylistCreated { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("created playlist event id");
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::DeletePlaylist {
        playlist_id: created_id.clone(),
    }));
    assert!(wait_until(WAIT, || seen.lock().unwrap().iter().any(|event| matches!(
        event,
        Event::PlaylistDeleted { playlist_id } if playlist_id == &created_id
    ))));
    f.shutdown();
}

#[test]
fn updater_state_events_never_open_a_splash_window() {
    let _serial = serial();
    let mut f = Fixture::new("updater-splash", None);
    // Updater state events never open a popup/window; the About tab is the only surface.
    for state in ["checking", "available", "not_available", "downloaded", "error"] {
        f.runtime.channel().push(UiEvent::UpdaterState(ytm_ui::view_model::UpdaterStateView {
            state: state.into(),
            disabled: false,
            disabled_reason: None,
            checking: state == "checking",
            available: state == "available",
            not_available: state == "not_available",
            downloaded: state == "downloaded",
            errored: state == "error",
            ..Default::default()
        }));
        f.driver.apply_events();
        assert!(
            !f.driver.settings_open,
            "{state}: updater state must not open the settings window"
        );
        assert!(
            !f.driver.main_window_modal(),
            "{state}: updater state must not cover the main window"
        );
        assert!(
            !f.window.commands().contains(&ytm_app::WindowCommand::Show),
            "{state}: updater state must not bring up the window"
        );
    }
    assert_eq!(
        ytm_ui::windows::model::UpdateWindowView::Checking.status_text(),
        "Checking for updates…"
    );
    f.shutdown();
}

#[test]
fn player_host_failure_keeps_settings_sign_in_and_close_usable_without_crash_screen() {
    let _serial = serial();
    let mut f = Fixture::new("host-failure-usable", None);
    f.runtime.controller().report_host_failure(
        "player host crashed 4 times within 60 s; manual restart required".into(),
    );
    f.driver.apply_events();
    let reason = "player host crashed 4 times within 60 s; manual restart required";
    assert!(matches!(
        &f.driver.shell.vm.player.availability,
        ytm_ui::PlayerAvailability::Unavailable { reason: shown } if shown == reason
    ));
    assert!(!f.runtime.lifecycle().is_crashed(), "host failure must not show the crash screen");
    assert!(f.runtime.lifecycle().crash_message().is_none());
    assert!(!f.runtime.state().is_blocked(), "host failure must not block state writes");

    // Settings, sign-in entry and closing keep working while playback is unavailable.
    f.driver.handle_shell_action(ShellAction::Ui(UiAction::OpenSettings));
    assert!(f.driver.settings_open);
    f.driver.handle_settings_action(SettingsAction::Close);
    assert!(!f.driver.settings_open);

    f.driver.handle_shell_action(ShellAction::Ui(UiAction::OpenSignIn));
    let before = f.runtime.controller().current_route();
    let mut events = Vec::new();
    assert!(wait_until(WAIT, || {
        events.extend(f.runtime.drain_events());
        events.iter().any(|event| {
            matches!(event, UiEvent::Toast(toast) if toast.message.contains("Sign-in isn't available"))
        })
    }));
    assert_eq!(f.runtime.controller().current_route(), before);

    f.driver.handle_shell_action(ShellAction::Ui(UiAction::CloseWindow));
    assert!(f.window.commands().contains(&WindowCommand::Close));
    assert!(!f.runtime.lifecycle().is_crashed());

    // The failure survives unrelated UI activity until a host retry/recovery.
    assert!(matches!(
        &f.driver.shell.vm.player.availability,
        ytm_ui::PlayerAvailability::Unavailable { reason: shown } if shown == reason
    ));
    f.shutdown();
}

#[test]
fn default_updater_check_reports_not_set_up_without_error_or_window() {
    let _serial = serial();
    let mut f = Fixture::new("updater-not-set-up", None);
    assert!(matches!(
        f.driver.updater_view(),
        ytm_ui::windows::model::UpdateWindowView::NotConfigured(_)
    ));
    let _ = f.runtime.drain_events();
    f.settings(SettingsAction::CheckForUpdates);
    let events = f.runtime.drain_events();
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::UpdaterState(view) if view.disabled && view.disabled_reason.as_deref() == Some("updates not configured")
    )));
    assert!(
        !events.iter().any(
            |event| matches!(event, UiEvent::Toast(toast) if toast.kind == ytm_ui::ToastKind::Error)
        ),
        "default updater check must not show errors: {events:?}"
    );
    assert!(matches!(
        f.driver.updater_view(),
        ytm_ui::windows::model::UpdateWindowView::NotConfigured(_)
    ));
    assert!(!f.driver.settings_open);
    f.shutdown();
}
