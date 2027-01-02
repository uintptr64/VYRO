//! A verified sign-in survives a restart and is revalidated by the native client,
//! without any web view. Every identity and cookie here is synthetic.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;
use ytm_core::Command;

use common::{Harness, wait_until};
use ytm_api::{AccountProfile, AccountState, ApiError, Session};
use ytm_app::sign_in::{AccountContext, Credentials, SignIn, SignInError};
use ytm_app::vault::{SessionVault, Stored};
use ytm_store::{KeyringBackend, MemoryKeyring, Secrets};
use ytm_ui::{UiAction, UiEvent};

const WAIT: Duration = Duration::from_secs(4);
const COOKIE: &str = "SAPISID=synthetic";

fn profile(handle: Option<&str>, datasync: Option<&str>) -> AccountProfile {
    AccountProfile {
        name: "Listener".into(),
        handle: handle.map(str::to_owned),
        channel_id: None,
        datasync_id: datasync.map(str::to_owned),
        avatar: None,
        is_premium: true,
        membership_unknown: false,
    }
}

fn accept(
    h: &Harness,
    account: &AccountProfile,
    cookie: &str,
    context: Option<AccountContext>,
) -> bool {
    let mut session = Session::from_cookie_header(cookie);
    if let Some(context) = &context {
        session = session.with_auth_user(context.auth_user);
        if let Some(page) = &context.page_id {
            session = session.with_page_id(page.clone());
        }
    }
    h.api.set_session_verification(&session, Ok(AccountState::SignedIn(account.clone())));
    submit(h, SignIn { credentials: Credentials::Cookies(cookie.into()), context }).is_ok()
}

fn submit(h: &Harness, sign_in: SignIn) -> Result<(), SignInError> {
    h.controller.submit_sign_in(sign_in).recv_timeout(WAIT).expect("an answer in time")
}

fn exported(cookie: &str) -> SignIn {
    SignIn::from_page_export(cookie.into(), true, 0, None).unwrap()
}

/// A first run that signs in, then a second run on the same secret storage.
fn restarted(
    name: &str,
    account: &AccountProfile,
    context: Option<AccountContext>,
) -> (Vaulted, Harness) {
    let secrets = Arc::new(Secrets::in_memory());
    let first = Harness::new(&format!("{name}-first"));
    first.controller.set_session_vault(vault(&secrets));
    assert!(accept(&first, account, COOKIE, context));
    first.controller.flush_session_vault();
    let second = Harness::new(&format!("{name}-second"));
    second.controller.set_session_vault(vault(&secrets));
    (secrets, second)
}

type Vaulted = Arc<Secrets>;

fn vault(secrets: &Vaulted) -> Arc<SessionVault> {
    Arc::new(SessionVault::with_secrets(Arc::clone(secrets)))
}

/// A harness with its own in-memory secret storage.
fn with_vault(name: &str) -> (Harness, Vaulted) {
    let h = Harness::new(name);
    let secrets = Arc::new(Secrets::in_memory());
    h.controller.set_session_vault(vault(&secrets));
    (h, secrets)
}

fn stored(secrets: &Vaulted) -> Option<Session> {
    match vault(secrets).load() {
        Stored::Session(stored) => Some(stored.0),
        _ => None,
    }
}

fn reply(h: &Harness, session: &Session, result: Result<AccountState, ApiError>) {
    h.api.set_session_verification(session, result);
}

fn candidate(slot: u32, page: Option<&str>) -> Session {
    let session = Session::from_cookie_header(COOKIE).with_auth_user(slot);
    match page {
        Some(page) => session.with_page_id(page),
        None => session,
    }
}

fn brand() -> Option<AccountContext> {
    Some(AccountContext { auth_user: 1, page_id: Some("BRAND_PAGE".into()) })
}

#[test]
fn restart_revalidates_the_stored_sign_in_without_a_web_view() {
    let account = profile(Some("@brand"), None);
    let (_, second) = restarted("restore", &account, brand());
    reply(&second, &candidate(1, Some("BRAND_PAGE")), Ok(AccountState::SignedIn(account.clone())));
    second.controller.restore_stored_session();
    assert_eq!(second.controller.wait_for_confirmed_account(WAIT), Ok(()));
    let session = second.controller.current_session().unwrap();
    assert_eq!((session.auth_user(), session.page_id()), (1, Some("BRAND_PAGE")));
    assert!(second.host.calls().is_empty(), "{:?}", second.host.calls());
    assert_eq!(second.host.refresh_calls(), 0);
}

#[test]
fn a_long_cookie_header_is_stored_in_pieces_and_read_back() {
    let (h, secrets) = with_vault("vault-long");
    let long = format!("{COOKIE}; PADDING={}", "p".repeat(9000));
    assert!(accept(&h, &profile(Some("@listener"), None), &long, None));
    h.controller.flush_session_vault();
    assert_eq!(stored(&secrets).unwrap().cookie_header(), long);
    let pieces: Vec<String> = ["youtube.session.a.0", "youtube.session.b.0"]
        .iter()
        .filter_map(|key| secrets.get(key).unwrap())
        .collect();
    assert!(!pieces.is_empty());
    // Windows Credential Manager takes at most 2560 bytes per entry.
    assert!(pieces.iter().all(|piece| piece.encode_utf16().count() * 2 <= 2560));
}

#[test]
fn an_account_without_a_handle_is_confirmed_by_its_datasync_id() {
    let account = profile(None, Some("100000000000000000001||"));
    let (_, second) = restarted("datasync", &account, None);
    reply(&second, &candidate(0, None), Ok(AccountState::SignedIn(account)));
    second.controller.restore_stored_session();
    assert_eq!(second.controller.wait_for_confirmed_account(WAIT), Ok(()));
}

#[test]
fn an_account_without_any_identifier_is_not_stored_and_says_why() {
    let (h, secrets) = with_vault("vault-nothing");
    reply(&h, &candidate(0, None), Ok(AccountState::SignedIn(profile(None, None))));
    let error = submit(&h, exported(COOKIE)).unwrap_err();
    assert_eq!(error, SignInError::NoAccountIdentity);
    assert!(error.to_string().contains("channel, handle or account id"), "{error}");
    h.controller.flush_session_vault();
    assert!(stored(&secrets).is_none());
    assert!(h.controller.current_session().is_none());
}

#[test]
fn renewed_cookies_replace_the_stored_ones() {
    let (h, secrets) = with_vault("vault-renewed");
    assert!(accept(&h, &profile(Some("@listener"), None), COOKIE, None));
    let current = h.controller.current_session().unwrap();
    let renewed = Session::from_cookie_header("SAPISID=renewed")
        .with_account(current.account().unwrap().clone());
    h.controller.apply_client_rotation(renewed);
    h.controller.flush_session_vault();
    assert_eq!(stored(&secrets).unwrap().cookie_header(), "SAPISID=renewed");
}

#[test]
fn an_expired_sign_in_is_kept_and_announced_once() {
    let account = profile(Some("@listener"), None);
    let (secrets, second) = restarted("expired", &account, None);
    reply(&second, &candidate(0, None), Ok(AccountState::Expired));
    second.controller.restore_stored_session();
    assert_eq!(second.controller.account(), AccountState::Expired);
    assert!(second.controller.current_session().is_none(), "signed-out use continues");
    let events = second.events_until(WAIT, |events| !events.is_empty());
    let asked = events
        .iter()
        .filter(|e| matches!(e, UiEvent::Notice(t) if t.text(1).contains("sign-in expired")))
        .count();
    assert_eq!(asked, 1, "{events:?}");
    second.controller.flush_session_vault();
    assert!(stored(&secrets).is_some(), "only a sign-out removes it");
}

#[test]
fn a_different_account_behind_the_stored_cookies_is_not_installed() {
    let (secrets, second) = restarted("mismatch", &profile(Some("@first"), None), None);
    reply(&second, &candidate(0, None), Ok(AccountState::SignedIn(profile(Some("@other"), None))));
    second.controller.restore_stored_session();
    assert!(second.controller.current_session().is_none());
    second.controller.flush_session_vault();
    assert!(stored(&secrets).is_some(), "only a sign-out removes it");
}

#[test]
fn offline_keeps_the_stored_sign_in_but_refuses_writes_until_retried() {
    let account = profile(Some("@listener"), None);
    let (secrets, second) = restarted("offline", &account, None);
    reply(&second, &candidate(0, None), Err(ApiError::Offline));
    second.controller.restore_stored_session();
    assert!(second.controller.account_context_invalid());
    assert!(!second.controller.current_session().unwrap().account_context_valid());
    assert!(second.controller.wait_for_confirmed_account(WAIT).is_err());
    second.controller.flush_session_vault();
    assert!(stored(&secrets).is_some());

    reply(&second, &candidate(0, None), Ok(AccountState::SignedIn(account)));
    second.controller.retry_account_verification();
    assert!(wait_until(WAIT, || !second.controller.account_context_invalid()
        && !second.controller.account_checking()));
    assert_eq!(second.controller.wait_for_confirmed_account(WAIT), Ok(()));
}

#[test]
fn signing_out_removes_the_stored_sign_in() {
    let (mut h, secrets) = with_vault("vault-sign-out");
    assert!(accept(&h, &profile(Some("@listener"), None), COOKIE, None));
    h.perform(UiAction::SignOut);
    assert!(wait_until(WAIT, || h.controller.current_session().is_none()));
    assert!(wait_until(WAIT, || {
        h.controller.flush_session_vault();
        matches!(vault(&secrets).load(), Stored::SignedOut)
    }));
    assert!(secrets.get("youtube.session.a.0").unwrap().is_none());
}

#[test]
fn switching_accounts_starts_a_new_generation_and_replaces_the_stored_one() {
    let (h, secrets) = with_vault("vault-switch");
    assert!(accept(&h, &profile(Some("@first"), None), COOKIE, None));
    let generation = h.controller.session_generation();
    assert!(accept(&h, &profile(Some("@second"), None), "SAPISID=second", brand()));
    assert!(h.controller.session_generation() > generation);
    h.controller.flush_session_vault();
    let kept = stored(&secrets).unwrap();
    assert_eq!((kept.cookie_header(), kept.page_id()), ("SAPISID=second", Some("BRAND_PAGE")));
}

#[test]
fn the_page_export_is_checked_before_anything_is_sent() {
    let export = |cookie: &str, logged_in, index, page: Option<&str>| {
        SignIn::from_page_export(cookie.into(), logged_in, index, page.map(str::to_owned)).err()
    };
    assert_eq!(export(COOKIE, false, 0, None), Some(SignInError::NotSignedIn));
    assert_eq!(export("OTHER=1", true, 0, None), Some(SignInError::MissingCookies));
    assert_eq!(export(COOKIE, true, 100, None), Some(SignInError::InvalidContext));
    assert_eq!(export(COOKIE, true, 0, Some("a b")), Some(SignInError::InvalidContext));
    assert_eq!(export("__Secure-3PAPISID=synthetic", true, 1, Some("BRAND_PAGE")), None);
}

#[test]
fn a_refused_sign_in_gives_the_reason_and_stores_nothing() {
    let (h, secrets) = with_vault("vault-refused");
    reply(&h, &candidate(0, None), Ok(AccountState::Expired));
    assert_eq!(submit(&h, exported(COOKIE)), Err(SignInError::Rejected));
    reply(&h, &candidate(0, None), Err(ApiError::Offline));
    assert_eq!(submit(&h, exported(COOKIE)), Err(SignInError::Unreachable));
    reply(&h, &candidate(0, None), Ok(AccountState::SignedIn(profile(None, None))));
    assert_eq!(submit(&h, exported(COOKIE)), Err(SignInError::NoAccountIdentity));
    h.controller.flush_session_vault();
    assert!(stored(&secrets).is_none());
    assert!(h.controller.current_session().is_none());
}

/// Secret storage whose writes start failing part way.
struct Failing {
    inner: MemoryKeyring,
    writes_left: Arc<Mutex<usize>>,
    deletes_fail: Arc<Mutex<bool>>,
}

impl KeyringBackend for Failing {
    fn probe(&self) -> bool {
        true
    }

    fn get(&self, service: &str, user: &str) -> Result<Option<String>, String> {
        self.inner.get(service, user)
    }

    fn set(&self, service: &str, user: &str, value: &str) -> Result<(), String> {
        {
            let mut left = self.writes_left.lock().unwrap();
            *left = left.checked_sub(1).ok_or("synthetic failure")?;
        }
        self.inner.set(service, user, value)
    }

    fn delete(&self, service: &str, user: &str) -> Result<(), String> {
        if *self.deletes_fail.lock().unwrap() {
            return Err("synthetic failure".into());
        }
        self.inner.delete(service, user)
    }
}

#[test]
fn an_interrupted_write_keeps_the_previous_sign_in() {
    let writes_left = Arc::new(Mutex::new(usize::MAX));
    let keyring = Failing {
        inner: MemoryKeyring::default(),
        writes_left: Arc::clone(&writes_left),
        deletes_fail: Arc::default(),
    };
    let secrets =
        Arc::new(Secrets::discover_with(std::path::PathBuf::new(), Box::new(keyring), false));
    let h = Harness::new("vault-interrupted");
    h.controller.set_session_vault(vault(&secrets));
    let account = profile(Some("@listener"), None);
    let first = format!("{COOKIE}; PADDING={}", "a".repeat(3000));
    assert!(accept(&h, &account, &first, None));
    // One more piece can be written, then storage fails.
    *writes_left.lock().unwrap() = 1;
    let second = format!("{COOKIE}; PADDING={}", "b".repeat(3000));
    let session = Session::from_cookie_header(second.as_str()).with_auth_user(0);
    reply(&h, &session, Ok(AccountState::SignedIn(account)));
    assert_eq!(submit(&h, exported(&second)), Err(SignInError::NotStored));
    assert_eq!(stored(&secrets).unwrap().cookie_header(), first);
}

/// Signs in one account, then another while storage fails; returns what a
/// restart would find.
fn switch_without_storage(name: &str, deletes_fail: bool) -> Stored {
    let writes_left = Arc::new(Mutex::new(usize::MAX));
    let deletes = Arc::new(Mutex::new(false));
    let keyring = Failing {
        inner: MemoryKeyring::default(),
        writes_left: Arc::clone(&writes_left),
        deletes_fail: Arc::clone(&deletes),
    };
    let secrets =
        Arc::new(Secrets::discover_with(std::path::PathBuf::new(), Box::new(keyring), false));
    let h = Harness::new(name);
    let marked = || SessionVault::with_secrets(Arc::clone(&secrets)).marked_in(h.dir.path());
    h.controller.set_session_vault(Arc::new(marked()));
    assert!(accept(&h, &profile(Some("@first"), None), COOKIE, None));
    h.controller.flush_session_vault();
    assert!(matches!(marked().load(), Stored::Session(_)));
    *writes_left.lock().unwrap() = 0;
    *deletes.lock().unwrap() = deletes_fail;
    let second = "SAPISID=second";
    let session = Session::from_cookie_header(second).with_auth_user(0);
    reply(&h, &session, Ok(AccountState::SignedIn(profile(Some("@second"), None))));
    assert_eq!(submit(&h, exported(second)), Err(SignInError::NotStored));
    h.controller.flush_session_vault();
    marked().load()
}

#[test]
fn an_unstored_switch_removes_the_other_accounts_sign_in() {
    assert!(!matches!(switch_without_storage("vault-switch", false), Stored::Session(_)));
}

#[test]
fn a_sign_in_that_cannot_be_removed_is_marked_inactive() {
    assert!(matches!(switch_without_storage("vault-stuck", true), Stored::SignedOut));
}

#[test]
fn start_up_hands_over_the_stored_sign_in_before_checking_it() {
    let account = profile(Some("@listener"), None);
    let (_, second) = restarted("early", &account, None);
    reply(&second, &candidate(0, None), Ok(AccountState::SignedIn(account)));
    second.controller.restore_stored_session();
    let known = second.sink.known.lock().unwrap().clone();
    assert_eq!(known, vec![Some((COOKIE.to_owned(), false))]);

    let (nothing, _) = with_vault("early-nothing");
    nothing.controller.restore_stored_session();
    assert_eq!(*nothing.sink.known.lock().unwrap(), vec![None]);
}

#[test]
fn pressing_play_checks_an_unconfirmed_account_again() {
    let account = profile(Some("@listener"), None);
    let (_, second) = restarted("play-recheck", &account, None);
    reply(&second, &candidate(0, None), Err(ApiError::Offline));
    second.controller.restore_stored_session();
    assert!(second.controller.account_context_invalid());
    reply(&second, &candidate(0, None), Ok(AccountState::SignedIn(account)));
    second.controller.execute_command(Command::Play);
    assert!(wait_until(WAIT, || !second.controller.account_context_invalid()
        && !second.controller.account_checking()));
}

#[test]
fn a_logged_in_answer_with_an_unreadable_menu_confirms_the_stored_account() {
    let account = profile(Some("@listener"), None);
    let (_, second) = restarted("menu", &account, None);
    let unread = AccountProfile::menu_unread(None);
    reply(&second, &candidate(0, None), Ok(AccountState::SignedIn(unread)));
    second.controller.restore_stored_session();
    assert_eq!(second.controller.wait_for_confirmed_account(WAIT), Ok(()));
    let session = second.controller.current_session().unwrap();
    assert_eq!(session.account(), Some(&account));
}

#[test]
fn an_unstated_membership_is_not_a_no_and_is_asked_about_again() {
    let (h, _) = with_vault("menu-new");
    h.controller.set_membership_recheck_delay(Duration::from_millis(100));
    let unread = AccountProfile::menu_unread(Some("100000000000000000001||".into()));
    reply(&h, &candidate(0, None), Ok(AccountState::SignedIn(unread)));
    submit(&h, exported(COOKIE)).unwrap();
    let first = h.controller.current_session().unwrap();
    assert!(first.account().unwrap().membership_unknown);
    let known = profile(Some("@listener"), Some("100000000000000000001||"));
    reply(&h, &candidate(0, None), Ok(AccountState::SignedIn(known)));
    assert!(wait_until(WAIT, || h.controller.current_session().is_some_and(|session| {
        session.account().is_some_and(|p| p.is_premium && !p.membership_unknown)
    })));
}
