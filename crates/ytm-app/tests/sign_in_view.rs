//! The sign-in screen with the fake view and fake API, from the click to sign-out.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Gate, Harness, wait_until};
use egui::{Event, PointerButton, Pos2, Shape};
use ytm_api::{AccountProfile, AccountState, ApiError, Session};
use ytm_app::sign_in::{Credentials, SignIn};
use ytm_app::sign_in_screen::{Outcome, SignInScreen, accept_for};
use ytm_app::vault::{SessionVault, Stored};
use ytm_signin::fake::Fake;
use ytm_signin::{Export, Flow, RUNTIME_DOWNLOAD_URL, ViewEvent};
use ytm_store::Secrets;
use ytm_ui::{ThemeTokens, UiAction};

const WAIT: Duration = Duration::from_secs(4);

/// Paints one frame; returns every painted text with its centre.
fn frame(
    ctx: &egui::Context,
    screen: &mut SignInScreen,
    events: Vec<Event>,
) -> (Vec<(String, Pos2)>, Outcome) {
    let tokens = ThemeTokens::dark();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 700.0))),
        events,
        ..Default::default()
    };
    let mut outcome = Outcome::default();
    let mut output = ctx.run_ui(input, |ui| outcome = screen.show(ui, &tokens, true));
    output.textures_delta.clear();
    let texts = output
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            Shape::Text(text) => {
                Some((text.galley.text().to_owned(), text.visual_bounding_rect().center()))
            }
            _ => None,
        })
        .collect();
    (texts, outcome)
}

fn click(ctx: &egui::Context, screen: &mut SignInScreen, label: &str) -> Outcome {
    let (texts, _) = frame(ctx, screen, Vec::new());
    let pos = texts.iter().find(|(text, _)| text == label).expect(label).1;
    let button = |pressed| Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    frame(ctx, screen, vec![Event::PointerMoved(pos), button(true)]);
    frame(ctx, screen, vec![button(false)]).1
}

fn screen_for(h: &Harness) -> (Fake, SignInScreen) {
    let fake = Fake::default();
    let flow = Flow::new(
        Box::new(fake.clone()),
        accept_for(h.controller.clone()),
        h.dir.path().to_path_buf(),
    );
    let (screen, starter) = SignInScreen::new(flow, Arc::new(|| {}));
    h.controller.set_sign_in(starter);
    (fake, screen)
}

#[test]
fn a_missing_runtime_or_a_failed_view_explains_retries_and_leaves_playback_working() {
    for (name, failure, message) in [
        ("missing", ViewEvent::RuntimeMissing, "isn't installed"),
        ("failed", ViewEvent::Failed, "couldn't be shown"),
    ] {
        let mut h = Harness::new(&format!("sign-in-{name}"));
        let (fake, mut screen) = screen_for(&h);
        let ctx = egui::Context::default();
        h.perform(UiAction::OpenSignIn);
        assert!(wait_until(WAIT, || screen.is_active()));
        frame(&ctx, &mut screen, Vec::new());
        fake.emit(failure);
        frame(&ctx, &mut screen, Vec::new());
        let (texts, _) = frame(&ctx, &mut screen, Vec::new());
        assert!(texts.iter().any(|(text, _)| text.contains(message)), "{name}: {texts:?}");

        let outcome = click(&ctx, &mut screen, "Download from Microsoft");
        assert_eq!(outcome.external, [RUNTIME_DOWNLOAD_URL]);
        h.perform(UiAction::PlayPause);
        assert!(wait_until(WAIT, || {
            h.player.executed().contains(&ytm_core::Command::PlayPause)
        }));
        click(&ctx, &mut screen, "Try again");
        assert_eq!(fake.with(|state| state.profiles.len()), 2, "{name}");
        click(&ctx, &mut screen, "Cancel");
        frame(&ctx, &mut screen, Vec::new());
        assert!(!screen.is_active(), "{name}");
    }
}

#[test]
fn sign_out_deletes_the_stored_session_without_any_view_or_profile() {
    let mut h = Harness::new("sign-out-no-view");
    let secrets = Arc::new(Secrets::in_memory());
    let vault = || Arc::new(SessionVault::with_secrets(Arc::clone(&secrets)));
    h.controller.set_session_vault(vault());
    let (fake, screen) = screen_for(&h);
    let cookie = "SAPISID=synthetic";
    let account = AccountProfile {
        name: "Listener".into(),
        handle: Some("@listener".into()),
        channel_id: None,
        datasync_id: None,
        avatar: None,
        is_premium: true,
        membership_unknown: false,
    };
    h.api.set_session_verification(
        &Session::from_cookie_header(cookie),
        Ok(AccountState::SignedIn(account)),
    );
    let sign_in = SignIn { credentials: Credentials::Cookies(cookie.into()), context: None };
    assert_eq!(h.controller.submit_sign_in(sign_in).recv_timeout(WAIT), Ok(Ok(())));
    h.controller.flush_session_vault();
    assert!(matches!(vault().load(), Stored::Session(_)));

    h.perform(UiAction::SignOut);
    assert!(wait_until(WAIT, || {
        h.controller.flush_session_vault();
        matches!(vault().load(), Stored::SignedOut) && h.controller.current_session().is_none()
    }));
    assert!(!screen.is_active());
    assert!(fake.with(|state| state.profiles.is_empty()));
    assert!(!h.dir.path().join("signin-tmp").exists());
}

const COOKIE: &str = "SAPISID=synthetic";

fn listener() -> AccountState {
    AccountState::SignedIn(AccountProfile {
        name: "Listener".into(),
        handle: Some("@listener".into()),
        channel_id: None,
        datasync_id: None,
        avatar: None,
        is_premium: true,
        membership_unknown: false,
    })
}

fn candidate() -> Session {
    Session::from_cookie_header(COOKIE).with_auth_user(0)
}

/// Clicks Sign in and lets the view report a signed-in page.
fn sign_in_on_the_page(h: &mut Harness, fake: &Fake, screen: &mut SignInScreen) -> egui::Context {
    let ctx = egui::Context::default();
    h.perform(UiAction::OpenSignIn);
    assert!(wait_until(WAIT, || screen.is_active()));
    frame(&ctx, screen, Vec::new());
    fake.emit(ViewEvent::Ready);
    fake.emit(ViewEvent::Loaded("https://music.youtube.com/".into()));
    frame(&ctx, screen, Vec::new());
    export(fake, &ctx, screen);
    ctx
}

fn export(fake: &Fake, ctx: &egui::Context, screen: &mut SignInScreen) {
    fake.emit(ViewEvent::Exported(Some(Export {
        cookie_header: COOKIE.into(),
        auth_user: 0,
        page_id: None,
    })));
    frame(ctx, screen, Vec::new());
}

fn shows(ctx: &egui::Context, screen: &mut SignInScreen, needle: &str) -> bool {
    wait_until(WAIT, || frame(ctx, screen, Vec::new()).0.iter().any(|(t, _)| t.contains(needle)))
}

fn closes(ctx: &egui::Context, screen: &mut SignInScreen) -> bool {
    wait_until(WAIT, || {
        frame(ctx, screen, Vec::new());
        !screen.is_active()
    })
}

fn old_profile(h: &Harness) -> std::path::PathBuf {
    let path = h.dir.path().join("webview");
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn sign_in_is_stored_survives_a_restart_and_sign_out_removes_it() {
    let secrets = Arc::new(Secrets::in_memory());
    let vault = || Arc::new(SessionVault::with_secrets(Arc::clone(&secrets)));
    let mut first = Harness::new("e2e-first");
    first.controller.set_session_vault(vault());
    let (fake, mut screen) = screen_for(&first);
    let old = old_profile(&first);
    first.api.set_session_verification(&candidate(), Err(ApiError::Offline));
    let ctx = sign_in_on_the_page(&mut first, &fake, &mut screen);
    assert!(shows(&ctx, &mut screen, "Couldn't reach YouTube Music"));
    assert!(screen.is_active() && old.exists());

    first.api.set_session_verification(&candidate(), Ok(listener()));
    click(&ctx, &mut screen, "Try again");
    fake.emit(ViewEvent::Loaded("https://music.youtube.com/".into()));
    export(&fake, &ctx, &mut screen);
    assert!(closes(&ctx, &mut screen));
    assert!(!old.exists(), "stored: the old profile goes");
    first.controller.flush_session_vault();
    drop(first);

    let mut second = Harness::new("e2e-second");
    second.controller.set_session_vault(vault());
    second.api.set_session_verification(&candidate(), Ok(listener()));
    second.controller.restore_stored_session();
    assert_eq!(second.controller.wait_for_confirmed_account(WAIT), Ok(()));
    second.perform(UiAction::SignOut);
    assert!(wait_until(WAIT, || {
        second.controller.flush_session_vault();
        matches!(vault().load(), Stored::SignedOut) && second.controller.current_session().is_none()
    }));
}

#[test]
fn an_unsaved_sign_in_says_so_and_keeps_the_old_profile() {
    // No secret store at all: verified, but nothing can keep it.
    let mut h = Harness::new("e2e-unsaved");
    let (fake, mut screen) = screen_for(&h);
    let old = old_profile(&h);
    h.api.set_session_verification(&candidate(), Ok(listener()));
    let ctx = sign_in_on_the_page(&mut h, &fake, &mut screen);
    assert!(shows(&ctx, &mut screen, "couldn't be saved"));
    click(&ctx, &mut screen, "Continue");
    assert!(closes(&ctx, &mut screen));
    assert!(old.exists() && h.controller.current_session().is_some());
}

#[test]
fn cancel_during_the_check_installs_and_stores_nothing() {
    let secrets = Arc::new(Secrets::in_memory());
    let vault = || Arc::new(SessionVault::with_secrets(Arc::clone(&secrets)));
    let mut h = Harness::new("e2e-cancel");
    h.controller.set_session_vault(vault());
    let (fake, mut screen) = screen_for(&h);
    let old = old_profile(&h);
    let gate = Gate::new();
    h.api.set_session_verification_gated(&candidate(), Ok(listener()), gate.clone());
    let ctx = sign_in_on_the_page(&mut h, &fake, &mut screen);
    assert!(gate.wait_started(WAIT));
    click(&ctx, &mut screen, "Cancel");
    assert!(closes(&ctx, &mut screen));
    // The check answers only after the cancellation has reached the controller.
    std::thread::sleep(Duration::from_millis(500));
    gate.release();
    assert!(wait_until(WAIT, || !h.controller.account_checking()));
    h.controller.flush_session_vault();
    assert!(h.controller.current_session().is_none());
    assert!(!matches!(vault().load(), Stored::Session(_)));
    assert!(old.exists());
}
