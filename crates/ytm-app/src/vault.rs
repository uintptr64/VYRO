//! The verified session, kept in the OS secret store so a restart can revalidate
//! it with the native client, without any web view.
//!
//! Only a session whose account was confirmed is written. Windows Credential
//! Manager limits one entry to 2560 bytes and a cookie header is often larger, so
//! the record is split across numbered entries. Nothing here logs a value.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use ytm_api::{AccountProfile, Session};
use ytm_store::{Secrets, SettingsStore};

use crate::session::SessionSink;
use crate::sign_in::{AccountContext, Credentials, SignIn};

const KEY: &str = "youtube.session";
// The entry at `KEY` is `<slot>:<pieces>`. A new record is written to the other
// slot and only then named there, so a crash leaves the old one readable.
/// Marker: signed out or expired, so no "sign in again" prompt on the next start.
const NONE: &str = "none";
/// A file in the app's data directory that overrides a stored record the secret
/// store would not give up. A successful save removes it.
const INACTIVE: &str = "session-inactive";
/// UTF-16 units per entry (two bytes each), below the Windows limit.
const CHUNK: usize = 1200;

/// What is stored for one verified account.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    credentials: Credentials,
    context: AccountContext,
    visitor_data: Option<String>,
    account: AccountProfile,
    /// Unix seconds of the last cookies taken from the browser profile.
    #[serde(default)]
    browser_at: u64,
}

/// How long a session is assumed to last before anything was observed.
const SAFE_AGE: Duration = Duration::from_secs(90 * 60);
/// Minutes a session had lived when it was last rejected.
const LIFE: &str = "session-life";
/// Present once a postponed browser renewal was followed by a rejection: this
/// installation then renews at start, as before.
const NO_DEFER: &str = "session-no-defer";

/// What the secret store holds at startup.
pub enum Stored {
    /// A previously verified session, not yet revalidated.
    Session(Box<(Session, AccountProfile)>),
    /// Signed out or expired on purpose.
    SignedOut,
    /// Nothing was ever stored (or it cannot be read).
    Nothing,
}

/// Reads and writes the stored session.
pub struct SessionVault {
    backing: Backing,
    inactive: Option<PathBuf>,
    browser_at: AtomicU64,
}

enum Backing {
    Store(SettingsStore),
    Secrets(Arc<Secrets>),
}

impl SessionVault {
    /// A vault in `store`'s secret storage.
    pub fn new(store: SettingsStore) -> Self {
        let inactive = Some(store.paths().user_data().join(INACTIVE));
        Self { backing: Backing::Store(store), inactive, browser_at: AtomicU64::new(0) }
    }

    /// A vault in `secrets` itself (tests use an in-memory store).
    pub fn with_secrets(secrets: Arc<Secrets>) -> Self {
        Self { backing: Backing::Secrets(secrets), inactive: None, browser_at: AtomicU64::new(0) }
    }

    /// Keeps the inactive marker in `dir`.
    pub fn marked_in(mut self, dir: &std::path::Path) -> Self {
        self.inactive = Some(dir.join(INACTIVE));
        self
    }

    fn secrets(&self) -> &Secrets {
        match &self.backing {
            Backing::Store(store) => store.secrets(),
            Backing::Secrets(secrets) => secrets,
        }
    }

    fn data_dir(&self) -> Option<&std::path::Path> {
        self.inactive.as_deref().and_then(std::path::Path::parent)
    }

    /// Records that the cookies in use now come from the browser profile.
    pub(crate) fn browser_signed_in(&self, now: SystemTime) {
        self.browser_at.store(unix(now), Ordering::Relaxed);
    }

    /// How old those cookies are; `None` when unknown.
    pub(crate) fn browser_age(&self, now: SystemTime) -> Option<Duration> {
        let at = self.browser_at.load(Ordering::Relaxed);
        (at != 0).then(|| Duration::from_secs(unix(now).saturating_sub(at)))
    }

    /// The age to renew at: before the shortest life seen so far.
    pub(crate) fn safe_age(&self) -> Duration {
        let seen = self
            .data_dir()
            .and_then(|dir| std::fs::read_to_string(dir.join(LIFE)).ok())
            .and_then(|text| text.trim().parse::<u64>().ok());
        seen.map_or(SAFE_AGE, |minutes| {
            Duration::from_secs(minutes * 60 * 3 / 4).clamp(Duration::from_secs(30 * 60), SAFE_AGE)
        })
    }

    pub(crate) fn learn_life(&self, age: Duration) {
        if let Some(dir) = self.data_dir() {
            let _ = std::fs::write(dir.join(LIFE), (age.as_secs() / 60).to_string());
        }
    }

    /// Whether the browser renewal at start may wait for a session the
    /// service still accepts.
    pub(crate) fn may_defer(&self) -> bool {
        self.data_dir().is_some_and(|dir| !dir.join(NO_DEFER).exists())
    }

    pub(crate) fn forbid_defer(&self) {
        if let Some(dir) = self.data_dir() {
            let _ = std::fs::write(dir.join(NO_DEFER), b"");
        }
    }

    /// Loads the stored session.
    pub fn load(&self) -> Stored {
        if self.inactive.as_ref().is_some_and(|marker| marker.exists()) {
            return Stored::SignedOut;
        }
        let secrets = self.secrets();
        let get = |key: &str| secrets.get(key).ok().flatten();
        let Some(header) = get(KEY) else {
            return Stored::Nothing;
        };
        if header == NONE {
            return Stored::SignedOut;
        }
        let record = layout(&header)
            .and_then(|(slot, count)| {
                (0..count).map(|i| get(&piece(slot, i))).collect::<Option<String>>()
            })
            .and_then(|text| serde_json::from_str::<Record>(&text).ok());
        let Some(record) = record else {
            ytm_log::warn!("stored sign-in could not be read back");
            return Stored::Nothing;
        };
        self.browser_at.store(record.browser_at, Ordering::Relaxed);
        let sign_in = SignIn { credentials: record.credentials, context: Some(record.context) };
        let mut session = sign_in.session().with_account(record.account.clone());
        if let Some(visitor_data) = record.visitor_data {
            session = session.with_visitor_data(visitor_data);
        }
        Stored::Session(Box::new((session, record.account)))
    }

    /// Makes [`Self::load`] answer "signed out" from now on, whatever the
    /// secret store does or how long it takes.
    fn mark_inactive(&self) {
        if let Some(marker) = &self.inactive
            && std::fs::write(marker, b"").is_err()
        {
            ytm_log::warn!("could not mark the stored sign-in as inactive");
        }
    }

    /// `newest` holds the number of sign-outs so far, `seen` that number when
    /// this write was asked for.
    fn save(&self, session: &Session, newest: &Mutex<u64>, seen: u64) -> bool {
        let Some(account) = session.account() else { return false };
        let record = Record {
            credentials: Credentials::Cookies(session.cookie_header().to_owned()),
            context: AccountContext {
                auth_user: session.auth_user(),
                page_id: session.page_id().map(str::to_owned),
            },
            visitor_data: session.visitor_data().map(str::to_owned),
            account: account.clone(),
            browser_at: self.browser_at.load(Ordering::Relaxed),
        };
        let Ok(text) = serde_json::to_string(&record) else { return false };
        let mut chunks = vec![String::new()];
        let mut units = 0;
        for ch in text.chars() {
            if units + ch.len_utf16() > CHUNK {
                chunks.push(String::new());
                units = 0;
            }
            units += ch.len_utf16();
            chunks.last_mut().expect("one chunk").push(ch);
        }
        let secrets = self.secrets();
        let old = secrets.get(KEY).ok().flatten().as_deref().and_then(layout);
        let slot = if old.is_some_and(|(slot, _)| slot == 'a') { 'b' } else { 'a' };
        let result = chunks
            .iter()
            .enumerate()
            .try_for_each(|(i, chunk)| secrets.set(&piece(slot, i), Some(chunk)))
            .and_then(|()| secrets.set(KEY, Some(&format!("{slot}:{}", chunks.len()))));
        if result.is_err() {
            ytm_log::warn!("could not store the sign-in; it will be asked for after a restart");
            ytm_log::info!("sign-in saved: no");
            return false;
        }
        {
            // A sign-out asked for since then keeps its marker.
            let newest = newest.lock().unwrap_or_else(PoisonError::into_inner);
            if *newest == seen
                && let Some(marker) = &self.inactive
            {
                let _ = std::fs::remove_file(marker);
            }
        }
        if let Some((slot, count)) = old {
            for i in 0..count {
                let _ = secrets.set(&piece(slot, i), None);
            }
        }
        ytm_log::info!("sign-in saved: yes");
        true
    }

    fn clear(&self) {
        self.mark_inactive();
        crate::migrate::forget_old_sign_in();
        let secrets = self.secrets();
        let header = secrets.get(KEY).ok().flatten();
        // A sign-out asks twice (at the click and when done): write once.
        let holds = |slot| secrets.get(&piece(slot, 0)).ok().flatten().is_some();
        if header.as_deref() == Some(NONE) && !holds('a') && !holds('b') {
            return;
        }
        let old = header.as_deref().and_then(layout);
        if secrets.set(KEY, Some(NONE)).is_err() {
            ytm_log::warn!("could not remove the stored sign-in");
        }
        // Both slots: a crash may have left pieces in the unnamed one.
        for slot in ['a', 'b'] {
            let count = old.map_or(0, |(_, count)| count);
            for i in 0..MAX_PIECES {
                let key = piece(slot, i);
                if i >= count && secrets.get(&key).ok().flatten().is_none() {
                    break;
                }
                let _ = secrets.set(&key, None);
            }
        }
    }

    /// Removes what is stored unless it belongs to `account`.
    fn forget_others(&self, account: &AccountProfile) {
        if let Stored::Session(stored) = self.load()
            && !crate::controller::same_account_profile(&stored.1, account)
        {
            self.clear();
        }
    }
}

const MAX_PIECES: usize = 64;

fn piece(slot: char, index: usize) -> String {
    format!("{KEY}.{slot}.{index}")
}

fn layout(header: &str) -> Option<(char, usize)> {
    let (slot, count) = header.split_once(':')?;
    let slot = slot.chars().next().filter(|slot| matches!(slot, 'a' | 'b'))?;
    Some((slot, count.parse().ok().filter(|count| *count <= MAX_PIECES)?))
}

enum Write {
    Save(Box<Session>, u64, Option<Sender<bool>>),
    Clear,
    ForgetOthers(Box<AccountProfile>, Sender<()>),
    Flush(Sender<()>),
}

/// Forwards session changes and mirrors verified ones into the vault on a writer
/// thread, so no caller waits on the secret store.
pub(crate) struct PersistingSink {
    inner: Arc<dyn SessionSink>,
    writer: OnceLock<(Arc<SessionVault>, Sender<Write>)>,
    /// The newest session generation seen; older changes are never stored.
    latest: Mutex<u64>,
    /// Sign-outs and expiries so far.
    clears: Arc<Mutex<u64>>,
    /// Writes asked for and not yet in the secret store.
    pending: Arc<AtomicUsize>,
}

impl PersistingSink {
    pub(crate) fn new(inner: Arc<dyn SessionSink>) -> Self {
        Self {
            inner,
            writer: OnceLock::new(),
            latest: Mutex::new(0),
            clears: Arc::default(),
            pending: Arc::default(),
        }
    }

    pub(crate) fn attach(&self, vault: Arc<SessionVault>) {
        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&vault);
        let (clears, pending) = (Arc::clone(&self.clears), Arc::clone(&self.pending));
        let spawned =
            std::thread::Builder::new().name("ytm-session-vault".to_owned()).spawn(move || {
                for write in rx {
                    match write {
                        Write::Save(session, seen, done) => {
                            let saved = worker.save(&session, &clears, seen);
                            pending.fetch_sub(1, Ordering::SeqCst);
                            if let Some(done) = done {
                                let _ = done.send(saved);
                            }
                        }
                        Write::Clear => {
                            worker.clear();
                            pending.fetch_sub(1, Ordering::SeqCst);
                        }
                        Write::ForgetOthers(account, done) => {
                            worker.forget_others(&account);
                            pending.fetch_sub(1, Ordering::SeqCst);
                            let _ = done.send(());
                        }
                        Write::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            });
        if spawned.is_ok() {
            let _ = self.writer.set((vault, tx));
        }
    }

    pub(crate) fn vault(&self) -> Option<&Arc<SessionVault>> {
        self.writer.get().map(|(vault, _)| vault)
    }

    /// Whether a change is still on its way into the secret store.
    pub(crate) fn pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst) > 0
    }

    fn send(&self, tx: &Sender<Write>, write: Write) -> bool {
        self.pending.fetch_add(1, Ordering::SeqCst);
        let sent = tx.send(write).is_ok();
        if !sent {
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
        sent
    }

    fn sign_outs(&self) -> u64 {
        *self.clears.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores renewed cookies of the stored account at once, checked or not.
    /// `generation` is the session's: a sign-out since then wins.
    pub(crate) fn keep(&self, session: &Session, generation: u64) {
        let latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((_, tx)) = self.writer.get() else { return };
        if generation < *latest || !session.account().is_some_and(crate::controller::is_identified)
        {
            return;
        }
        self.send(tx, Write::Save(Box::new(session.clone()), self.sign_outs(), None));
    }

    /// Signs the stored session out: marked at once, removed in the background.
    /// `generation` is the one the sign-out is about to start: a renewal of an
    /// older one, published meanwhile, is not stored again.
    pub(crate) fn forget_now(&self, generation: u64) {
        // Also stops renewals of older generations from being stored.
        self.record_at(None, generation);
        let Some((vault, tx)) = self.writer.get() else { return };
        {
            let mut clears = self.clears.lock().unwrap_or_else(PoisonError::into_inner);
            *clears += 1;
            vault.mark_inactive();
        }
        if let Some(dir) = vault.data_dir() {
            ytm_signin::profile::sign_out(dir);
        }
        self.send(tx, Write::Clear);
    }

    /// Waits for queued writes (shutdown and tests; never the UI thread).
    pub(crate) fn flush(&self) {
        let Some((_, tx)) = self.writer.get() else { return };
        let (done, ack) = mpsc::channel();
        if tx.send(Write::Flush(done)).is_ok() {
            let _ = ack.recv_timeout(std::time::Duration::from_secs(3));
        }
    }

    /// Writes a verified session now and says whether it was kept.
    pub(crate) fn save_now(&self, session: Session) -> bool {
        let Some((_, tx)) = self.writer.get() else { return false };
        let (done, saved) = mpsc::channel();
        self.send(tx, Write::Save(Box::new(session), self.sign_outs(), Some(done)))
            && saved.recv_timeout(std::time::Duration::from_secs(10)).unwrap_or(false)
    }

    /// After `account` could not be stored: a restart must not return to
    /// another one.
    pub(crate) fn forget_others(&self, account: AccountProfile) {
        let Some((_, tx)) = self.writer.get() else { return };
        let (done, ack) = mpsc::channel();
        if self.send(tx, Write::ForgetOthers(Box::new(account), done)) {
            let _ = ack.recv_timeout(std::time::Duration::from_secs(10));
        }
    }

    /// Records a change unless a newer generation was already recorded.
    fn record_at(&self, session: Option<&Session>, generation: u64) {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        if generation != 0 && generation < *latest {
            return;
        }
        *latest = (*latest).max(generation);
        self.record(session);
    }

    fn record(&self, session: Option<&Session>) {
        let Some((_, tx)) = self.writer.get() else { return };
        // Nothing but a sign-out removes what is stored: an expiry keeps it, and
        // an unverified or still checked session does not replace it.
        let Some(session) = session.filter(|session| {
            session.account_context_valid()
                && session.account().is_some_and(crate::controller::is_identified)
        }) else {
            return;
        };
        self.send(tx, Write::Save(Box::new(session.clone()), self.sign_outs(), None));
    }
}

fn unix(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

impl SessionSink for PersistingSink {
    fn account_known(&self, stored: Option<Session>) {
        self.inner.account_known(stored);
    }

    fn sign_in_expired(&self) {
        self.inner.sign_in_expired();
    }

    fn set_session(&self, session: Option<Session>) {
        self.record(session.as_ref());
        self.inner.set_session(session);
    }

    fn rotate_session(&self, session: Session) {
        self.record(Some(&session));
        self.inner.rotate_session(session);
    }

    fn set_session_at(&self, session: Option<Session>, generation: u64) {
        self.record_at(session.as_ref(), generation);
        self.inner.set_session_at(session, generation);
    }

    fn rotate_session_at(&self, session: Session, generation: u64) {
        self.record_at(Some(&session), generation);
        self.inner.rotate_session_at(session, generation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ignore;

    impl SessionSink for Ignore {
        fn set_session(&self, _session: Option<Session>) {}
    }

    #[test]
    fn a_renewal_older_than_the_sign_out_is_not_stored() {
        let vault = Arc::new(SessionVault::with_secrets(Arc::new(Secrets::in_memory())));
        let sink = PersistingSink::new(Arc::new(Ignore));
        sink.attach(Arc::clone(&vault));
        let session =
            Session::from_cookie_header("SAPISID=synthetic").with_account(AccountProfile {
                name: "Listener".into(),
                handle: Some("@listener".into()),
                channel_id: None,
                datasync_id: None,
                avatar: None,
                is_premium: false,
                membership_unknown: false,
            });
        sink.set_session_at(Some(session.clone()), 1);
        sink.forget_now(2);
        sink.rotate_session_at(session, 1);
        sink.flush();
        assert!(matches!(vault.load(), Stored::SignedOut));
    }

    /// Fails every write after the first `writes_left`.
    struct Crashing(Arc<Mutex<std::collections::BTreeMap<String, String>>>, Arc<Mutex<usize>>);

    impl ytm_store::secrets::KeyringBackend for Crashing {
        fn probe(&self) -> bool {
            true
        }
        fn get(&self, _: &str, user: &str) -> Result<Option<String>, String> {
            Ok(self.0.lock().unwrap().get(user).cloned())
        }
        fn set(&self, _: &str, user: &str, value: &str) -> Result<(), String> {
            let mut left = self.1.lock().unwrap();
            *left = left.checked_sub(1).ok_or("crash")?;
            self.0.lock().unwrap().insert(user.to_owned(), value.to_owned());
            Ok(())
        }
        fn delete(&self, _: &str, user: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(user);
            Ok(())
        }
    }

    #[test]
    fn a_crash_between_the_split_writes_leaves_the_previous_set_whole() {
        let map = Arc::new(Mutex::new(Default::default()));
        let left = Arc::new(Mutex::new(usize::MAX));
        let vault = || {
            let keyring = Crashing(Arc::clone(&map), Arc::clone(&left));
            SessionVault::with_secrets(Arc::new(Secrets::discover_with(
                PathBuf::new(),
                Box::new(keyring),
                false,
            )))
        };
        let session = |fill: &str| {
            Session::from_cookie_header(format!("SAPISID={}", fill.repeat(3000))).with_account(
                AccountProfile {
                    name: "Listener".into(),
                    handle: Some("@listener".into()),
                    channel_id: None,
                    datasync_id: None,
                    avatar: None,
                    is_premium: false,
                    membership_unknown: false,
                },
            )
        };
        let stored = |vault: SessionVault| match vault.load() {
            Stored::Session(stored) => stored.0.cookie_header().to_owned(),
            _ => panic!("nothing stored"),
        };
        let clears = Mutex::new(0);
        assert!(vault().save(&session("a"), &clears, 0));
        // Three pieces and the header: crash before each of them.
        for writes in 0..4 {
            *left.lock().unwrap() = writes;
            assert!(!vault().save(&session("b"), &clears, 0), "{writes}");
            *left.lock().unwrap() = usize::MAX;
            assert_eq!(stored(vault()), session("a").cookie_header(), "{writes}");
        }
        assert!(vault().save(&session("b"), &clears, 0));
        assert_eq!(stored(vault()), session("b").cookie_header());
    }
}
