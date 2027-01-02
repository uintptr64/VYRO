//! A stored sign-in outliving its short-lived cookies: the real client and
//! controller against a fake that expires them on a virtual clock.

mod common;
#[path = "../../ytm-api/tests/support/mod.rs"]
mod support;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use common::{FakeHost, RecordingWindowBackend, TempDir, TestPlayer, wait_until};
use support::{Reply, TestServer};
use ytm_api::client::{ClientConfig, InnerTubeClient};
use ytm_api::testing::block_on;
use ytm_api::{AccountState, Cancellation, MusicApi};
use ytm_app::controller::{Controller, ControllerConfig, HostControl};
use ytm_app::lifecycle::{Lifecycle, LifecycleConfig};
use ytm_app::session::{ClientSessionHook, ClientSink};
use ytm_app::sign_in::{Credentials, SignIn};
use ytm_app::sign_in_start::{HiddenAnswer, HiddenRenewal, SignInStarter};
use ytm_app::vault::{SessionVault, Stored};
use ytm_app::{ThreadTaskRunner, UiChannel};
use ytm_core::{CoreError, PlayerBackend};
use ytm_state::StateStore;
use ytm_store::{Secrets, SettingsStore, StorePaths};
use ytm_ui::{UiAction, UiEvent};

const WAIT: Duration = Duration::from_secs(8);
/// Minutes the fake's short-lived cookie lives.
const LIFE: u64 = 30;

#[derive(Default)]
struct Google {
    /// Virtual minutes.
    now: AtomicU64,
    /// Renewal by request is refused (a device-bound session).
    bound: AtomicBool,
    /// The account menu offers Premium instead of showing a membership.
    lapsed: AtomicBool,
    /// The jar holds the device-bound cookie name.
    rts: AtomicBool,
    down: AtomicBool,
    rotations: AtomicUsize,
    /// The account check's reply renews a cookie too.
    reply_renews: AtomicBool,
}

impl Google {
    fn cookies(&self) -> String {
        let rts = if self.rts.load(Ordering::SeqCst) { "; __Secure-1PSIDRTS=x" } else { "" };
        format!("SAPISID=synthetic; __Secure-1PSIDTS=t{}{rts}", self.now.load(Ordering::SeqCst))
    }

    fn fresh(&self, cookie: &str) -> bool {
        let issued = cookie
            .split("__Secure-1PSIDTS=t")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .and_then(|at| at.parse::<u64>().ok());
        issued.is_some_and(|at| self.now.load(Ordering::SeqCst).saturating_sub(at) <= LIFE)
    }

    fn server(self: &Arc<Self>) -> TestServer {
        let google = Arc::clone(self);
        TestServer::start(Arc::new(move |request| {
            if google.down.load(Ordering::SeqCst) {
                return Reply::status(503);
            }
            let cookie = request.header("cookie").unwrap_or_default();
            let fresh = google.fresh(cookie);
            match request.path() {
                "/RotateCookies" => {
                    google.rotations.fetch_add(1, Ordering::SeqCst);
                    if google.bound.load(Ordering::SeqCst) {
                        return Reply::status(401);
                    }
                    let now = google.now.load(Ordering::SeqCst);
                    Reply::json(")]}'\n[[\"identity.hfcr\",600]]").with_header(format!(
                        "Set-Cookie: __Secure-1PSIDTS=t{now}; Domain=.youtube.com; Path=/"
                    ))
                }
                "/youtubei/v1/account/account_menu" => {
                    let mut body =
                        include_str!("../../ytm-api/tests/fixtures/synthetic/account.json")
                            .to_owned();
                    if google.lapsed.load(Ordering::SeqCst) {
                        body = body
                            .replace("MONETIZATION_ON", "UNLIMITED")
                            .replace("SPmemberships", "SPunlimited");
                    }
                    if fresh && google.reply_renews.load(Ordering::SeqCst) {
                        Reply::ok(body).with_header(
                            "Set-Cookie: SIDCC=from-the-check; Domain=.youtube.com; Path=/",
                        )
                    } else if fresh {
                        Reply::ok(body)
                    } else {
                        Reply::json(
                            r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"0"}]}]}}"#,
                        )
                    }
                }
                "/" => Reply::html(include_str!(
                    "../../ytm-api/tests/fixtures/synthetic/bootstrap.html"
                )),
                _ if fresh => Reply::json("{}"),
                _ => Reply::status(401),
            }
        }))
    }
}

/// The hidden view: renews from the "profile", or meets a challenge.
struct Hidden {
    google: Arc<Google>,
    challenge: AtomicBool,
    runs: AtomicUsize,
}

impl HiddenRenewal for Hidden {
    fn renew(&self) -> HiddenAnswer {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if self.challenge.load(Ordering::SeqCst) {
            HiddenAnswer::NeedsUser
        } else {
            HiddenAnswer::Cookies(self.google.cookies())
        }
    }
}

#[derive(Default)]
struct Visible(AtomicUsize);

impl SignInStarter for Visible {
    fn start_sign_in(&self) -> Result<(), CoreError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct App {
    controller: Controller,
    client: Arc<InnerTubeClient>,
    hidden: Arc<Hidden>,
    visible: Arc<Visible>,
    channel: UiChannel,
}

struct World {
    google: Arc<Google>,
    server: TestServer,
    secrets: Arc<Secrets>,
    dir: TempDir,
    seen: Mutex<()>,
}

impl World {
    fn new(name: &str) -> Self {
        let google = Arc::new(Google::default());
        google.now.store(1, Ordering::SeqCst);
        let server = google.server();
        let dir = TempDir::new(name);
        Self { google, server, secrets: Arc::new(Secrets::in_memory()), dir, seen: Mutex::new(()) }
    }

    fn vault(&self) -> SessionVault {
        SessionVault::with_secrets(Arc::clone(&self.secrets)).marked_in(self.dir.path())
    }

    /// One run of the app over the same stored data.
    fn launch(&self) -> App {
        let _one = self.seen.lock().unwrap();
        let hook = ClientSessionHook::new();
        let client = Arc::new(InnerTubeClient::with_config(
            ClientConfig::default()
                .with_loopback_test_base_url(self.server.base_url())
                .with_timeout(Duration::from_secs(3))
                .with_max_read_attempts(1),
            None,
            Some(hook.callback()),
        ));
        hook.attach_client(&client);
        let store = SettingsStore::load(StorePaths::from_user_data(self.dir.path())).unwrap();
        let state = StateStore::load(store.clone());
        let channel = UiChannel::new();
        let lifecycle = Arc::new(Lifecycle::new(LifecycleConfig {
            store: store.clone(),
            state: state.clone(),
            backend: Arc::new(RecordingWindowBackend::new()),
            channel: channel.clone(),
            start_hidden: false,
            app_version: ytm_store::DEFAULT_APP_VERSION.to_string(),
        }));
        let controller = Controller::new(ControllerConfig {
            api: client.clone() as Arc<dyn MusicApi>,
            backend: TestPlayer::new() as Arc<dyn PlayerBackend>,
            store,
            state,
            session_sink: Arc::new(ClientSink::new(client.clone())),
            host: FakeHost::new() as Arc<dyn HostControl>,
            lifecycle,
            channel: channel.clone(),
            runner: Arc::new(ThreadTaskRunner),
            home_cache: None,
            restart_policy: Default::default(),
        });
        hook.attach(controller.clone());
        controller.set_session_vault(Arc::new(self.vault()));
        let hidden = Arc::new(Hidden {
            google: Arc::clone(&self.google),
            challenge: AtomicBool::new(false),
            runs: AtomicUsize::new(0),
        });
        let visible = Arc::new(Visible::default());
        controller.set_hidden_renewal(hidden.clone());
        controller.set_sign_in(visible.clone());
        App { controller, client, hidden, visible, channel }
    }

    fn sign_in(&self) -> App {
        let app = self.launch();
        let sign_in =
            SignIn { credentials: Credentials::Cookies(self.google.cookies()), context: None };
        assert_eq!(app.controller.submit_sign_in(sign_in).recv_timeout(WAIT), Ok(Ok(())));
        app.controller.flush_session_vault();
        app
    }

    /// Ends a run: nothing of it may still be asking when time moves on.
    fn quit(&self, app: App) {
        let mut seen = self.server.request_count();
        loop {
            std::thread::sleep(Duration::from_millis(300));
            let now = self.server.request_count();
            if now == seen {
                break;
            }
            seen = now;
        }
        drop(app);
    }

    fn later(&self, minutes: u64) {
        self.google.now.fetch_add(minutes, Ordering::SeqCst);
    }

    fn stored_cookies(&self) -> Option<String> {
        match self.vault().load() {
            Stored::Session(stored) => Some(stored.0.cookie_header().to_owned()),
            _ => None,
        }
    }
}

fn confirmed(app: &App) -> bool {
    matches!(app.controller.account(), AccountState::SignedIn(_))
        && app.controller.current_session().is_some_and(|s| s.account_context_valid())
}

#[test]
fn reopening_after_hours_days_or_weeks_renews_first_and_stays_signed_in() {
    let world = World::new("reopen");
    world.quit(world.sign_in());
    for minutes in [5 * 60, 3 * 24 * 60, 21 * 24 * 60] {
        world.later(minutes);
        let app = world.launch();
        app.controller.restore_stored_session();
        assert!(confirmed(&app), "{minutes}");
        // The renewed cookie is on disk before a quit right away.
        app.controller.flush_session_vault();
        assert_eq!(world.stored_cookies(), Some(world.google.cookies()), "{minutes}");
        assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 0);
        assert_eq!(app.visible.0.load(Ordering::SeqCst), 0);
        world.quit(app);
    }
}

#[test]
fn a_refused_renewal_is_done_by_the_hidden_view() {
    let world = World::new("hidden");
    world.quit(world.sign_in());
    world.later(5 * 60);
    world.google.bound.store(true, Ordering::SeqCst);
    let app = world.launch();
    app.controller.restore_stored_session();
    assert!(confirmed(&app));
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 1);
    assert_eq!(app.visible.0.load(Ordering::SeqCst), 0);
    app.controller.flush_session_vault();
    assert_eq!(world.stored_cookies(), Some(world.google.cookies()));
}

/// The last thing the bar was told, if anything.
fn bar(app: &App) -> Vec<bool> {
    app.channel
        .drain()
        .iter()
        .filter_map(|event| match event {
            UiEvent::ConfirmSignIn(show) => Some(*show),
            _ => None,
        })
        .collect()
}

#[test]
fn a_challenge_only_shows_a_bar_and_keeps_the_sign_in() {
    let world = World::new("challenge");
    world.quit(world.sign_in());
    let before = world.stored_cookies();
    world.later(5 * 60);
    world.google.bound.store(true, Ordering::SeqCst);
    let app = world.launch();
    app.hidden.challenge.store(true, Ordering::SeqCst);
    app.controller.restore_stored_session();
    app.controller.flush_session_vault();
    assert_ne!(app.controller.account(), AccountState::Expired);
    assert!(app.controller.current_session().is_some(), "music and saved pages stay");
    assert_eq!(app.visible.0.load(Ordering::SeqCst), 0, "never by itself");
    assert_eq!(bar(&app), [true]);
    assert_eq!(world.stored_cookies(), before);

    // Another rejection adds no second bar, and none after a dismissal.
    let _ = browse(&app);
    assert_eq!(bar(&app), [] as [bool; 0]);
    app.controller.dispatch(UiAction::DismissSignInConfirmation);
    assert_eq!(bar(&app), [false]);
    app.controller.renew_if_due(SystemTime::now() + Duration::from_secs(20 * 60));
    let _ = browse(&app);
    assert!(!bar(&app).contains(&true));
    app.controller.dispatch(UiAction::OpenSignIn);
    assert!(wait_until(WAIT, || app.visible.0.load(Ordering::SeqCst) == 1));
}

#[test]
fn cookies_renewed_by_the_account_check_are_stored() {
    let world = World::new("check-cookies");
    world.quit(world.sign_in());
    world.google.reply_renews.store(true, Ordering::SeqCst);
    let app = world.launch();
    app.controller.restore_stored_session();
    app.controller.flush_session_vault();
    assert!(world.stored_cookies().unwrap().contains("SIDCC=from-the-check"));
}

#[test]
fn a_rejection_of_a_background_call_renews_without_a_page_request() {
    let world = World::new("background");
    let app = world.sign_in();
    world.later(5 * 60);
    let cancel = Cancellation::new();
    // As the sidebar or a play report does: nothing retries it.
    assert!(block_on(app.client.home(None, &cancel)).is_err());
    assert!(wait_until(WAIT, || {
        app.controller.flush_session_vault();
        world.stored_cookies() == Some(world.google.cookies())
    }));
    assert!(confirmed(&app));
    assert_eq!(world.google.rotations.load(Ordering::SeqCst), 1);
}

#[test]
fn an_unreachable_service_at_start_keeps_the_sign_in() {
    let world = World::new("down");
    world.quit(world.sign_in());
    let before = world.stored_cookies();
    world.later(5 * 60);
    world.google.down.store(true, Ordering::SeqCst);
    let app = world.launch();
    app.controller.restore_stored_session();
    app.controller.flush_session_vault();
    assert_ne!(app.controller.account(), AccountState::Expired);
    assert_ne!(app.controller.account(), AccountState::SignedOut);
    assert!(app.controller.current_session().is_some());
    assert_eq!(world.stored_cookies(), before);
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 0);
    assert_eq!(app.visible.0.load(Ordering::SeqCst), 0);
}

fn browse(app: &App) -> Result<(), ytm_api::ApiError> {
    let cancel = Cancellation::new();
    app.controller.run_account_read(|| block_on(app.client.home(None, &cancel)).map(|_| ()))
}

#[test]
fn two_hours_running_with_40_idle_minutes_never_asks_to_sign_in() {
    for bound in [false, true] {
        let world = World::new(if bound { "running-bound" } else { "running" });
        let app = world.sign_in();
        world.google.bound.store(bound, Ordering::SeqCst);
        let start = SystemTime::now();
        for minute in (5..=120).step_by(5) {
            world.later(5);
            // Asleep from minute 40 to 80: the timer does not run.
            if !(40..80).contains(&minute) {
                app.controller.renew_if_due(start + Duration::from_secs(minute * 60));
                let result = browse(&app);
                assert!(
                    !matches!(&result, Err(error) if error.requires_sign_in()),
                    "bound {bound}, minute {minute}: {result:?}"
                );
            }
            assert_ne!(app.controller.account(), AccountState::Expired, "minute {minute}");
            assert!(app.controller.current_session().is_some(), "minute {minute}");
        }
        assert_eq!(app.visible.0.load(Ordering::SeqCst), 0);
        assert!(world.google.rotations.load(Ordering::SeqCst) <= 24);
        assert!(app.hidden.runs.load(Ordering::SeqCst) <= if bound { 6 } else { 0 });
        app.controller.flush_session_vault();
        assert!(world.google.fresh(&world.stored_cookies().unwrap()), "bound {bound}");
    }
}

#[test]
fn a_rejection_while_the_service_is_down_keeps_the_session() {
    let world = World::new("mid-down");
    let app = world.sign_in();
    world.google.down.store(true, Ordering::SeqCst);
    assert!(browse(&app).is_err_and(|error| !error.requires_sign_in()));
    assert!(app.controller.current_session().is_some());
    assert_ne!(app.controller.account(), AccountState::Expired);
}

#[test]
fn sign_out_removes_the_stored_copy_and_the_browser_profile_for_good() {
    let world = World::new("sign-out");
    let app = world.sign_in();
    let profile = world.dir.path().join("signin-profile");
    std::fs::create_dir_all(profile.join("EBWebView")).unwrap();
    app.controller.sign_out();
    app.controller.flush_session_vault();
    assert!(!profile.exists());
    assert!(!world.dir.path().join("signin-profile-remove").exists());
    assert!(wait_until(WAIT, || app.controller.current_session().is_none()));
    app.controller.renew_if_due(SystemTime::now() + Duration::from_secs(3600));
    world.quit(app);
    let next = world.launch();
    next.controller.restore_stored_session();
    assert!(matches!(world.vault().load(), Stored::SignedOut));
    assert!(next.controller.current_session().is_none());
    assert_eq!(next.hidden.runs.load(Ordering::SeqCst), 0);
    assert!(!profile.exists());
    let _ = &next.channel;
}

impl World {
    /// Rewrites the stored record.
    fn edit_record(&self, edit: impl FnOnce(&str) -> String) {
        let get = |key: &str| self.secrets.get(key).unwrap().unwrap();
        let header = get("youtube.session");
        let (slot, count) = header.split_once(':').unwrap();
        let pieces: Vec<String> =
            (0..count.parse().unwrap()).map(|i| format!("youtube.session.{slot}.{i}")).collect();
        let text: String = pieces.iter().map(|key| get(key)).collect();
        let edited = edit(&text);
        assert_eq!(pieces.len(), 1, "one piece holds the test record");
        self.secrets.set(&pieces[0], Some(&edited)).unwrap();
    }

    /// Makes the stored browser cookies old enough to be due by age.
    fn age_browser_cookies(&self) {
        self.edit_record(|text| {
            let start = text.find("\"browserAt\":").unwrap() + "\"browserAt\":".len();
            let end = start + text[start..].find(|c: char| !c.is_ascii_digit()).unwrap();
            format!("{}1{}", &text[..start], &text[end..])
        });
    }

    fn launch_bound(&self) -> App {
        self.age_browser_cookies();
        let app = self.launch();
        app.controller.restore_stored_session();
        app
    }
}

#[test]
fn a_bound_sign_in_the_service_accepts_opens_no_view_at_start() {
    let world = World::new("postponed");
    world.google.rts.store(true, Ordering::SeqCst);
    world.google.bound.store(true, Ordering::SeqCst);
    world.quit(world.sign_in());
    let app = world.launch_bound();
    assert!(confirmed(&app));
    app.controller.renew_if_due(SystemTime::now());
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 0);
    assert_eq!(world.google.rotations.load(Ordering::SeqCst), 0);
    // The wait is over: as before.
    app.controller.renew_if_due(SystemTime::now() + Duration::from_secs(31 * 60));
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_rejection_after_a_postponed_renewal_ends_the_postponing() {
    let world = World::new("strike");
    world.google.rts.store(true, Ordering::SeqCst);
    world.google.bound.store(true, Ordering::SeqCst);
    world.quit(world.sign_in());
    let app = world.launch_bound();
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 0);
    world.later(LIFE + 5);
    assert!(browse(&app).is_ok(), "the hidden view renews it");
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 1);
    app.controller.flush_session_vault();
    world.quit(app);
    let app = world.launch_bound();
    assert!(confirmed(&app));
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 1, "renewed at start again");
}

#[test]
fn a_bound_sign_in_that_expired_is_renewed_at_start_as_before() {
    let world = World::new("expired-bound");
    world.google.rts.store(true, Ordering::SeqCst);
    world.google.bound.store(true, Ordering::SeqCst);
    world.quit(world.sign_in());
    world.later(5 * 60);
    let app = world.launch_bound();
    assert!(confirmed(&app));
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 1);
    assert_eq!(app.visible.0.load(Ordering::SeqCst), 0);
}

#[test]
fn a_missing_premium_format_ends_the_wait_and_the_caps_still_hold() {
    let world = World::new("downgrade");
    world.google.rts.store(true, Ordering::SeqCst);
    world.google.bound.store(true, Ordering::SeqCst);
    world.quit(world.sign_in());
    let app = world.launch_bound();
    app.hidden.challenge.store(true, Ordering::SeqCst);
    app.controller.renew_if_due(SystemTime::now());
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 0);
    app.controller.account_may_be_downgraded("test");
    app.controller.renew_if_due(SystemTime::now());
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 1);
    // The challenge started a back-off: asking again opens nothing.
    app.controller.account_may_be_downgraded("test");
    app.controller.renew_if_due(SystemTime::now() + Duration::from_secs(60));
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 1);
}

#[test]
fn lost_premium_at_start_renews_at_once() {
    let world = World::new("lost-premium");
    world.google.rts.store(true, Ordering::SeqCst);
    world.google.bound.store(true, Ordering::SeqCst);
    world.quit(world.sign_in());
    world.google.lapsed.store(true, Ordering::SeqCst);
    let app = world.launch_bound();
    assert_eq!(app.hidden.runs.load(Ordering::SeqCst), 1);
}
