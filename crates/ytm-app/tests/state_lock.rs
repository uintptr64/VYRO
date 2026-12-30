//! The controller must not call anything outside itself while its state lock is
//! held: a sink or a wake callback that needs the controller would deadlock.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use common::{Harness, SessionCall, wait_until};
use ytm_api::{AccountProfile, AccountState, Session};
use ytm_ui::UiAction;

const WAIT: Duration = Duration::from_secs(4);

fn profile(name: &str, channel_id: &str, premium: bool) -> AccountProfile {
    AccountProfile {
        name: name.into(),
        handle: None,
        channel_id: Some(channel_id.into()),
        datasync_id: None,
        avatar: None,
        is_premium: premium,
        membership_unknown: false,
    }
}

fn host_session(cookie: &str) -> Session {
    Session::from_cookie_header(cookie)
}

#[test]
fn sinks_and_wake_callbacks_can_reach_the_controller() {
    let h = Harness::new("state-lock-probe");
    let runs = Arc::new(AtomicUsize::new(0));
    let blocked = Arc::new(AtomicUsize::new(0));
    let controller = h.controller.clone();
    let probe: Arc<dyn Fn() + Send + Sync> = {
        let (runs, blocked) = (Arc::clone(&runs), Arc::clone(&blocked));
        Arc::new(move || {
            runs.fetch_add(1, Ordering::SeqCst);
            let controller = controller.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(controller.account());
            });
            if rx.recv_timeout(Duration::from_secs(2)).is_err() {
                blocked.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    h.sink.set_probe(Arc::clone(&probe));
    h.channel.set_wake(probe);

    let verified = |cookie: &str, id: &str| {
        let session = host_session(cookie);
        h.api.set_session_verification(
            &session,
            Ok(AccountState::SignedIn(profile("Listener", id, false))),
        );
        session
    };
    // First account, a renewal of it, then another account.
    h.controller.set_session(verified("SAPISID=first", "UC_A"));
    h.controller.set_session(verified("SAPISID=first-renewed", "UC_A"));
    h.controller.rotate_session(host_session("SAPISID=first-rotated"));
    h.controller.set_session(verified("SAPISID=second", "UC_B"));
    h.controller.sign_out();
    assert!(wait_until(WAIT, || h.controller.current_session().is_none()));
    // A sign-in that is refused expires the state.
    let refused = host_session("SAPISID=refused");
    h.api.set_session_verification(&refused, Ok(AccountState::Expired));
    h.controller.set_session(refused);

    assert!(runs.load(Ordering::SeqCst) > 0);
    assert_eq!(blocked.load(Ordering::SeqCst), 0, "called with the state lock held");
}

#[test]
fn a_sign_out_that_overtakes_an_install_does_not_deadlock() {
    let h = Harness::new("state-lock-overtaken");
    let verified = |cookie: &str| {
        let session = host_session(cookie);
        h.api.set_session_verification(
            &session,
            Ok(AccountState::SignedIn(profile("Listener", "UC_A", false))),
        );
        session
    };
    h.controller.set_session(verified("SAPISID=first"));
    // The install tells the sink before it verifies: sign out right there.
    let controller = h.controller.clone();
    let once = AtomicBool::new(true);
    h.sink.set_probe(Arc::new(move || {
        if once.swap(false, Ordering::SeqCst) {
            controller.sign_out();
            assert!(wait_until(WAIT, || controller.current_session().is_none()));
        }
    }));
    let second = verified("SAPISID=first-again");
    let controller = h.controller.clone();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || done.send(controller.set_session(second)));
    assert!(finished.recv_timeout(WAIT).is_ok(), "the install never returned");
    assert!(h.controller.current_session().is_none());
    assert_eq!(h.controller.account(), AccountState::SignedOut);
}

/// Quit while the signing-out thread has queued the change but not delivered it.
#[test]
fn a_quit_flush_delivers_a_sign_out_still_waiting_on_the_gate() {
    let mut h = Harness::new("flush-queued");
    h.controller.set_session(Session::from_cookie_header("SAPISID=synthetic"));
    assert!(wait_until(WAIT, || h.controller.current_session().is_some()));
    let held = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let waker = Arc::clone(&held);
    h.channel.set_wake(Arc::new(move || {
        if std::thread::current().name() != Some("ytm-host-sign-out") {
            return;
        }
        let (flags, changed) = &*waker;
        let mut flags = flags.lock().unwrap();
        if !flags.0 {
            flags.0 = true;
            changed.notify_all();
            let _released = changed.wait_while(flags, |flags| !flags.1).unwrap();
        }
    }));
    h.perform(UiAction::SignOut);
    let (flags, changed) = &*held;
    drop(changed.wait_while(flags.lock().unwrap(), |flags| !flags.0).unwrap());
    let signed_out = || h.sink.calls().last() == Some(&SessionCall::Set(None));
    assert!(!signed_out(), "the change should still be queued");
    h.controller.flush_session_vault();
    let delivered = signed_out();
    flags.lock().unwrap().1 = true;
    changed.notify_all();
    assert!(delivered, "quit lost the sign-out");
}
