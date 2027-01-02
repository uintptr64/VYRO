//! Keeping the stored sign-in alive.
//!
//! Google's short-lived cookies die within hours. They are renewed by request
//! (cheap), and where that is not enough (device-bound sessions) by the app's
//! own browser profile in a view nobody sees. Only a definite answer expires a
//! sign-in, and expiry never deletes it. No cookie or account data is logged.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime};

use ytm_api::{AccountProfile, ApiError, Cancellation, RenewStatus, Renewal, Session};
use ytm_ui::UiEvent;

use super::{
    Controller, Inner, RefreshOutcome, SinkOp, VerifiedCandidate, menu_unread_for,
    stable_account_id,
};
use crate::session::SessionSink;
use crate::sign_in_start::{HiddenAnswer, HiddenRenewal};

/// Between renewal requests, unless Google names another time.
const INTERVAL: Duration = Duration::from_secs(10 * 60);
/// After a renewal that got no answer.
const SOON: Duration = Duration::from_secs(2 * 60);
/// Hidden views in any hour.
const HIDDEN_PER_HOUR: usize = 3;
/// Wait after a failed hidden view, doubled each further time.
const BACK_OFF: Duration = Duration::from_secs(10 * 60);
const HOUR: Duration = Duration::from_secs(60 * 60);
/// How long the browser renewal waits once the service accepted the stored
/// cookies at start: the shortest age renewal is ever scheduled at.
const DEFER: Duration = Duration::from_secs(30 * 60);
const CONFIRM: &str = "Google wants the sign-in confirmed";
const EXPIRED: &str = "Your sign-in expired. Sign in again.";
/// Shown to someone whose sign-in predates the kept browser profile.
const EXPIRED_ONCE: &str =
    "Your sign-in expired. Sign in once more; after that the app can keep you signed in.";

#[derive(Default)]
pub(super) struct State {
    hidden: RwLock<Option<Arc<dyn HiddenRenewal>>>,
    /// Held while a hidden view runs: never two.
    running: Mutex<()>,
    schedule: Mutex<Schedule>,
    timer: AtomicBool,
    prompt: Mutex<Prompt>,
    /// A renewer will be installed once the window exists.
    expected: AtomicBool,
}

/// The "confirm your sign-in" bar.
#[derive(Default)]
struct Prompt {
    shown: bool,
    dismissed: Option<SystemTime>,
}

#[derive(Default)]
struct Schedule {
    next_request: Option<SystemTime>,
    /// The last renewal request was refused.
    refused: bool,
    runs: VecDeque<SystemTime>,
    failures: u32,
    not_before: Option<SystemTime>,
    /// Until then the browser renewal due at start waits; cleared by any
    /// browser renewal.
    deferred: Option<SystemTime>,
}

/// Whether the jar holds a device-bound cookie (name check only).
fn device_bound(session: &Session) -> bool {
    session.has_cookie("__Secure-1PSIDRTS") || session.has_cookie("__Secure-3PSIDRTS")
}

impl Controller {
    /// Installs what renews the session in a hidden view.
    pub fn set_hidden_renewal(&self, hidden: Arc<dyn HiddenRenewal>) {
        *self.inner.renewal.hidden.write().unwrap_or_else(PoisonError::into_inner) = Some(hidden);
    }

    /// This system will install one: wait for it rather than go without.
    pub fn expect_hidden_renewal(&self) {
        self.inner.renewal.expected.store(true, Ordering::Release);
    }

    /// The account looks worse than it was. A postponed browser renewal stops
    /// waiting: the timer's next look renews as usual, under the same caps and
    /// back-off. Nothing else changes, and without a wait nothing happens.
    pub fn account_may_be_downgraded(&self, sign: &str) {
        self.inner.end_deferral(sign);
    }

    /// Renews the session in use if it is due at `now`. Blocking; the app's
    /// own timer calls it.
    pub fn renew_if_due(&self, now: SystemTime) {
        self.inner.renew_if_due(now);
    }
}

impl Inner {
    fn schedule(&self) -> MutexGuard<'_, Schedule> {
        self.renewal.schedule.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Checks every few seconds by the wall clock, so that a wake from sleep
    /// renews at once.
    pub(super) fn start_renewal_timer(self: &Arc<Self>) {
        if self.renewal.timer.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("ytm-session-renew".to_owned()).spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let Some(inner) = weak.upgrade() else { return };
                inner.renew_if_due(SystemTime::now());
            }
        });
    }

    pub(super) fn end_deferral(&self, sign: &str) {
        let mut schedule = self.schedule();
        if schedule.deferred.take().is_some_and(|until| SystemTime::now() < until) {
            ytm_log::info!("hidden renewal: no longer postponed, {sign}");
            // Set by the wait itself, not by Google.
            schedule.next_request = None;
        }
    }

    fn prompt(&self) -> MutexGuard<'_, Prompt> {
        self.renewal.prompt.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Google wants the user. A quiet bar says so; the page opens only on
    /// their click, and a dismissed bar stays away for an hour.
    fn ask_to_confirm(&self, now: SystemTime) {
        let mut prompt = self.prompt();
        let quiet = prompt
            .dismissed
            .is_some_and(|at| now.duration_since(at).is_ok_and(|since| since < HOUR));
        if !prompt.shown && !quiet {
            prompt.shown = true;
            self.emit(UiEvent::ConfirmSignIn(true));
        }
    }

    pub(super) fn withdraw_sign_in_confirmation(&self) {
        if std::mem::take(&mut self.prompt().shown) {
            self.emit(UiEvent::ConfirmSignIn(false));
        }
    }

    pub(super) fn dismiss_sign_in_confirmation(&self) {
        *self.prompt() = Prompt { shown: false, dismissed: Some(SystemTime::now()) };
        self.emit(UiEvent::ConfirmSignIn(false));
    }

    /// The candidate with whatever the account check's reply renewed.
    pub(super) fn with_checked_cookies(&self, session: Session) -> Session {
        self.api.take_verified_cookies(&session).unwrap_or(session)
    }

    /// A rejection nobody is waiting on: the same single renewal, same caps.
    pub(super) fn renew_in_background(self: &Arc<Self>) {
        let (generation, revision) = {
            let state = self.lock();
            if state.session.is_none() || state.sign_out_in_progress || state.account_checking {
                return;
            }
            (state.session_generation, state.session_revision)
        };
        match self.ensure_session_refreshed(generation, revision) {
            RefreshOutcome::NoSession | RefreshOutcome::Rejected => {
                self.expire_session_at_generation(Some(generation));
            }
            RefreshOutcome::Unreachable | RefreshOutcome::RateLimited => {
                let _ = self.kept_after_failed_renewal();
            }
            _ => {}
        }
    }

    pub(super) fn signed_in_by_browser(self: &Arc<Self>) {
        self.withdraw_sign_in_confirmation();
        let now = SystemTime::now();
        if let Some(vault) = self.session_sink.vault() {
            vault.browser_signed_in(now);
        }
        *self.schedule() = Schedule { next_request: Some(now + INTERVAL), ..Schedule::default() };
        self.start_renewal_timer();
    }

    pub(super) fn log_stored(&self, session: &Session) {
        let age = self.session_sink.vault().and_then(|vault| vault.browser_age(SystemTime::now()));
        let age = match age.map(|age| age.as_secs() / 3600) {
            None => "unknown",
            Some(0) => "under 1 h",
            Some(1..=4) => "1-5 h",
            Some(5..=23) => "5-24 h",
            Some(24..=167) => "1-7 days",
            Some(_) => "over 7 days",
        };
        ytm_log::info!(
            "stored sign-in: found yes, age {age}, parts complete, device-bound cookie {}",
            if device_bound(session) { "yes" } else { "no" }
        );
    }

    /// Whether the browser's cookies are old enough to renew ahead of time.
    fn browser_due(&self, session: &Session, refused: bool, now: SystemTime) -> bool {
        let Some(vault) = self.session_sink.vault() else { return false };
        (refused || device_bound(session))
            && vault.browser_age(now).is_none_or(|age| age >= vault.safe_age())
    }

    fn note_rejection(&self, session: &Session) {
        let Some(vault) = self.session_sink.vault() else { return };
        let age = vault.browser_age(SystemTime::now());
        if let Some(age) = age {
            vault.learn_life(age);
        }
        ytm_log::warn!(
            "sign-in rejected at age {} min, device-bound cookie {}",
            age.map_or_else(|| "?".to_owned(), |age| (age.as_secs() / 60).to_string()),
            if device_bound(session) { "yes" } else { "no" }
        );
    }

    /// One renewal request, bounded. What it brought is stored at once.
    fn renew_request(
        &self,
        session: &Session,
        account: &AccountProfile,
        generation: u64,
        now: SystemTime,
    ) -> Renewal {
        let cancel = Cancellation::new();
        let deadline = Instant::now() + self.session_timeout();
        let mut context = Context::from_waker(Waker::noop());
        let mut future = pin!(self.api.renew_session(session, &cancel));
        let renewal = loop {
            if let Poll::Ready(renewal) = Future::poll(future.as_mut(), &mut context) {
                break renewal;
            }
            if Instant::now() >= deadline {
                cancel.cancel();
                break Renewal::failed(RenewStatus::Unreachable);
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let (code, wait) = match renewal.status {
            RenewStatus::Renewed => ("renewed", renewal.next.unwrap_or(INTERVAL)),
            RenewStatus::Refused => ("refused", INTERVAL),
            RenewStatus::RateLimited => ("rate limited", INTERVAL),
            RenewStatus::Unreachable => ("unreachable", SOON),
            RenewStatus::Unsupported => return renewal,
        };
        ytm_log::info!("sign-in renewal by request: {code}");
        {
            let mut schedule = self.schedule();
            schedule.next_request = Some(now + wait);
            match renewal.status {
                RenewStatus::Renewed => schedule.refused = false,
                RenewStatus::Refused => schedule.refused = true,
                _ => {}
            }
        }
        if let Some(renewed) = &renewal.session {
            self.session_sink.keep(&renewed.clone().with_account(account.clone()), generation);
        }
        renewal
    }

    /// One hidden view, unless the cap or a back-off says not now. `None`
    /// when nothing here can renew at all.
    fn renew_hidden(&self, now: SystemTime, reason: &str) -> Option<HiddenAnswer> {
        let installed =
            || self.renewal.hidden.read().unwrap_or_else(PoisonError::into_inner).clone();
        let mut hidden = installed();
        if hidden.is_none() && self.renewal.expected.load(Ordering::Acquire) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while hidden.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                hidden = installed();
            }
            if hidden.is_none() {
                return Some(HiddenAnswer::Unavailable);
            }
        }
        let hidden = hidden?;
        let _running = self.renewal.running.lock().unwrap_or_else(PoisonError::into_inner);
        {
            let mut schedule = self.schedule();
            schedule.runs.retain(|at| now.duration_since(*at).is_ok_and(|age| age < HOUR));
            if schedule.runs.len() >= HIDDEN_PER_HOUR
                || schedule.not_before.is_some_and(|at| now < at)
            {
                ytm_log::info!("hidden renewal: not now");
                return Some(HiddenAnswer::Unavailable);
            }
            schedule.runs.push_back(now);
        }
        ytm_log::info!("hidden renewal: opening, {reason}");
        let started = Instant::now();
        let answer = hidden.renew();
        let code = match &answer {
            HiddenAnswer::Cookies(_) => "renewed",
            HiddenAnswer::NeedsUser => "needs sign-in",
            HiddenAnswer::NoProfile => "no profile",
            HiddenAnswer::Unavailable => "unavailable",
        };
        ytm_log::info!("hidden renewal: {code}, {} ms", started.elapsed().as_millis());
        match answer {
            HiddenAnswer::Cookies(_) => self.withdraw_sign_in_confirmation(),
            HiddenAnswer::NeedsUser => self.ask_to_confirm(now),
            _ => {}
        }
        let mut schedule = self.schedule();
        if matches!(answer, HiddenAnswer::Cookies(_)) {
            schedule.failures = 0;
            schedule.not_before = None;
        } else {
            schedule.not_before = Some(now + BACK_OFF * (1 << schedule.failures.min(3)));
            schedule.failures += 1;
        }
        Some(answer)
    }

    /// The session with the browser's cookies, stored.
    fn take_browser_cookies(
        &self,
        session: &Session,
        account: &AccountProfile,
        generation: u64,
        cookies: String,
        now: SystemTime,
    ) -> Session {
        if let Some(vault) = self.session_sink.vault() {
            vault.browser_signed_in(now);
        }
        {
            let mut schedule = self.schedule();
            schedule.refused = false;
            schedule.deferred = None;
        }
        let renewed = session.with_cookie_header(cookies).with_account(account.clone());
        self.session_sink.keep(&renewed, generation);
        renewed
    }

    fn renew_if_due(self: &Arc<Self>, now: SystemTime) {
        if self.session_sink.vault().is_none() {
            return;
        }
        let (session, generation) = {
            let state = self.lock();
            if state.sign_out_in_progress || state.account_checking {
                return;
            }
            (state.session.clone(), state.session_generation)
        };
        let Some(session) = session else { return };
        let Some(account) = session.account().cloned() else { return };
        let (due, mut refused) = {
            let schedule = self.schedule();
            (schedule.next_request.is_none_or(|at| now >= at), schedule.refused)
        };
        let mut renewed = None;
        if due {
            let renewal = self.renew_request(&session, &account, generation, now);
            refused = renewal.status == RenewStatus::Refused;
            renewed = renewal.session;
        }
        let waiting = self.schedule().deferred.is_some_and(|until| now < until);
        let reason = if refused { "renewal by request refused" } else { "cookies due by age" };
        if !waiting
            && self.browser_due(renewed.as_ref().unwrap_or(&session), refused, now)
            && let Some(HiddenAnswer::Cookies(cookies)) = self.renew_hidden(now, reason)
        {
            renewed = Some(self.take_browser_cookies(&session, &account, generation, cookies, now));
        }
        if let Some(renewed) = renewed
            && renewed.cookie_header() != session.cookie_header()
            && self.session_generation() == generation
        {
            self.replace_same_account_session(renewed);
        }
    }

    /// A request was rejected: renew once before anyone is told.
    pub(super) fn renew_after_rejection(self: &Arc<Self>, generation: u64) -> RefreshOutcome {
        let session = {
            let state = self.lock();
            if state.sign_out_in_progress {
                return RefreshOutcome::SignedOut;
            }
            if state.session_generation != generation {
                return RefreshOutcome::AccountChanged;
            }
            state.session.clone()
        };
        let Some(session) = session else { return RefreshOutcome::SignedOut };
        let Some(account) = session.account().cloned() else { return RefreshOutcome::NoSession };
        self.note_rejection(&session);
        if self.schedule().deferred.take().is_some()
            && let Some(vault) = self.session_sink.vault()
        {
            ytm_log::warn!("rejected after a postponed renewal: renewing at start from now on");
            vault.forbid_defer();
        }
        let now = SystemTime::now();
        let renewal = self.renew_request(&session, &account, generation, now);
        match renewal.status {
            RenewStatus::Unsupported => return RefreshOutcome::NoSession,
            RenewStatus::Unreachable | RenewStatus::RateLimited => {
                return RefreshOutcome::Unreachable;
            }
            RenewStatus::Renewed | RenewStatus::Refused => {}
        }
        if let Some(renewed) = renewal.session
            && renewed.cookie_header() != session.cookie_header()
        {
            match self.verify_and_install_refresh(generation, renewed) {
                RefreshOutcome::Rejected => {}
                RefreshOutcome::Unverified(_) => return RefreshOutcome::Unreachable,
                outcome => return outcome,
            }
        }
        match self.renew_hidden(now, "sign-in rejected") {
            Some(HiddenAnswer::Cookies(cookies)) => {
                let renewed =
                    self.take_browser_cookies(&session, &account, generation, cookies, now);
                match self.verify_and_install_refresh(generation, renewed) {
                    RefreshOutcome::Rejected => {
                        self.ask_to_confirm(now);
                        RefreshOutcome::Unreachable
                    }
                    RefreshOutcome::Unverified(_) => RefreshOutcome::Unreachable,
                    outcome => outcome,
                }
            }
            // Kept: the music and the saved pages stay until the user confirms.
            Some(HiddenAnswer::NeedsUser | HiddenAnswer::Unavailable) => {
                RefreshOutcome::Unreachable
            }
            Some(HiddenAnswer::NoProfile) | None => RefreshOutcome::NoSession,
        }
    }

    /// The client dropped its copy on the rejection; the app's stays.
    pub(super) fn kept_after_failed_renewal(&self) -> ApiError {
        let state = self.lock();
        if let Some(session) = state.session.clone() {
            self.publish_session(SinkOp::Set, Some(session), state.session_generation);
        }
        drop(state);
        if self.prompt().shown {
            // Not the connection's fault: the bar says what to do.
            return ApiError::Unavailable("sign-in to be confirmed".to_owned());
        }
        ApiError::Network("the sign-in could not be renewed yet".to_owned())
    }

    fn timed_check(&self, session: &Session, generation: u64) -> VerifiedCandidate {
        let started = Instant::now();
        let answer = self.verify_candidate_session(session, generation);
        ytm_log::info!("start: account check took {} ms", started.elapsed().as_millis());
        answer
    }

    /// The renewal the check did not wait for, off the start-up's path.
    fn renew_after_start(self: &Arc<Self>, renewed_already: bool) {
        if renewed_already {
            return;
        }
        let weak = Arc::downgrade(self);
        self.runner.spawn(
            "ytm-session-renew-start",
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.renew_if_due(SystemTime::now());
                }
            }),
        );
    }

    /// Confirms a stored sign-in by asking the service who the cookies belong
    /// to, renewing them first. `retry_after` are the waits (seconds) before
    /// automatic new attempts when the service could not be reached.
    pub(super) fn revalidate_stored(
        self: &Arc<Self>,
        mut session: Session,
        stored: AccountProfile,
        mut retry_after: &'static [u64],
    ) {
        let generation = {
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return;
            }
            let unconfirmed = state.account_unconfirmed;
            self.update_account_flags_locked(&mut state, true, unconfirmed, false);
            state.session_generation
        };
        // The check alone is waited for. Cookies that are not bound to a
        // device are judged as stored and renewed once signed in; bound ones,
        // and any the service refuses, are renewed first as before.
        let now = SystemTime::now();
        // Bound ones due by age are checked first too: while the service still
        // accepts them the browser view waits; anything else goes on as before.
        let bound = device_bound(&session);
        let try_defer = bound
            && self.session_sink.vault().is_some_and(|vault| vault.may_defer())
            && self.browser_due(&session, false, now);
        let mut early = (!bound || try_defer)
            .then(|| self.timed_check(&session, generation))
            .filter(|answer| match answer {
                VerifiedCandidate::Rejected => false,
                VerifiedCandidate::SignedIn(profile) if try_defer => {
                    let lost =
                        stored.is_premium && !profile.is_premium && !profile.membership_unknown;
                    if lost {
                        ytm_log::info!("hidden renewal: not postponed, Premium is not reported");
                    }
                    menu_unread_for(profile, &stored)
                        || !lost
                            && stable_account_id(profile)
                                .is_some_and(|id| Some(id) == stable_account_id(&stored))
                }
                _ => !try_defer,
            });
        if try_defer && early.is_some() {
            ytm_log::info!("hidden renewal: postponed, the stored sign-in is still accepted");
            let mut schedule = self.schedule();
            schedule.deferred = Some(now + DEFER);
            schedule.next_request = Some(now + DEFER);
        }
        let renew_first = early.is_none();
        let status = if renew_first {
            let renewal = self.renew_request(&session, &stored, generation, now);
            if let Some(renewed) = renewal.session {
                session = renewed;
            }
            renewal.status
        } else {
            RenewStatus::Unsupported
        };
        let mut hidden_used = false;
        if status != RenewStatus::Unsupported
            && self.browser_due(&session, status == RenewStatus::Refused, now)
            && let Some(HiddenAnswer::Cookies(cookies)) = self.renew_hidden(now, "due at start")
        {
            hidden_used = true;
            session = self.take_browser_cookies(&session, &stored, generation, cookies, now);
        }
        let mut message = EXPIRED;
        let failure = loop {
            let answer = match early.take() {
                Some(answer) => answer,
                None => self.timed_check(&session, generation),
            };
            match answer {
                VerifiedCandidate::SignedIn(profile) if menu_unread_for(&profile, &stored) => {
                    // Logged in, only the menu was unreadable: the stored account
                    // is confirmed, with the membership it had.
                    let session = self.with_checked_cookies(session);
                    self.session_sink
                        .keep(&session.clone().with_account(stored.clone()), generation);
                    self.install_restored(generation, session, stored);
                    self.recheck_membership_later();
                    self.renew_after_start(renew_first);
                    return;
                }
                VerifiedCandidate::SignedIn(profile) => {
                    match (stable_account_id(&profile), stable_account_id(&stored)) {
                        (Some(found), Some(expected)) if found == expected => {
                            let session = self.with_checked_cookies(session);
                            self.session_sink
                                .keep(&session.clone().with_account(stored), generation);
                            self.install_restored(generation, session, profile);
                            self.recheck_membership_later();
                            self.renew_after_start(renew_first);
                            return;
                        }
                        (Some(_), _) => {
                            ytm_log::warn!(
                                "account confirmation failed: mismatch with the stored account"
                            );
                            break None;
                        }
                        (None, _) => {
                            break Some(
                                "response fields missing: channel id, handle and datasyncId"
                                    .to_owned(),
                            );
                        }
                    }
                }
                VerifiedCandidate::Rejected => {
                    if self.session_generation() != generation {
                        return;
                    }
                    ytm_log::warn!("account confirmation failed: the stored sign-in was rejected");
                    self.note_rejection(&session);
                    // Without a renewal the reply says nothing about the session.
                    if matches!(status, RenewStatus::Unreachable | RenewStatus::RateLimited) {
                        break Some("the sign-in could not be renewed yet".to_owned());
                    }
                    if status == RenewStatus::Unsupported {
                        break None;
                    }
                    if hidden_used {
                        self.ask_to_confirm(now);
                        retry_after = &[];
                        break Some(CONFIRM.to_owned());
                    }
                    hidden_used = true;
                    match self.renew_hidden(now, "stored sign-in rejected at start") {
                        Some(HiddenAnswer::Cookies(cookies)) => {
                            session = self
                                .take_browser_cookies(&session, &stored, generation, cookies, now);
                        }
                        Some(HiddenAnswer::NeedsUser) => {
                            retry_after = &[];
                            break Some(CONFIRM.to_owned());
                        }
                        Some(HiddenAnswer::Unavailable) => {
                            break Some("the sign-in could not be renewed yet".to_owned());
                        }
                        Some(HiddenAnswer::NoProfile) => {
                            message = EXPIRED_ONCE;
                            break None;
                        }
                        None => break None,
                    }
                }
                VerifiedCandidate::Unverified(reason) => break Some(reason),
            }
        };
        if self.session_generation() != generation {
            return;
        }
        let Some(reason) = failure else {
            // A definite answer. What is stored stays; the next start asks again.
            {
                let state = self.lock();
                if state.session_generation != generation {
                    return;
                }
                self.publish_session(SinkOp::Set, None, generation);
            }
            self.session_sink.sign_in_expired();
            // Refused: what was read for this account is not shown any more.
            if message != CONFIRM {
                self.lock().pages.clear();
                self.clear_home_cache_async();
            }
            if self.lock().session.is_some() {
                self.expire_session_at_generation(Some(generation));
            } else {
                self.ask_to_sign_in_again(message);
            }
            return;
        };
        ytm_log::warn!("account confirmation failed: {reason}");
        // Keep the stored sign-in: browse with it, but refuse writes.
        let generation = self.install_unconfirmed(generation, session.clone(), stored.clone());
        let (Some(generation), Some((first, rest))) = (generation, retry_after.split_first())
        else {
            return;
        };
        let weak = Arc::downgrade(self);
        let delay = Duration::from_secs(*first);
        let _ = std::thread::Builder::new().name("ytm-account-retry".to_owned()).spawn(move || {
            std::thread::sleep(delay);
            let Some(inner) = weak.upgrade() else { return };
            let still_needed = {
                let state = inner.lock();
                state.session_generation == generation && state.account_context_invalid
            };
            if still_needed {
                inner.revalidate_stored(session, stored, rest);
            }
        });
    }
}
