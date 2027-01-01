//! A session installed by the async stored-sign-in restore must reach the API
//! client sink before any background request can use it.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Gate, Harness, wait_until};
use ytm_api::{AccountProfile, AccountState, Cancellation, Session};
use ytm_app::sign_in::{Credentials, SignIn};
use ytm_app::vault::SessionVault;
use ytm_store::Secrets;
use ytm_ui::UiEvent;

const WAIT: Duration = Duration::from_secs(8);
const COOKIE: &str = "SAPISID=synthetic";

fn account(handle: &str) -> AccountProfile {
    AccountProfile {
        name: "Listener".into(),
        handle: Some(handle.into()),
        channel_id: None,
        datasync_id: None,
        avatar: None,
        is_premium: true,
        membership_unknown: false,
    }
}

fn vault(secrets: &Arc<Secrets>) -> Arc<SessionVault> {
    Arc::new(SessionVault::with_secrets(Arc::clone(secrets)))
}

#[test]
fn async_restore_delivers_the_session_before_warm_up_requests() {
    let secrets = Arc::new(Secrets::in_memory());
    {
        let first = Harness::new("restore-race-first");
        first.controller.set_session_vault(vault(&secrets));
        let session = Session::from_cookie_header(COOKIE);
        first.api.set_session_verification(&session, Ok(AccountState::SignedIn(account("@first"))));
        let sign_in = SignIn { credentials: Credentials::Cookies(COOKIE.into()), context: None };
        first
            .controller
            .submit_sign_in(sign_in)
            .recv_timeout(WAIT)
            .expect("answer")
            .expect("accepted");
        first.controller.flush_session_vault();
    }
    let h = Harness::new("restore-race-second");
    h.controller.set_session_vault(vault(&secrets));
    let session = Session::from_cookie_header(COOKIE);
    h.api.set_session_verification(&session, Ok(AccountState::SignedIn(account("@first"))));
    h.api.set_require_active_session(true);
    let gate = Gate::new();
    let once = std::sync::atomic::AtomicBool::new(true);
    let delivery_gate = Arc::clone(&gate);
    h.sink.set_probe(Arc::new(move || {
        if once.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let cancel = Cancellation::new();
            let _ = delivery_gate.wait(&cancel);
        }
    }));
    h.controller.restore_stored_session_async();
    h.controller.start_warm_up(Duration::from_millis(10));
    assert!(gate.wait_started(WAIT), "session delivery never started");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(h.api.auth_calls("library"), 0, "a library request raced ahead of session delivery");
    assert_eq!(h.api.auth_calls("history"), 0, "a history request raced ahead of session delivery");
    assert!(h.controller.current_session().is_some(), "session expired before delivery finished");
    assert!(!matches!(h.controller.account(), AccountState::Expired));
    gate.release();
    assert!(
        wait_until(WAIT, || h.api.auth_calls("library") >= 1 && h.api.auth_calls("history") >= 1),
        "warm-up did not load after delivery: library={} history={}",
        h.api.auth_calls("library"),
        h.api.auth_calls("history")
    );
    assert!(wait_until(WAIT, || h.controller.wait_for_confirmed_account(WAIT).is_ok()));
    assert!(h.controller.current_session().is_some());
    assert!(!matches!(h.controller.account(), AccountState::Expired));
    let events = h.channel.drain();
    assert!(
        !events.iter().any(|event| matches!(event, UiEvent::Account(AccountState::Expired))),
        "spurious expiry: {events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            UiEvent::Notice(toast) if toast.text(1).contains("sign-in expired")
        )),
        "spurious expiry toast: {events:?}"
    );
}
