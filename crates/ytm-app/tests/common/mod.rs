#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use ytm_api::testing::block_on;
use ytm_api::{
    AccountState, AlbumPage, ApiError, ApiFuture, ArtistPage, Cancellation, CreatePlaylistRequest,
    DeletePlaylistRequest, DemoApi, ExplorePage, HistoryPage, HomePage, LibraryPage,
    LibrarySection, LibraryTarget, LikeState, LikeTarget, LyricsLink, MusicApi, PageToken,
    PlayReport, PlaylistEdit, PlaylistPage, PlaylistSummary, QueuePage, SearchFilter, SearchPage,
    Session, Track,
};
use ytm_app::controller::{Controller, ControllerConfig, DemoHostControl, HostControl};
pub use ytm_app::lifecycle::RecordingWindowBackend;
use ytm_app::lifecycle::{Lifecycle, LifecycleConfig};
use ytm_app::session::SessionSink;
use ytm_app::{NullSessionSink, TaskRunner, ThreadTaskRunner, UiChannel};
use ytm_core::{
    BoxFuture, Command, CoreError, Event, EventBus, PlayerBackend, PlayerState, ViewStatus,
};
use ytm_state::StateStore;
use ytm_store::{SettingsStore, StorePaths};
use ytm_ui::{PlayerAvailability, UiEvent, ViewModel};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A throwaway directory removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(name: &str) -> Self {
        let counter = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ytm-app-{name}-{}-{counter}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A condvar gate that can hold an API call until released or cancelled.
pub struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    open: bool,
    started: bool,
    cancel_seen: bool,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(GateState::default()), cv: Condvar::new() })
    }

    pub fn wait(&self, cancel: &Cancellation) -> Result<(), ApiError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.started = true;
        self.cv.notify_all();
        while !state.open {
            if cancel.is_cancelled() {
                state.cancel_seen = true;
                self.cv.notify_all();
                return Err(ApiError::Cancelled);
            }
            let (guard, _) = self
                .cv
                .wait_timeout(state, Duration::from_millis(5))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
        Ok(())
    }

    pub fn release(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.open = true;
        self.cv.notify_all();
    }

    pub fn is_open(&self) -> bool {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).open
    }

    pub fn note_started(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.started {
            state.started = true;
            self.cv.notify_all();
        }
    }

    pub fn wait_started(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.started {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, _) = self
                .cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
        true
    }

    pub fn cancel_seen(&self) -> bool {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).cancel_seen
    }

    pub fn wait_cancel_seen(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.cancel_seen {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, _) = self
                .cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
        true
    }
}

#[derive(Default)]
struct AuthFailurePlan {
    method: Option<String>,
    remaining: usize,
    error: Option<ApiError>,
}

#[derive(Clone)]
struct VerificationReply {
    result: Result<AccountState, ApiError>,
    gate: Option<Arc<Gate>>,
}

pub fn verification_key(session: &Session) -> String {
    format!(
        "{}|{}|{}",
        session.cookie_header(),
        session.auth_user(),
        session.page_id().unwrap_or("")
    )
}

/// Wraps `DemoApi` with gates and injectable auth failures/call counters.
pub struct TestApi {
    /// Added to every request, to stand for the network.
    latency: Mutex<Duration>,
    pub inner: DemoApi,
    home_gate: Mutex<Option<Arc<Gate>>>,
    renewals: std::sync::atomic::AtomicUsize,
    pub explore_title: Mutex<Option<String>>,
    queue_gate: Mutex<Option<Arc<Gate>>>,
    account_gate: Mutex<Option<Arc<Gate>>>,
    like_gate: Mutex<Option<Arc<Gate>>>,
    like_fails: AtomicBool,
    before_write_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    auth_plan: Mutex<AuthFailurePlan>,
    call_counts: Mutex<HashMap<String, usize>>,
    verification: Mutex<HashMap<String, VerificationReply>>,
    verification_queue: Mutex<HashMap<String, VecDeque<VerificationReply>>>,
    verification_calls: Mutex<Vec<String>>,
    active_session: Mutex<Option<Session>>,
    require_active_session: AtomicBool,
    write_calls: Mutex<Vec<(String, String)>>,
    edit_calls: Mutex<Vec<(String, PlaylistEdit)>>,
    strip_set_video_ids: AtomicBool,
    strip_all_set_video_ids: AtomicBool,
    like_calls: Mutex<Vec<(LikeTarget, LikeState)>>,
    report_result: Mutex<PlayReport>,
    report_gate: Mutex<Option<Arc<Gate>>>,
    report_videos: Mutex<Vec<String>>,
    method_gates: Mutex<HashMap<String, Arc<Gate>>>,
    method_active: Mutex<HashMap<String, usize>>,
    method_max_active: Mutex<HashMap<String, usize>>,
    method_ids: Mutex<Vec<(String, String)>>,
    /// Songs every playlist page recommends below its own.
    pub recommended: Mutex<Vec<Track>>,
}

impl TestApi {
    pub fn new() -> Arc<Self> {
        Self::with_demo(DemoApi::new())
    }

    pub fn signed_out() -> Arc<Self> {
        Self::with_demo(DemoApi::signed_out())
    }

    pub fn with_demo(inner: DemoApi) -> Arc<Self> {
        Arc::new(Self {
            inner,
            home_gate: Mutex::new(None),
            explore_title: Mutex::default(),
            renewals: Default::default(),
            queue_gate: Mutex::new(None),
            account_gate: Mutex::new(None),
            like_gate: Mutex::new(None),
            like_fails: AtomicBool::new(false),
            before_write_hook: Mutex::new(None),
            auth_plan: Mutex::new(AuthFailurePlan::default()),
            call_counts: Mutex::new(HashMap::new()),
            verification: Mutex::new(HashMap::new()),
            verification_queue: Mutex::new(HashMap::new()),
            verification_calls: Mutex::new(Vec::new()),
            active_session: Mutex::new(None),
            require_active_session: AtomicBool::new(false),
            write_calls: Mutex::new(Vec::new()),
            edit_calls: Mutex::new(Vec::new()),
            strip_set_video_ids: AtomicBool::new(false),
            strip_all_set_video_ids: AtomicBool::new(false),
            like_calls: Mutex::new(Vec::new()),
            report_result: Mutex::new(PlayReport::Reported),
            report_gate: Mutex::new(None),
            report_videos: Mutex::new(Vec::new()),
            method_gates: Mutex::new(HashMap::new()),
            method_active: Mutex::new(HashMap::new()),
            method_max_active: Mutex::new(HashMap::new()),
            method_ids: Mutex::new(Vec::new()),
            recommended: Mutex::default(),
            latency: Mutex::new(Duration::ZERO),
        })
    }

    /// Makes the next `times` calls to `method` (or any method when `method` is
    /// `"*"`) fail with `error` before reaching the inner DemoApi.
    pub fn fail_next_auth(&self, method: &str, times: usize, error: ApiError) {
        let mut plan = self.auth_plan.lock().unwrap_or_else(PoisonError::into_inner);
        plan.method = Some(method.to_string());
        plan.remaining = times;
        plan.error = Some(error);
    }

    pub fn auth_calls(&self, method: &str) -> usize {
        *self.call_counts.lock().unwrap_or_else(PoisonError::into_inner).get(method).unwrap_or(&0)
    }

    pub fn set_renewable(&self) {
        self.renewals.store(1, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn renewal_calls(&self) -> usize {
        self.renewals.load(std::sync::atomic::Ordering::SeqCst).saturating_sub(1)
    }

    /// Makes every request take this long.
    pub fn set_latency(&self, latency: Duration) {
        *self.latency.lock().unwrap_or_else(PoisonError::into_inner) = latency;
    }

    fn auth_check(&self, method: &str) -> Option<ApiError> {
        let latency = *self.latency.lock().unwrap_or_else(PoisonError::into_inner);
        std::thread::sleep(latency);
        *self
            .call_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(method.to_string())
            .or_insert(0) += 1;
        let mut plan = self.auth_plan.lock().unwrap_or_else(PoisonError::into_inner);
        let matches = plan.remaining > 0
            && plan.method.as_deref().is_some_and(|planned| planned == "*" || planned == method);
        if matches {
            plan.remaining -= 1;
            return plan.error.clone();
        }
        drop(plan);
        if self.require_active_session.load(Ordering::SeqCst)
            && matches!(method, "library" | "history")
            && self.active_session.lock().unwrap_or_else(PoisonError::into_inner).is_none()
        {
            return Some(ApiError::NotSignedIn);
        }
        None
    }

    pub fn set_home_gate(&self, gate: Option<Arc<Gate>>) {
        *self.home_gate.lock().unwrap_or_else(PoisonError::into_inner) = gate;
    }

    pub fn set_queue_gate(&self, gate: Option<Arc<Gate>>) {
        *self.queue_gate.lock().unwrap_or_else(PoisonError::into_inner) = gate;
    }

    pub fn set_account_gate(&self, gate: Option<Arc<Gate>>) {
        *self.account_gate.lock().unwrap_or_else(PoisonError::into_inner) = gate;
    }

    pub fn set_before_write_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.before_write_hook.lock().unwrap_or_else(PoisonError::into_inner) = hook;
    }

    pub fn set_like_gate(&self, gate: Option<Arc<Gate>>) {
        *self.like_gate.lock().unwrap_or_else(PoisonError::into_inner) = gate;
    }

    pub fn set_like_fails(&self, fails: bool) {
        self.like_fails.store(fails, Ordering::SeqCst);
    }

    pub fn set_account_state(&self, state: AccountState) {
        self.inner.set_account_state(state);
    }

    pub fn set_session_verification(
        &self,
        session: &Session,
        result: Result<AccountState, ApiError>,
    ) {
        self.verification
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(verification_key(session), VerificationReply { result, gate: None });
    }

    pub fn set_session_verification_gated(
        &self,
        session: &Session,
        result: Result<AccountState, ApiError>,
        gate: Arc<Gate>,
    ) {
        self.verification
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(verification_key(session), VerificationReply { result, gate: Some(gate) });
    }

    pub fn push_session_verification(
        &self,
        session: &Session,
        result: Result<AccountState, ApiError>,
    ) {
        self.verification_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(verification_key(session))
            .or_default()
            .push_back(VerificationReply { result, gate: None });
    }

    pub fn push_session_verification_gated(
        &self,
        session: &Session,
        result: Result<AccountState, ApiError>,
        gate: Arc<Gate>,
    ) {
        self.verification_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(verification_key(session))
            .or_default()
            .push_back(VerificationReply { result, gate: Some(gate) });
    }

    pub fn verification_calls(&self) -> Vec<String> {
        self.verification_calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set_active_session(&self, session: Option<Session>) {
        *self.active_session.lock().unwrap_or_else(PoisonError::into_inner) = session;
    }

    /// Makes account reads fail with `NotSignedIn` until the sink has
    /// delivered an active session (like the real client's `has_session`).
    pub fn set_require_active_session(&self, require: bool) {
        self.require_active_session.store(require, Ordering::SeqCst);
    }

    fn current_account_label(&self) -> String {
        let session = self.active_session.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let Some(session) = session else {
            return "signed-out".into();
        };
        let key = verification_key(&session);
        let replies = self.verification.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(reply) = replies.get(&key)
            && let Ok(AccountState::SignedIn(profile)) = &reply.result
        {
            return profile
                .channel_id
                .clone()
                .or_else(|| profile.handle.clone())
                .unwrap_or_else(|| profile.name.clone());
        }
        "unverified".into()
    }

    fn record_write(&self, method: &str) {
        let hook = self.before_write_hook.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(hook) = hook {
            hook();
        }
        let label = self.current_account_label();
        self.write_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((method.to_string(), label));
    }

    pub fn write_calls(&self) -> Vec<(String, String)> {
        self.write_calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Makes the next playlist read return rows without set ids (an old page).
    pub fn strip_set_video_ids_once(&self) {
        self.strip_set_video_ids.store(true, Ordering::SeqCst);
    }

    /// Makes every playlist read return rows without set ids.
    pub fn set_strip_set_video_ids(&self, strip: bool) {
        self.strip_all_set_video_ids.store(strip, Ordering::SeqCst);
    }

    pub fn edit_calls(&self) -> Vec<(String, PlaylistEdit)> {
        self.edit_calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn like_calls(&self) -> Vec<(LikeTarget, LikeState)> {
        self.like_calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set_report_result(&self, result: PlayReport) {
        *self.report_result.lock().unwrap_or_else(PoisonError::into_inner) = result;
    }

    pub fn set_report_gate(&self, gate: Option<Arc<Gate>>) {
        *self.report_gate.lock().unwrap_or_else(PoisonError::into_inner) = gate;
    }

    /// Holds every future `method` call behind `gate` (for album/playlist).
    pub fn set_method_gate(&self, method: &str, gate: Option<Arc<Gate>>) {
        let mut gates = self.method_gates.lock().unwrap_or_else(PoisonError::into_inner);
        match gate {
            Some(gate) => {
                gates.insert(method.to_owned(), gate);
            }
            None => {
                gates.remove(method);
            }
        }
    }

    fn method_gate(&self, method: &str) -> Option<Arc<Gate>> {
        self.method_gates.lock().unwrap_or_else(PoisonError::into_inner).get(method).cloned()
    }

    fn method_enter(&self, method: &str) {
        let mut active = self.method_active.lock().unwrap_or_else(PoisonError::into_inner);
        let count = active.entry(method.to_owned()).or_insert(0);
        *count += 1;
        let now = *count;
        let mut max = self.method_max_active.lock().unwrap_or_else(PoisonError::into_inner);
        let seen = max.entry(method.to_owned()).or_insert(0);
        *seen = (*seen).max(now);
    }

    fn method_leave(&self, method: &str) {
        let mut active = self.method_active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = active.get_mut(method) {
            *count = count.saturating_sub(1);
        }
    }

    /// Most calls of `method` that were inside the API at the same time.
    pub fn max_active(&self, method: &str) -> usize {
        *self
            .method_max_active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(method)
            .unwrap_or(&0)
    }

    fn record_method_id(&self, method: &str, id: &str) {
        self.method_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((method.to_owned(), id.to_owned()));
    }

    /// Ids passed to `method` (album/playlist), in call order.
    pub fn method_ids(&self, method: &str) -> Vec<String> {
        self.method_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, id)| id.clone())
            .collect()
    }

    pub fn report_videos(&self) -> Vec<String> {
        self.report_videos.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn writes_by_account(&self) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for (_, label) in self.write_calls() {
            *counts.entry(label).or_insert(0) += 1;
        }
        counts
    }
}

impl MusicApi for TestApi {
    /// Unsupported until [`TestApi::set_renewable`]; then a renewal that takes
    /// one round trip and brings no new cookies.
    fn renew_session<'a>(
        &'a self,
        _: &'a Session,
        _: &'a Cancellation,
    ) -> ApiFuture<'a, ytm_api::Renewal> {
        let renewable = self.renewals.load(std::sync::atomic::Ordering::SeqCst) > 0;
        let latency = *self.latency.lock().unwrap_or_else(PoisonError::into_inner);
        Box::pin(async move {
            if !renewable {
                return ytm_api::Renewal::failed(ytm_api::RenewStatus::Unsupported);
            }
            std::thread::sleep(latency);
            self.renewals.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ytm_api::Renewal::failed(ytm_api::RenewStatus::Renewed)
        })
    }

    fn verify_session<'a>(
        &'a self,
        candidate: &'a Session,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AccountState, ApiError>> {
        let key = verification_key(candidate);
        self.verification_calls.lock().unwrap_or_else(PoisonError::into_inner).push(key.clone());
        let queued = self
            .verification_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&key)
            .and_then(std::collections::VecDeque::pop_front);
        let reply = queued.or_else(|| {
            self.verification.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned()
        });
        let inner = self.inner.clone();
        let latency = *self.latency.lock().unwrap_or_else(PoisonError::into_inner);
        Box::pin(async move {
            std::thread::sleep(latency);
            if let Some(reply) = reply {
                if let Some(gate) = reply.gate {
                    std::future::poll_fn(|_| {
                        gate.note_started();
                        if cancel.is_cancelled() {
                            std::task::Poll::Ready(Err(ApiError::Cancelled))
                        } else if gate.is_open() {
                            std::task::Poll::Ready(Ok(()))
                        } else {
                            std::task::Poll::Pending
                        }
                    })
                    .await?;
                }
                return reply.result;
            }
            inner.account(cancel).await
        })
    }

    fn account<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AccountState, ApiError>> {
        if let Some(error) = self.auth_check("account") {
            return Box::pin(async move { Err(error) });
        }
        let gate = self.account_gate.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let inner = self.inner.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.wait(cancel)?;
            }
            inner.account(cancel).await
        })
    }

    fn home<'a>(
        &'a self,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<HomePage, ApiError>> {
        if let Some(error) = self.auth_check("home") {
            return Box::pin(async move { Err(error) });
        }
        let gate = self.home_gate.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let inner = self.inner.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.wait(cancel)?;
            }
            inner.home(page, cancel).await
        })
    }

    fn explore<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ExplorePage, ApiError>> {
        if let Some(error) = self.auth_check("explore") {
            return Box::pin(async move { Err(error) });
        }
        let inner = self.inner.clone();
        let session = self.active_session.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let title = self.explore_title.lock().unwrap_or_else(PoisonError::into_inner).clone();
        Box::pin(async move {
            let mut page = inner.explore(cancel).await?;
            if let Some(session) = session {
                page.title = if session.cookie_header().contains("account-b") {
                    "Explore B".to_owned()
                } else {
                    "Explore A".to_owned()
                };
            }
            if let Some(title) = title {
                page.title = title;
            }
            Ok(page)
        })
    }

    fn explore_detail<'a>(
        &'a self,
        browse_id: &'a str,
        params: Option<&'a str>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ExplorePage, ApiError>> {
        if let Some(error) = self.auth_check("explore_detail") {
            return Box::pin(async move { Err(error) });
        }
        let inner = self.inner.clone();
        Box::pin(async move { inner.explore_detail(browse_id, params, cancel).await })
    }

    fn search<'a>(
        &'a self,
        query: &'a str,
        filter: SearchFilter,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<SearchPage, ApiError>> {
        if let Some(error) = self.auth_check("search") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.search(query, filter, page, cancel)
    }

    fn artist<'a>(
        &'a self,
        artist_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ArtistPage, ApiError>> {
        if let Some(error) = self.auth_check("artist") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.artist(artist_id, cancel)
    }

    fn album<'a>(
        &'a self,
        album_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AlbumPage, ApiError>> {
        if let Some(error) = self.auth_check("album") {
            return Box::pin(async move { Err(error) });
        }
        let gate = self.method_gate("album");
        let inner = self.inner.clone();
        Box::pin(async move {
            self.method_enter("album");
            self.record_method_id("album", album_id);
            let result = async {
                if let Some(gate) = gate {
                    gate.wait(cancel)?;
                }
                inner.album(album_id, cancel).await
            }
            .await;
            self.method_leave("album");
            result
        })
    }

    fn playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<PlaylistPage, ApiError>> {
        if let Some(error) = self.auth_check("playlist") {
            return Box::pin(async move { Err(error) });
        }
        let strip = self.strip_all_set_video_ids.load(Ordering::SeqCst)
            || self.strip_set_video_ids.swap(false, Ordering::SeqCst);
        let gate = self.method_gate("playlist");
        let inner = self.inner.clone();
        Box::pin(async move {
            self.method_enter("playlist");
            self.record_method_id("playlist", playlist_id);
            let result = async {
                if let Some(gate) = gate {
                    gate.wait(cancel)?;
                }
                let mut page = inner.playlist(playlist_id, page, cancel).await?;
                let recommended = self.recommended.lock().unwrap().clone();
                if !recommended.is_empty() {
                    page.recommendations = recommended;
                }
                if strip {
                    for track in &mut page.tracks {
                        track.set_video_id = None;
                    }
                }
                Ok(page)
            }
            .await;
            self.method_leave("playlist");
            result
        })
    }

    fn library<'a>(
        &'a self,
        section: LibrarySection,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<LibraryPage, ApiError>> {
        if let Some(error) = self.auth_check("library") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.library(section, page, cancel)
    }

    fn history<'a>(
        &'a self,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<HistoryPage, ApiError>> {
        if let Some(error) = self.auth_check("history") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.history(page, cancel)
    }

    fn queue<'a>(
        &'a self,
        video_id: Option<&'a str>,
        playlist_id: Option<&'a str>,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<QueuePage, ApiError>> {
        if let Some(error) = self.auth_check("queue") {
            return Box::pin(async move { Err(error) });
        }
        let gate = self.queue_gate.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let inner = self.inner.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.wait(cancel)?;
            }
            inner.queue(video_id, playlist_id, page, cancel).await
        })
    }

    fn lyrics_link<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Option<LyricsLink>, ApiError>> {
        if let Some(error) = self.auth_check("lyrics_link") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.lyrics_link(video_id, cancel)
    }

    fn report_play<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, PlayReport> {
        self.record_write("report_play");
        self.report_videos.lock().unwrap_or_else(PoisonError::into_inner).push(video_id.to_owned());
        let gate = self.report_gate.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let result = *self.report_result.lock().unwrap_or_else(PoisonError::into_inner);
        Box::pin(async move {
            if let Some(gate) = gate
                && gate.wait(cancel).is_err()
            {
                return PlayReport::Failed;
            }
            result
        })
    }

    fn set_like<'a>(
        &'a self,
        target: &'a LikeTarget,
        state: LikeState,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        self.record_write("set_like");
        self.like_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((target.clone(), state));
        if let Some(error) = self.auth_check("set_like") {
            return Box::pin(async move { Err(error) });
        }
        let gate = self.like_gate.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let fails = self.like_fails.load(Ordering::SeqCst);
        let inner = self.inner.clone();
        let target = target.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.wait(cancel)?;
            }
            if fails {
                return Err(ApiError::Server {
                    status: 500,
                    message: "injected like failure".into(),
                });
            }
            inner.set_like(&target, state, cancel).await
        })
    }

    fn add_to_playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        self.record_write("add_to_playlist");
        if let Some(error) = self.auth_check("add_to_playlist") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.add_to_playlist(playlist_id, video_id, cancel)
    }

    fn create_playlist<'a>(
        &'a self,
        request: CreatePlaylistRequest,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<PlaylistSummary, ApiError>> {
        self.record_write("create_playlist");
        if let Some(error) = self.auth_check("create_playlist") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.create_playlist(request, cancel)
    }

    fn edit_playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        edit: PlaylistEdit,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        self.record_write("edit_playlist");
        self.edit_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((playlist_id.to_owned(), edit.clone()));
        if let Some(error) = self.auth_check("edit_playlist") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.edit_playlist(playlist_id, edit, cancel)
    }

    fn delete_playlist<'a>(
        &'a self,
        request: DeletePlaylistRequest,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        self.record_write("delete_playlist");
        if let Some(error) = self.auth_check("delete_playlist") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.delete_playlist(request, cancel)
    }

    fn set_library<'a>(
        &'a self,
        target: &'a LibraryTarget,
        add: bool,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        self.record_write("set_library");
        if let Some(error) = self.auth_check("set_library") {
            return Box::pin(async move { Err(error) });
        }
        self.inner.set_library(target, add, cancel)
    }
}

/// A controllable fake player backend.
pub struct TestPlayer {
    started: AtomicBool,
    fail_starts: AtomicBool,
    start_calls: AtomicUsize,
    resume_calls: AtomicUsize,
    state: Mutex<PlayerState>,
    executed: Mutex<Vec<Command>>,
    events: EventBus<Event>,
    restored: Mutex<Vec<PlayerState>>,
    apply_queue_edits: AtomicBool,
}

impl TestPlayer {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            started: AtomicBool::new(false),
            fail_starts: AtomicBool::new(false),
            start_calls: AtomicUsize::new(0),
            resume_calls: AtomicUsize::new(0),
            state: Mutex::new(PlayerState::default()),
            executed: Mutex::new(Vec::new()),
            events: EventBus::new(),
            restored: Mutex::new(Vec::new()),
            apply_queue_edits: AtomicBool::new(false),
        })
    }

    /// Applies queue-editing commands to the fake state and publishes it.
    pub fn apply_queue_edits(&self, on: bool) {
        self.apply_queue_edits.store(on, Ordering::SeqCst);
    }

    fn apply_queue_command(&self, command: &Command) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let has_track = state.track.is_some();
        let Some(queue) = state.queue.as_mut() else { return };
        match command {
            Command::QueueAdd(request) => {
                let item = ytm_core::QueueItem::new(request.video_id.clone(), "");
                let at = request.index.unwrap_or(queue.items.len()).min(queue.items.len());
                if at <= queue.selected_item_index && !queue.items.is_empty() {
                    queue.selected_item_index += 1;
                }
                queue.items.insert(at, item);
            }
            Command::QueueRemove(index) => {
                if *index < queue.items.len() {
                    let was_current = *index == queue.selected_item_index && has_track;
                    queue.items.remove(*index);
                    if queue.items.is_empty() {
                        queue.selected_item_index = 0;
                    } else if was_current {
                        queue.selected_item_index = (*index).min(queue.items.len() - 1);
                    } else if *index < queue.selected_item_index {
                        queue.selected_item_index -= 1;
                    }
                }
            }
            Command::QueueMove { from_index, to_index } => {
                if *from_index < queue.items.len() && *to_index < queue.items.len() {
                    let item = queue.items.remove(*from_index);
                    queue.items.insert(*to_index, item);
                    if queue.selected_item_index == *from_index {
                        queue.selected_item_index = *to_index;
                    } else if *from_index < queue.selected_item_index
                        && *to_index >= queue.selected_item_index
                    {
                        queue.selected_item_index -= 1;
                    } else if *from_index > queue.selected_item_index
                        && *to_index <= queue.selected_item_index
                    {
                        queue.selected_item_index += 1;
                    }
                }
            }
            Command::ClearQueue => {
                let keep = if queue.items.is_empty() {
                    0
                } else {
                    (queue.selected_item_index + 1).min(queue.items.len())
                };
                queue.items.truncate(keep);
                queue.automix_items.clear();
                queue.autoplay = false;
                queue.is_generating = false;
                queue.is_infinite = false;
                if queue.items.is_empty() {
                    queue.selected_item_index = 0;
                } else {
                    queue.selected_item_index =
                        queue.selected_item_index.min(queue.items.len() - 1);
                }
            }
            Command::QueueRestore { items, index } => match index {
                Some(index) => {
                    let at = (*index).min(queue.items.len());
                    if at <= queue.selected_item_index && !queue.items.is_empty() {
                        queue.selected_item_index = queue.selected_item_index.saturating_add(1);
                    }
                    for (offset, item) in items.iter().cloned().enumerate() {
                        let at = (at + offset).min(queue.items.len());
                        queue.items.insert(at, item);
                    }
                }
                None => queue.items.extend(items.iter().cloned()),
            },
            _ => return,
        }
        self.set_state(state);
    }

    /// Sessions handed to `restore_playback_session`.
    pub fn restored(&self) -> Vec<PlayerState> {
        self.restored.lock().unwrap().clone()
    }

    pub fn set_state(&self, state: PlayerState) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = state.clone();
        self.events.publish(&Event::PlayerState(Box::new(state)));
    }

    pub fn publish(&self, event: Event) {
        self.events.publish(&event);
    }

    pub fn executed(&self) -> Vec<Command> {
        self.executed.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set_fail_starts(&self, fail: bool) {
        self.fail_starts.store(fail, Ordering::SeqCst);
    }

    pub fn start_calls(&self) -> usize {
        self.start_calls.load(Ordering::SeqCst)
    }

    pub fn resume_calls(&self) -> usize {
        self.resume_calls.load(Ordering::SeqCst)
    }

    pub fn simulate_crash(&self) {
        self.started.store(false, Ordering::Release);
        self.events.publish(&Event::ViewLoadFailed {
            code: -1,
            description: "test player crashed".into(),
        });
    }
}

impl PlayerBackend for TestPlayer {
    fn restore_playback_session(
        &self,
        snapshot: &PlayerState,
    ) -> BoxFuture<'_, Result<(), CoreError>> {
        self.restored.lock().unwrap().push(snapshot.clone());
        Box::pin(async { Ok(()) })
    }

    fn start(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_starts.load(Ordering::SeqCst) {
                return Err(CoreError::Backend("test player failed to start".into()));
            }
            self.started.store(true, Ordering::Release);
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            self.started.store(false, Ordering::Release);
            Ok(())
        })
    }

    fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    fn on_system_resume(&self) {
        self.resume_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn state(&self) -> PlayerState {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn execute(&self, command: Command) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            if !self.is_started() {
                return Err(CoreError::Unavailable("test player"));
            }
            self.executed.lock().unwrap_or_else(PoisonError::into_inner).push(command.clone());
            if self.apply_queue_edits.load(Ordering::SeqCst) {
                self.apply_queue_command(&command);
            }
            Ok(())
        })
    }

    fn state_events(&self) -> EventBus<Event> {
        self.events.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCall {
    Set(Option<String>),
    Rotate(Option<String>),
}

pub struct RecordingSink {
    calls: Mutex<Vec<SessionCall>>,
    api: Option<Weak<TestApi>>,
    probe: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// What start-up said about the stored sign-in: cookies and whether checked.
    pub known: Mutex<Vec<Option<(String, bool)>>>,
}

impl RecordingSink {
    /// Runs `probe` inside every later sink call.
    pub fn set_probe(&self, probe: Arc<dyn Fn() + Send + Sync>) {
        *self.probe.lock().unwrap_or_else(PoisonError::into_inner) = Some(probe);
    }

    fn run_probe(&self) {
        let probe = self.probe.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(probe) = probe {
            probe();
        }
    }

    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            api: None,
            probe: Mutex::default(),
            known: Mutex::default(),
        })
    }

    pub fn with_api(api: &Arc<TestApi>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            api: Some(Arc::downgrade(api)),
            probe: Mutex::default(),
            known: Mutex::default(),
        })
    }

    pub fn calls(&self) -> Vec<SessionCall> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl SessionSink for RecordingSink {
    fn account_known(&self, stored: Option<Session>) {
        self.known.lock().unwrap_or_else(PoisonError::into_inner).push(
            stored.map(|session| {
                (session.cookie_header().to_string(), session.account_context_valid())
            }),
        );
    }

    fn set_session(&self, session: Option<Session>) {
        self.run_probe();
        if let Some(api) = self.api.as_ref().and_then(Weak::upgrade) {
            api.set_active_session(session.clone());
        }
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SessionCall::Set(session.map(|session| session.cookie_header().to_string())));
    }

    fn rotate_session(&self, session: Session) {
        self.run_probe();
        if let Some(api) = self.api.as_ref().and_then(Weak::upgrade) {
            api.set_active_session(Some(session.clone()));
        }
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SessionCall::Rotate(Some(session.cookie_header().to_string())));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCall {
    SignOut,
    RetryStream,
    RetryHost,
    RefreshSession,
}

#[derive(Clone)]
pub enum RefreshReply {
    Session(Session),
    None,
    Error(String),
}

#[derive(Default)]
pub struct FakeHost {
    calls: Mutex<Vec<HostCall>>,
    refresh_calls: AtomicUsize,
    refresh_results: Mutex<VecDeque<RefreshReply>>,
    refresh_gate: Mutex<Option<Arc<Gate>>>,
    export_results: Mutex<VecDeque<RefreshReply>>,
    host_failed: AtomicBool,
    retry_host_fails: AtomicBool,
}

impl FakeHost {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn calls(&self) -> Vec<HostCall> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn push_refresh_session(&self, session: Session) {
        self.refresh_results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(RefreshReply::Session(session));
    }

    pub fn push_refresh_none(&self) {
        self.refresh_results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(RefreshReply::None);
    }

    pub fn push_refresh_error(&self, message: &str) {
        self.refresh_results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(RefreshReply::Error(message.to_string()));
    }

    pub fn push_export_session(&self, session: Session) {
        self.export_results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(RefreshReply::Session(session));
    }

    pub fn push_export_none(&self) {
        self.export_results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(RefreshReply::None);
    }

    pub fn set_refresh_gate(&self, gate: Option<Arc<Gate>>) {
        *self.refresh_gate.lock().unwrap_or_else(PoisonError::into_inner) = gate;
    }

    pub fn refresh_calls(&self) -> usize {
        self.refresh_calls.load(Ordering::SeqCst)
    }

    pub fn set_host_failed(&self, failed: bool) {
        self.host_failed.store(failed, Ordering::SeqCst);
    }

    pub fn set_retry_host_fails(&self, fails: bool) {
        self.retry_host_fails.store(fails, Ordering::SeqCst);
    }
}

impl HostControl for FakeHost {
    fn sign_out(&self) -> Result<(), CoreError> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).push(HostCall::SignOut);
        Ok(())
    }

    fn retry_stream(&self) -> Result<(), CoreError> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).push(HostCall::RetryStream);
        Ok(())
    }

    fn host_failed(&self) -> bool {
        self.host_failed.load(Ordering::SeqCst)
    }

    fn retry_host(&self) -> Result<(), CoreError> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).push(HostCall::RetryHost);
        if self.retry_host_fails.load(Ordering::SeqCst) {
            return Err(CoreError::Backend("test host restart failed".into()));
        }
        self.host_failed.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn export_session(&self) -> Result<Option<Session>, CoreError> {
        match self.export_results.lock().unwrap_or_else(PoisonError::into_inner).pop_front() {
            Some(RefreshReply::Session(session)) => Ok(Some(session)),
            Some(RefreshReply::None) | None => Ok(None),
            Some(RefreshReply::Error(message)) => Err(CoreError::Backend(message)),
        }
    }

    fn refresh_session(&self) -> Result<Option<Session>, CoreError> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).push(HostCall::RefreshSession);
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.refresh_gate.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(gate) = gate {
            gate.wait(&Cancellation::new())
                .map_err(|_| CoreError::Backend("test refresh gate cancelled".into()))?;
        }
        let reply = self.refresh_results.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
        match reply {
            Some(RefreshReply::Session(session)) => Ok(Some(session)),
            Some(RefreshReply::None) | None => Ok(None),
            Some(RefreshReply::Error(message)) => Err(CoreError::Backend(message)),
        }
    }
}

/// A task runner that holds spawned closures until the test runs them, making
/// "switch account before the worker starts" deterministic.
#[derive(Default)]
pub struct QueueRunner {
    queue: Mutex<VecDeque<Box<dyn FnOnce() + Send>>>,
}

impl QueueRunner {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn len(&self) -> usize {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Runs queued tasks in FIFO order (new tasks they spawn are also queued).
    pub fn run_all(&self) {
        loop {
            let task = self.queue.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
            match task {
                Some(task) => task(),
                None => break,
            }
        }
    }
}

impl TaskRunner for QueueRunner {
    fn spawn(&self, _name: &str, task: Box<dyn FnOnce() + Send + 'static>) {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).push_back(task);
    }
}

pub struct Harness {
    pub dir: TempDir,
    pub store: SettingsStore,
    pub state: StateStore,
    pub channel: UiChannel,
    pub lifecycle: Arc<Lifecycle>,
    pub controller: Controller,
    pub api: Arc<TestApi>,
    pub player: Arc<TestPlayer>,
    pub sink: Arc<RecordingSink>,
    pub host: Arc<FakeHost>,
    pub window: Arc<RecordingWindowBackend>,
    pub vm: ViewModel,
}

impl Harness {
    pub fn new(name: &str) -> Self {
        Self::with_start_hidden(name, false)
    }

    /// Starts with page copies kept at `cache`, as the app does.
    pub fn with_home_cache(name: &str, cache: ytm_api::cache::HomeCache) -> Self {
        let dir = TempDir::new(name);
        Self::build_in(dir, false, Arc::new(ThreadTaskRunner), Some(cache))
    }

    pub fn with_start_hidden(name: &str, start_hidden: bool) -> Self {
        Self::build(name, start_hidden, Arc::new(ThreadTaskRunner), None)
    }

    pub fn with_runner(name: &str, runner: Arc<dyn TaskRunner>) -> Self {
        Self::build(name, false, runner, None)
    }

    /// Starts as a new run would after an earlier one left `resume` behind.
    pub fn with_resume_file(name: &str, resume: &[u8]) -> Self {
        Self::build(name, false, Arc::new(ThreadTaskRunner), Some(resume))
    }

    /// Starts with files seeded into the user data directory before the controller.
    pub fn with_seeded_user_data(name: &str, seed: impl FnOnce(&Path)) -> Self {
        let dir = TempDir::new(name);
        seed(dir.path());
        Self::build_in(dir, false, Arc::new(ThreadTaskRunner), None)
    }

    fn build(
        name: &str,
        start_hidden: bool,
        runner: Arc<dyn TaskRunner>,
        resume: Option<&[u8]>,
    ) -> Self {
        let dir = TempDir::new(name);
        if let Some(bytes) = resume {
            std::fs::write(dir.path().join("resume.json"), bytes).expect("seed resume file");
        }
        Self::build_in(dir, start_hidden, runner, None)
    }

    fn build_in(
        dir: TempDir,
        start_hidden: bool,
        runner: Arc<dyn TaskRunner>,
        home_cache: Option<ytm_api::cache::HomeCache>,
    ) -> Self {
        let store = SettingsStore::load(StorePaths::from_user_data(dir.path()))
            .expect("load test settings");
        let state = StateStore::load(store.clone());
        let channel = UiChannel::new();
        let window = Arc::new(RecordingWindowBackend::new());
        let lifecycle = Arc::new(Lifecycle::new(LifecycleConfig {
            store: store.clone(),
            state: state.clone(),
            backend: window.clone(),
            channel: channel.clone(),
            start_hidden,
            app_version: ytm_store::DEFAULT_APP_VERSION.to_string(),
        }));
        let api = TestApi::new();
        let player = TestPlayer::new();
        let sink = RecordingSink::with_api(&api);
        let host = FakeHost::new();
        let controller = Controller::new(ControllerConfig {
            api: api.clone() as Arc<dyn MusicApi>,
            backend: player.clone() as Arc<dyn PlayerBackend>,
            store: store.clone(),
            state: state.clone(),
            session_sink: sink.clone(),
            host: host.clone() as Arc<dyn HostControl>,
            lifecycle: lifecycle.clone(),
            channel: channel.clone(),
            runner,
            home_cache,
            restart_policy: Default::default(),
        });
        let vm = ViewModel::default();
        Self {
            dir,
            store,
            state,
            channel,
            lifecycle,
            controller,
            api,
            player,
            sink,
            host,
            window,
            vm,
        }
    }

    pub fn perform(&mut self, action: ytm_ui::UiAction) {
        self.controller.perform(&mut self.vm, action);
    }

    pub fn events_until<F>(&self, timeout: Duration, mut predicate: F) -> Vec<UiEvent>
    where
        F: FnMut(&[UiEvent]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut all = Vec::new();
        loop {
            all.extend(self.channel.drain());
            if predicate(&all) {
                return all;
            }
            if Instant::now() >= deadline {
                return all;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn wait_for_events(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&[UiEvent]) -> bool,
    ) -> Vec<UiEvent> {
        self.events_until(timeout, |events| predicate(events))
    }
}

pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn block_on_api<F: std::future::Future>(future: F) -> F::Output {
    block_on(future)
}

#[allow(dead_code)]
pub fn unused_imports_guard() {
    let _ = NullSessionSink;
    let _ = DemoHostControl;
    let _ = ViewStatus::Ready;
    let _ = PlayerAvailability::Idle;
}

/// A stand-in for the native engine that records what the app asks of it.
#[derive(Default)]
pub struct FakeEngine {
    pub backend: ytm_core::testing::FakeBackend,
    /// Every session handed over, as its cookie header (`None` for sign-out).
    pub sessions: Mutex<Vec<Option<String>>>,
    pub cleared: AtomicUsize,
    /// The reasons of every halt asked for.
    pub halted: Mutex<Vec<String>>,
    /// Makes `shutdown` take this long.
    pub hang_shutdown: Mutex<Option<Duration>>,
    pub handoff: Mutex<Option<Arc<dyn ytm_native_audio::WebPlayerHandoff>>>,
}

impl FakeEngine {
    /// A player built around a fake engine.
    pub fn player(channel: Option<UiChannel>) -> (Arc<Self>, Arc<ytm_app::Player>) {
        let engine = Arc::new(Self::default());
        let made = Arc::clone(&engine);
        let player = ytm_app::Player::build(channel, move |handoff| {
            *made.handoff.lock().unwrap() = Some(handoff);
            made
        });
        ytm_api::testing::block_on(player.start()).unwrap();
        (engine, player)
    }

    /// Reports a failed track the way the native engine does.
    pub fn fail(&self, video_id: &str, label: &'static str, reason: &str, stopped: bool) {
        let handoff = self.handoff.lock().unwrap().clone().expect("handoff");
        handoff
            .hand_off(&ytm_native_audio::FallbackRequest {
                video_id: video_id.to_owned(),
                position_secs: 0.0,
                reason: reason.to_owned(),
                error_label: label,
                stopped,
                live: false,
            })
            .unwrap();
    }

    pub fn executed(&self) -> Vec<ytm_core::Command> {
        self.backend.executed()
    }
}

impl PlayerBackend for FakeEngine {
    fn start(&self) -> ytm_core::BoxFuture<'_, Result<(), ytm_core::CoreError>> {
        self.backend.start()
    }

    fn shutdown(&self) -> ytm_core::BoxFuture<'_, Result<(), ytm_core::CoreError>> {
        let hang = *self.hang_shutdown.lock().unwrap();
        if let Some(hang) = hang {
            std::thread::sleep(hang);
        }
        self.backend.shutdown()
    }

    fn is_started(&self) -> bool {
        self.backend.is_started()
    }

    fn state(&self) -> ytm_core::PlayerState {
        self.backend.state()
    }

    fn execute(
        &self,
        command: ytm_core::Command,
    ) -> ytm_core::BoxFuture<'_, Result<(), ytm_core::CoreError>> {
        self.backend.execute(command)
    }

    fn state_events(&self) -> ytm_core::EventBus<ytm_core::Event> {
        self.backend.state_events()
    }
}

impl ytm_app::engine::Engine for FakeEngine {
    fn set_session(&self, session: Option<Session>) {
        self.sessions.lock().unwrap().push(session.map(|s| s.cookie_header().to_owned()));
    }

    fn clear_block(&self) {
        self.cleared.fetch_add(1, Ordering::SeqCst);
    }

    fn halt(&self, reason: &str) {
        self.halted.lock().unwrap().push(reason.to_owned());
    }
}
