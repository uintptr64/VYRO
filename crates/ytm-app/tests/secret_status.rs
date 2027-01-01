mod common;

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
use ytm_ui::shell::ShellAction;
use ytm_ui::windows::model::SettingsView;
use ytm_ui::windows::settings::SettingsAction;
use ytm_ui::{UiAction, ViewModel};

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
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = TempDir::new(name);
        let store = SettingsStore::in_memory("2.1.0");
        let state = StateStore::load(store.clone());
        let channel = UiChannel::new();
        let window = Arc::new(RecordingWindowBackend::new());
        let api = TestApi::new();
        let player = TestPlayer::new();
        let sink = RecordingSink::new();
        let host = FakeHost::new();
        let options = ServiceOptions {
            enable_os: false,
            companion_config: CompanionConfig::for_tests(dir.path().join("ipc")),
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
                app_version: "2.1.0".into(),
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
        let driver = AppDriver::new(runtime.clone(), ViewModel::default());
        Self { _dir: dir, runtime, driver, store }
    }

    fn wait_view(&self, mut condition: impl FnMut(&SettingsView) -> bool) -> bool {
        wait_until(WAIT, || condition(&self.driver.settings_view()))
    }

    fn shutdown(&self) {
        let report = self.runtime.shutdown(Duration::from_secs(3));
        assert!(!report.timed_out, "clean shutdown timed out: {report:?}");
    }
}

#[test]
fn settings_view_reads_the_cached_secret_status_and_refresh_updates_it() {
    let _serial = serial();
    let f = Fixture::new("secret-status-cache");
    assert!(f.wait_view(|view| view.safe_storage_available));
    let view = f.driver.settings_view();
    assert!(view.companion_tokens.is_empty());

    // Mutating the secret store directly must not leak into the view until the cache
    // is refreshed: the UI path only reads the cached snapshot.
    ytm_companion::create_auth_token(f.store.secrets(), "app1", "1.0.0", "App 1").expect("token");
    let view = f.driver.settings_view();
    assert!(view.companion_tokens.is_empty(), "settings view read the secret store directly");

    f.runtime.services().refresh_secret_status();
    assert!(f.wait_view(|view| {
        view.companion_tokens.len() == 1
            && view.companion_tokens[0].app_id == "app1"
            && view.companion_tokens[0].app_name == "App 1"
            && view.companion_tokens[0].app_version == "1.0.0"
    }));

    ytm_companion::create_auth_token(f.store.secrets(), "app2", "2.0.0", "App 2")
        .expect("second token");
    f.runtime.services().refresh_secret_status();
    assert!(f.wait_view(|view| view.companion_tokens.len() == 2));
    f.shutdown();
}

#[test]
fn opening_settings_refreshes_the_cached_secret_status() {
    let _serial = serial();
    let mut f = Fixture::new("secret-status-open");
    assert!(f.wait_view(|view| view.safe_storage_available));

    ytm_companion::create_auth_token(f.store.secrets(), "app3", "3.0.0", "App 3").expect("token");
    assert!(f.driver.settings_view().companion_tokens.is_empty());

    f.driver.handle_shell_action(ShellAction::Ui(UiAction::OpenSettings));
    assert!(f.driver.settings_open);
    assert!(f.wait_view(|view| {
        view.companion_tokens.len() == 1 && view.companion_tokens[0].app_id == "app3"
    }));
    f.shutdown();
}

#[test]
fn revoking_a_companion_app_runs_in_the_background_and_refreshes_the_cache() {
    let _serial = serial();
    let mut f = Fixture::new("secret-status-revoke");
    assert!(f.wait_view(|view| view.safe_storage_available));

    ytm_companion::create_auth_token(f.store.secrets(), "app4", "4.0.0", "App 4").expect("token");
    f.runtime.services().refresh_secret_status();
    assert!(f.wait_view(|view| view.companion_tokens.len() == 1));

    f.driver.handle_settings_action(SettingsAction::RevokeCompanion { app_id: "app4".into() });
    assert!(wait_until(WAIT, || ytm_companion::load_tokens(f.store.secrets()).is_empty()));
    assert!(f.wait_view(|view| view.companion_tokens.is_empty()));
    f.shutdown();
}

/// Releasing the artwork for a hidden window set the pages' and the player
/// bar's budgets to nothing, and showing it again restored only the shared one.
#[test]
fn showing_the_window_again_restores_every_artwork_budget() {
    let _serial = serial();
    let mut f = Fixture::new("artwork-budgets");
    f.driver.start_artwork_for_window(Some((1280, 720)));
    let ctx = egui::Context::default();
    for _ in 0..2 {
        f.driver.release_ui_resources(&ctx);
        f.driver.set_artwork_budget_for_window_state(1280, 720, true);
        assert_eq!(f.driver.artwork_store_budgets(), [Some(0); 3]);
        f.driver.set_artwork_budget_for_window_state(1280, 720, false);
        let budgets = f.driver.artwork_store_budgets();
        assert!(budgets.iter().all(|budget| budget.is_some_and(|b| b > 0)), "{budgets:?}");
    }
    f.shutdown();
}

#[test]
fn the_miniplayer_keeps_a_small_budget_while_the_main_window_is_hidden() {
    let _serial = serial();
    let mut f = Fixture::new("miniplayer-budget");
    f.driver.start_artwork_for_window(Some((1280, 720)));
    f.driver.miniplayer_open = true;
    f.driver.release_ui_resources(&egui::Context::default());
    f.driver.set_artwork_budget_for_window_state(1280, 720, true);
    let small = ytm_app::driver::MINIPLAYER_ARTWORK_BUDGET;
    assert_eq!(f.driver.artwork_store_budgets(), [Some(small), Some(0), Some(0)]);
    f.driver.miniplayer_open = false;
    f.driver.set_artwork_budget_for_window_state(1280, 720, true);
    assert_eq!(f.driver.artwork_store_budgets(), [Some(0); 3]);
    f.shutdown();
}
