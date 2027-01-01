//! Pages shown from memory, their disk copies, the warm-up after start, bounded
//! background prefetch and the start-up progress of the loading screen.

use super::*;
use ytm_api::LibrarySection;
use ytm_api::cache::{PageSnapshots, route_snapshot_name};
use ytm_ui::view_model::{StartupStep, StartupStepState, StartupVm};

/// Delay before the warm-up starts (the runtime starts it at once).
pub(crate) const WARM_GAP: Duration = Duration::ZERO;
/// A copy younger than this is not loaded again by the warm-up.
const WARM_FRESH: Duration = Duration::from_secs(10 * 60);
/// The loading screen is left after this long, whatever is still running.
pub(crate) const STARTUP_LIMIT: Duration = Duration::from_secs(5);
const WARM_PATIENCE: Duration = Duration::from_secs(60);
/// Most background page loads running at once.
pub const PREFETCH_CONCURRENCY: usize = 2;
/// Most background page loads waiting for a worker.
pub const PREFETCH_QUEUE_LIMIT: usize = 12;
/// No new background prefetch starts for this long after an offline/network error.
const PREFETCH_OFFLINE_BACKOFF: Duration = Duration::from_secs(15);
/// Most detail pages prefetched after the main warm-up.
const WARM_DETAIL_LIMIT: usize = 6;
/// Most sidebar playlists among the warm-up detail pages.
const WARM_SIDEBAR_LIMIT: usize = 4;
/// Most Home cards among the warm-up detail pages.
const WARM_HOME_LIMIT: usize = 2;

/// A click waiting for a load that was already running.
#[derive(Clone, Copy)]
pub(super) struct Waiter {
    id: u64,
    generation: u64,
}

/// What asked for a background page load. Higher priorities start first;
/// entries of the same priority keep their queue order (top/left first).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PrefetchPriority {
    /// Warm-up after start and other background work.
    Background = 0,
    /// Cards that stayed visible on screen.
    Visible = 1,
    /// The pointer or keyboard focus rests on an item.
    Hover = 2,
}

/// A background page load, queued or active, and the click waiting for it.
pub(super) struct Prefetch {
    /// Cancels a queued or active load when the account changes or a stop lands.
    pub(super) cancel: Cancellation,
    waiter: Option<Waiter>,
    active: bool,
    priority: PrefetchPriority,
}

fn owner_key(session: Option<&Session>) -> String {
    match session {
        Some(session) => HomeCache::account_key(session),
        None => HomeCache::account_key(&Session::from_cookie_header("")),
    }
}

/// The routes the warm-up, background prefetch and a hover may load.
fn may_prefetch(route: &Route) -> bool {
    matches!(
        route,
        Route::Home
            | Route::Explore
            | Route::Library { .. }
            | Route::History
            | Route::Album { .. }
            | Route::Playlist { .. }
    )
}

fn needs_account(route: &Route) -> bool {
    matches!(route, Route::Library { .. } | Route::History)
}

/// The snapshot file name of a page, or `None` for pages not kept on disk.
fn snapshot_name(route: &Route) -> Option<String> {
    match route {
        Route::Explore => Some("explore".to_owned()),
        Route::Library { .. } => Some("library".to_owned()),
        Route::History => Some("history".to_owned()),
        Route::Album { id } => Some(route_snapshot_name("album", id)),
        Route::Playlist { id } => Some(route_snapshot_name("playlist", id)),
        _ => None,
    }
}

/// The media card's destination page, for background prefetch of Home cards.
fn media_route(item: &ytm_api::MediaItem) -> Option<Route> {
    use ytm_api::ItemKind;
    let browse = || item.browse_id.clone().unwrap_or_else(|| item.id.clone());
    match item.kind {
        ItemKind::Album => Some(Route::Album { id: browse() }),
        ItemKind::Playlist | ItemKind::Mix | ItemKind::Podcast => Some(Route::Playlist {
            id: item.playlist_id.clone().unwrap_or_else(|| item.id.clone()),
        }),
        _ => None,
    }
}

/// The steps of the loading screen, in the order shown.
#[derive(Clone, Copy)]
pub(super) enum Step {
    /// "Opening your settings" is step 0.
    Pages = 1,
    Account,
    Library,
    Home,
    WarmUp,
}

const LABELS: [&str; 6] = [
    "Opening your settings",
    "Loading your saved pages",
    "Signing you in",
    "Loading your library",
    "Loading Home",
    "Warming up other tabs",
];

#[derive(Default)]
pub(super) struct Startup {
    steps: Option<[StartupStepState; 6]>,
    late: bool,
    finished: bool,
    began: Option<Instant>,
    /// When each step ended, and whether the one line about them is written.
    ended: [Option<u128>; 6],
    logged: bool,
}

impl Startup {
    fn note_times(&mut self, states: &[StartupStepState; 6], ready: bool) {
        let Some(at) = self.began.map(|began| began.elapsed().as_millis()) else { return };
        for (ended, state) in self.ended.iter_mut().zip(states) {
            if !matches!(state, StartupStepState::Pending | StartupStepState::Running) {
                ended.get_or_insert(at);
            }
        }
        if ready && !std::mem::replace(&mut self.logged, true) {
            let steps: Vec<String> = LABELS
                .iter()
                .zip(self.ended)
                .skip(1)
                .map(|(label, ended)| match ended {
                    Some(ms) => format!("{label} {ms} ms"),
                    None => format!("{label} still running"),
                })
                .collect();
            let late = if self.late { " (time limit)" } else { "" };
            ytm_log::info!("start: screen left at {at} ms{late}; {}", steps.join("; "));
        }
    }

    fn view(&mut self) -> Option<StartupVm> {
        let states = self.steps?;
        if self.finished {
            return None;
        }
        let done = |s: &StartupStepState| {
            !matches!(s, StartupStepState::Pending | StartupStepState::Running)
        };
        // Signed in (or known not to be) and Home up. The warm-up of the other
        // tabs is not waited for.
        let ready = self.late
            || (done(&states[Step::Account as usize]) && done(&states[Step::Home as usize]));
        self.note_times(&states, ready);
        // Nothing more is said once every step ended.
        self.finished = states.iter().all(done);
        // A skipped step loads nothing: neither listed nor counted.
        let steps: Vec<StartupStep> = LABELS
            .iter()
            .zip(states)
            .filter(|(_, state)| *state != StartupStepState::Skipped)
            .map(|(label, state)| StartupStep { label, state })
            .collect();
        let count = steps.iter().filter(|step| done(&step.state)).count();
        let fraction = count as f32 / steps.len().max(1) as f32;
        Some(StartupVm { steps, fraction, ready })
    }
}

/// The first-frame progress shown before the deferred start reports its own
/// real state: settings and the window are already up, saved pages and network
/// work are still to come.
pub(crate) fn initial_startup_vm() -> StartupVm {
    use StartupStepState as S;
    let labels = [
        ("Opening your settings", S::Done),
        ("Preparing the window", S::Done),
        ("Loading your saved pages", S::Pending),
        ("Signing you in", S::Pending),
        ("Loading your library", S::Pending),
        ("Loading Home", S::Running),
        ("Warming up other tabs", S::Pending),
    ];
    let steps: Vec<StartupStep> =
        labels.into_iter().map(|(label, state)| StartupStep { label, state }).collect();
    let count = steps
        .iter()
        .filter(|step| !matches!(step.state, S::Pending | S::Running | S::Skipped))
        .count();
    StartupVm { fraction: count as f32 / steps.len() as f32, steps, ready: false }
}

impl Inner {
    fn startup_change(&self, change: impl FnOnce(&mut Startup) -> bool) {
        let mut startup = self.startup.lock().unwrap_or_else(PoisonError::into_inner);
        if change(&mut startup)
            && let Some(view) = startup.view()
        {
            // Sent under the lock, so that the views arrive in order.
            self.emit(UiEvent::Startup(Box::new(view)));
        }
    }

    pub(super) fn startup_step(&self, step: Step, to: StartupStepState) {
        self.startup_change(|startup| {
            let Some(steps) = startup.steps.as_mut() else { return false };
            let now = &mut steps[step as usize];
            let open = matches!(now, StartupStepState::Pending | StartupStepState::Running);
            if !open || *now == to {
                return false;
            }
            *now = to;
            true
        });
    }

    /// The saved-page restore can start from skipped, so a cache found after
    /// begin_startup still gets its real done step.
    fn startup_pages(&self, restored: bool) {
        let to = if restored { StartupStepState::Done } else { StartupStepState::Skipped };
        self.startup_change(|startup| {
            let Some(steps) = startup.steps.as_mut() else { return false };
            let now = &mut steps[Step::Pages as usize];
            if *now == to {
                return false;
            }
            if matches!(
                now,
                StartupStepState::Skipped | StartupStepState::Pending | StartupStepState::Running
            ) {
                *now = to;
                startup.finished = false;
                true
            } else {
                false
            }
        });
    }

    /// The warm-up starts from skipped (not blocking ready before it is asked
    /// for) and runs until it finishes or is stopped.
    fn startup_warmup(&self, to: StartupStepState) {
        self.startup_change(|startup| {
            let Some(steps) = startup.steps.as_mut() else { return false };
            let now = &mut steps[Step::WarmUp as usize];
            if *now == to {
                return false;
            }
            if matches!(
                now,
                StartupStepState::Skipped | StartupStepState::Pending | StartupStepState::Running
            ) {
                *now = to;
                // The warm-up can start after the page step alone made the app
                // ready; its own steps must still be reported.
                startup.finished = false;
                true
            } else {
                false
            }
        });
    }

    /// The account check ended, or there is nothing to check.
    pub(super) fn startup_account(&self, checked: bool) {
        let live = self.has_live_account();
        self.startup_step(
            Step::Account,
            match (checked, live) {
                (false, _) => StartupStepState::Skipped,
                (true, true) => StartupStepState::Done,
                (true, false) => StartupStepState::Failed,
            },
        );
        if !live {
            self.startup_step(Step::Library, StartupStepState::Skipped);
        } else {
            self.startup_step(Step::Library, StartupStepState::Running);
        }
    }

    /// Keeps the pages of `session` from disk in memory and shows the one the
    /// user is on. Signed out is an account of its own.
    pub(super) fn restore_pages(&self, session: Option<&Session>) {
        let owner = owner_key(session);
        let mut found: Vec<(Route, UiLoadedPage, Option<Duration>)> = Vec::new();
        if let Some(cache) = &self.home_cache {
            let signed_out = Session::from_cookie_header("");
            if let Some(home) = cache.load_for_session(session.unwrap_or(&signed_out)) {
                found.push((Route::Home, UiLoadedPage::Home(home), None));
            }
        }
        if let Some(disk) = self.page_snapshots() {
            if let Some((page, age)) = disk.load("explore", &owner) {
                let age = Duration::from_millis(age);
                found.push((Route::Explore, UiLoadedPage::Explore(page), Some(age)));
            }
            if session.is_some() {
                if let Some((page, age)) = disk.load::<ytm_api::LibraryPage>("library", &owner) {
                    let route = Route::Library { section: page.section };
                    let age = Duration::from_millis(age);
                    found.push((route, UiLoadedPage::Library(page), Some(age)));
                }
                if let Some((page, age)) = disk.load("history", &owner) {
                    let age = Duration::from_millis(age);
                    found.push((Route::History, UiLoadedPage::History(page), Some(age)));
                }
            }
        }
        let restored_any = !found.is_empty();
        {
            let mut state = self.lock();
            if state.sign_out_in_progress {
                return;
            }
            state.pages.set_owner(&owner);
            for (route, page, age) in found {
                if state.pages.contains_key(&route) {
                    continue;
                }
                state.pages.insert_from_disk(route.clone(), page.clone(), age);
                if state.current_route == route && state.pending_page.is_none() {
                    self.emit(UiEvent::PageLoaded { route, page });
                }
            }
        }
        self.startup_pages(restored_any);
    }

    fn page_snapshots(&self) -> Option<PageSnapshots> {
        self.home_cache.as_ref().and_then(HomeCache::dir).map(PageSnapshots::new)
    }

    /// The saved page for `route` of `owner`, when there is one.
    fn load_page_copy(
        &self,
        route: &Route,
        owner: &str,
    ) -> Option<(UiLoadedPage, Option<Duration>)> {
        let disk = self.page_snapshots()?;
        let age = |ms: u64| Some(Duration::from_millis(ms));
        match route {
            Route::Explore => {
                let (page, ms) = disk.load::<ytm_api::ExplorePage>("explore", owner)?;
                Some((UiLoadedPage::Explore(page), age(ms)))
            }
            Route::Library { section } => {
                let (page, ms) = disk.load::<ytm_api::LibraryPage>("library", owner)?;
                (page.section == *section).then_some((UiLoadedPage::Library(page), age(ms)))
            }
            Route::History => {
                let (page, ms) = disk.load::<ytm_api::HistoryPage>("history", owner)?;
                Some((UiLoadedPage::History(page), age(ms)))
            }
            Route::Album { id } => {
                let (page, ms) =
                    disk.load::<ytm_api::AlbumPage>(&route_snapshot_name("album", id), owner)?;
                Some((UiLoadedPage::Album(page), age(ms)))
            }
            Route::Playlist { id } => {
                let (page, ms) = disk
                    .load::<ytm_api::PlaylistPage>(&route_snapshot_name("playlist", id), owner)?;
                Some((UiLoadedPage::Playlist(page), age(ms)))
            }
            _ => None,
        }
    }

    /// Remembers a page just fetched with `session`, in memory and, for the
    /// main tabs and detail pages, on disk. The caller holds the session gate.
    pub(super) fn save_page_copy(
        &self,
        route: &Route,
        page: &UiLoadedPage,
        session: Option<&Session>,
    ) {
        let owner = owner_key(session);
        let result = match (route, page) {
            (Route::Home, UiLoadedPage::Home(home)) => self.home_cache.as_ref().map(|cache| {
                let signed_out = Session::from_cookie_header("");
                cache.save_for_session(session.unwrap_or(&signed_out), home)
            }),
            (Route::Explore, UiLoadedPage::Explore(page)) => {
                self.page_snapshots().map(|disk| disk.save("explore", &owner, page))
            }
            (Route::Library { .. }, UiLoadedPage::Library(page)) => {
                self.page_snapshots().map(|disk| disk.save("library", &owner, page))
            }
            (Route::History, UiLoadedPage::History(page)) => {
                self.page_snapshots().map(|disk| disk.save("history", &owner, page))
            }
            (Route::Album { id }, UiLoadedPage::Album(page)) => self
                .page_snapshots()
                .map(|disk| disk.save(&route_snapshot_name("album", id), &owner, page)),
            (Route::Playlist { id }, UiLoadedPage::Playlist(page)) => self
                .page_snapshots()
                .map(|disk| disk.save(&route_snapshot_name("playlist", id), &owner, page)),
            _ => None,
        };
        if let Some(Err(error)) = result {
            ytm_log::warn!("could not write a page copy: {error}");
        }
    }

    /// Removes the disk copies of `routes`, off the calling thread.
    pub(super) fn remove_page_copies_async(self: &Arc<Self>, routes: Vec<Route>) {
        let Some(disk) = self.page_snapshots() else { return };
        let names: Vec<String> = routes.iter().filter_map(snapshot_name).collect();
        if names.is_empty() {
            return;
        }
        self.runner.spawn(
            "ytm-cache-clear",
            Box::new(move || {
                for name in names {
                    if let Err(error) = disk.remove(&name) {
                        ytm_log::warn!("could not remove a page copy: {error}");
                    }
                }
            }),
        );
    }

    /// Removes the disk copies that are not `keep`'s account's; all for `None`.
    pub(super) fn clear_page_copies_async(self: &Arc<Self>, keep: Option<Session>) {
        let Some(cache) = self.home_cache.clone() else { return };
        let disk = self.page_snapshots();
        self.runner.spawn(
            "ytm-cache-clear",
            Box::new(move || {
                let key = keep.as_ref().map(HomeCache::account_key);
                if let Some(disk) = disk {
                    let _ = disk.prune(key.as_deref());
                }
                if keep.is_none_or(|session| cache.load_for_session(&session).is_none()) {
                    let _ = cache.clear();
                }
            }),
        );
    }

    /// Cancels a queued (not yet started) prefetch. Returns `true` when the
    /// load became active meanwhile and should be joined instead.
    fn cancel_queued_prefetch(&self, route: &Route) -> bool {
        let mut state = self.lock();
        match state.prefetching.get(route) {
            Some(job) if !job.active => {
                let job = state.prefetching.remove(route).expect("checked");
                job.cancel.cancel();
                state.prefetch_queue.retain(|queued| queued != route);
                false
            }
            Some(_) => true,
            None => false,
        }
    }

    /// Attaches a click to an active background load of `route`.
    fn attach_waiter(&self, route: &Route, show_loading: bool) -> bool {
        self.cancel_pending_page();
        let mut state = self.lock();
        let waiter = Waiter { id: state.next_id, generation: state.generation };
        let active = state.prefetching.get(route).is_some_and(|job| job.active);
        if active {
            if let Some(job) = state.prefetching.get_mut(route) {
                job.waiter = Some(waiter);
            }
            state.next_id += 1;
            state.pending_page = Some(Pending {
                id: waiter.id,
                cancel: Cancellation::new(),
                generation: waiter.generation,
                shown: show_loading,
            });
        }
        active
    }

    /// A saved page is up while the stored sign-in is still being checked. A
    /// request now would be answered for nobody: its signed-out page would
    /// replace the saved one, and confirming the account would then blank it.
    /// Confirming loads the page itself.
    pub(super) fn waits_for_account(&self, route: &Route) -> bool {
        let state = self.lock();
        state.account_checking && state.session.is_none() && state.pages.contains_key(route)
    }

    /// Shows a page the user went to: the copy in memory or on disk at once,
    /// then quietly the new one; without a copy, loads it.
    pub(super) fn visit(self: &Arc<Self>, route: Route) {
        let (mut shown, unchecked, active, queued, owner) = {
            let mut state = self.lock();
            let unchecked = state.account_checking && state.session.is_none();
            let job = state.prefetching.get(&route);
            let active = job.is_some_and(|job| job.active);
            let queued = job.is_some_and(|job| !job.active);
            let owner = state
                .pages
                .owner()
                .map(str::to_owned)
                .unwrap_or_else(|| owner_key(state.session.as_ref()));
            (state.pages.show(&route), unchecked, active, queued, owner)
        };
        if shown.is_none()
            && let Some((page, age)) = self.load_page_copy(&route, &owner)
        {
            let mut state = self.lock();
            if !state.sign_out_in_progress
                && state.pages.owner().is_none_or(|current| current == owner)
            {
                if state.pages.contains_key(&route) {
                    shown = state.pages.show(&route);
                } else {
                    state.pages.insert_from_disk(route.clone(), page, age);
                    shown = state.pages.show(&route);
                }
            }
        }
        if let Some((page, refresh)) = shown {
            self.cancel_pending_page();
            self.emit(UiEvent::PageLoaded { route: route.clone(), page });
            let queue = route == Route::Queue;
            if queue {
                self.resync_queue_page(true);
            }
            self.sidebar_page_shown();
            // Before the account is confirmed a request would be answered for
            // nobody; confirming it loads the page again.
            if active {
                if (refresh || queue) && !unchecked && !self.attach_waiter(&route, false) {
                    self.load_route(route, false);
                }
                return;
            }
            if queued {
                let now_active = self.cancel_queued_prefetch(&route);
                if now_active {
                    if (refresh || queue) && !unchecked && !self.attach_waiter(&route, false) {
                        self.load_route(route, false);
                    }
                    return;
                }
            }
            if (refresh || queue) && !unchecked {
                self.load_route(route, false);
            }
            return;
        }
        if queued {
            // A queued prefetch has not gone out yet: start the clicked page now.
            let now_active = self.cancel_queued_prefetch(&route);
            if now_active && self.attach_waiter(&route, true) {
                self.emit(UiEvent::PageLoading { route });
                return;
            }
        }
        if active && self.attach_waiter(&route, true) {
            self.emit(UiEvent::PageLoading { route });
            return;
        }
        self.load_route(route, true);
    }

    /// Starts the next queued background loads that fit under the concurrency
    /// limit. Must be called with the state lock held.
    fn pump_prefetch_locked(
        state: &mut ControlState,
    ) -> Vec<(Route, RequestSession, Cancellation)> {
        let mut tasks = Vec::new();
        if state.prefetch_stopped
            || state.prefetch_offline_until.is_some_and(|until| Instant::now() < until)
        {
            return tasks;
        }
        loop {
            let running = state.prefetching.values().filter(|job| job.active).count();
            if running >= PREFETCH_CONCURRENCY {
                break;
            }
            // Highest priority first; earlier queued entries win ties so a
            // batch of visible cards stays in viewport order.
            let mut next: Option<(usize, Route, PrefetchPriority)> = None;
            for (index, route) in state.prefetch_queue.iter().enumerate() {
                let Some(job) = state.prefetching.get(route) else { continue };
                let better = match &next {
                    None => true,
                    Some((_, _, best)) => job.priority > *best,
                };
                if better {
                    next = Some((index, route.clone(), job.priority));
                }
            }
            let Some((index, route, _)) = next else {
                state.prefetch_queue.retain(|queued| state.prefetching.contains_key(queued));
                break;
            };
            state.prefetch_queue.remove(index);
            let Some(job) = state.prefetching.get_mut(&route) else { continue };
            if job.cancel.is_cancelled() {
                state.prefetching.remove(&route);
                continue;
            }
            job.active = true;
            let snapshot = RequestSession {
                generation: state.session_generation,
                session: state.session.clone(),
            };
            tasks.push((route, snapshot, job.cancel.clone()));
        }
        tasks
    }

    fn clear_prefetch_queue_locked(state: &mut ControlState) {
        while let Some(route) = state.prefetch_queue.pop_front() {
            if let Some(job) = state.prefetching.remove(&route) {
                job.cancel.cancel();
            }
        }
    }

    /// A foreground or background read failed: stop queued prefetches on a
    /// block/rate limit, or back off for a short while when offline.
    pub(super) fn note_request_error(state: &mut ControlState, error: &ApiError) {
        if error.is_stopped() || matches!(error, ApiError::RateLimited { .. }) {
            state.prefetch_stopped = true;
            Self::clear_prefetch_queue_locked(state);
            // Stop loads already in flight too; keep their entries so a click
            // waiting on one still receives its answer when the request ends.
            for job in state.prefetching.values() {
                job.cancel.cancel();
            }
        } else if matches!(error, ApiError::Offline | ApiError::Network(_)) {
            state.prefetch_offline_until = Some(Instant::now() + PREFETCH_OFFLINE_BACKOFF);
            Self::clear_prefetch_queue_locked(state);
        }
    }

    /// Schedules a background load of `route`: deduplicated with an active or
    /// queued load, skipped when recent, bounded by the queue and concurrency
    /// and ordered by `priority`.
    fn enqueue_prefetch(
        self: &Arc<Self>,
        route: Route,
        fresh: Duration,
        priority: PrefetchPriority,
    ) {
        if !may_prefetch(&route) {
            return;
        }
        let live = self.has_live_account();
        let tasks = {
            let mut state = self.lock();
            if state.prefetch_stopped
                || state.sign_out_in_progress
                || state.account_checking
                || state.prefetch_offline_until.is_some_and(|until| Instant::now() < until)
                || (needs_account(&route) && !live)
            {
                return;
            }
            if let Some(job) = state.prefetching.get_mut(&route) {
                // Deduplicated: an existing queued load may only gain priority.
                if job.priority < priority {
                    job.priority = priority;
                }
                Self::pump_prefetch_locked(&mut state)
            } else {
                if state.pages.fetched_within(&route, fresh) {
                    return;
                }
                if state.prefetch_queue.len() >= PREFETCH_QUEUE_LIMIT {
                    let mut victim: Option<(usize, PrefetchPriority)> = None;
                    for (index, queued) in state.prefetch_queue.iter().enumerate() {
                        let Some(job) = state.prefetching.get(queued) else { continue };
                        match victim {
                            None => victim = Some((index, job.priority)),
                            Some((victim_index, victim_priority))
                                if job.priority < victim_priority
                                    || (job.priority == victim_priority
                                        && index > victim_index) =>
                            {
                                victim = Some((index, job.priority));
                            }
                            _ => {}
                        }
                    }
                    let Some((index, lowest)) = victim else { return };
                    // Same-priority entries keep the earlier (top/left) ones;
                    // only a higher priority displaces a full queue.
                    if priority <= lowest && priority != PrefetchPriority::Hover {
                        return;
                    }
                    let evicted = state.prefetch_queue.remove(index).expect("victim index");
                    if let Some(job) = state.prefetching.remove(&evicted) {
                        job.cancel.cancel();
                    }
                }
                state.prefetching.insert(
                    route.clone(),
                    Prefetch { cancel: Cancellation::new(), waiter: None, active: false, priority },
                );
                state.prefetch_queue.push_back(route);
                Self::pump_prefetch_locked(&mut state)
            }
        };
        for (route, snapshot, cancel) in tasks {
            self.spawn_prefetch_task(route, snapshot, cancel);
        }
    }

    fn spawn_prefetch_task(
        self: &Arc<Self>,
        route: Route,
        snapshot: RequestSession,
        cancel: Cancellation,
    ) {
        let weak = Arc::downgrade(self);
        self.runner.spawn(
            "ytm-api-page",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                inner.run_prefetch(route, snapshot, cancel);
                inner.prefetch_slot_finished();
            }),
        );
    }

    /// One background load finished: start waiting loads if any.
    fn prefetch_slot_finished(self: &Arc<Self>) {
        let tasks = {
            let mut state = self.lock();
            Self::pump_prefetch_locked(&mut state)
        };
        for (route, snapshot, cancel) in tasks {
            self.spawn_prefetch_task(route, snapshot, cancel);
        }
    }

    fn run_prefetch(
        self: &Arc<Self>,
        route: Route,
        snapshot: RequestSession,
        cancel: Cancellation,
    ) {
        let api = Arc::clone(&self.api);
        let result = self.run_api_with_refresh(snapshot.clone(), false, || {
            fetch_page(&*api, &route, None, &cancel)
        });
        let (waiter, copy, emit_update) = {
            let _session_gate = self.gate_read();
            let mut state = self.lock();
            let waiter = state.prefetching.remove(&route).and_then(|job| job.waiter);
            if let Err(error) = &result
                && !error.is_cancelled()
            {
                Self::note_request_error(&mut state, error);
                state.pages.stale(&route);
            }
            let current =
                state.session_generation == snapshot.generation && !state.sign_out_in_progress;
            let copy = result.as_ref().ok().filter(|_| current).cloned();
            let mut emit_update = None;
            if waiter.is_none()
                && let Some(page) = &copy
            {
                state.pages.set_owner(&owner_key(snapshot.session.as_ref()));
                let changed = state.pages.refreshed(&route, page);
                if changed && state.current_route == route && state.pending_page.is_none() {
                    emit_update = Some(page.clone());
                }
            }
            (waiter, copy, emit_update)
        };
        if let Some(page) = emit_update {
            self.emit(UiEvent::PageLoaded { route: route.clone(), page });
        }
        if waiter.is_none()
            && let Some(page) = &copy
        {
            self.notify_artwork_prefetch(page);
        }
        if let Some(waiter) = waiter {
            self.finish_page(
                waiter.id,
                waiter.generation,
                snapshot.generation,
                snapshot.session.clone(),
                route.clone(),
                result,
            );
        } else if let Err(error) = &result
            && error.requires_sign_in()
        {
            self.handle_sign_in_error(error, Some(snapshot.generation));
        }
        // Last, so a click that waits for this load does not wait for the disk.
        if let Some(page) = copy {
            let _session_gate = self.gate_read();
            let current = {
                let state = self.lock();
                state.session_generation == snapshot.generation && !state.sign_out_in_progress
            };
            if current {
                self.save_page_copy(&route, &page, snapshot.session.as_ref());
            }
        }
    }

    /// The pointer rests on a tab or a card: its load may start before the click.
    pub(super) fn prefetch_hovered(self: &Arc<Self>, route: Route) {
        self.enqueue_prefetch(route, crate::pages::FRESH, PrefetchPriority::Hover);
    }

    /// Cards that stayed on screen: prefetch them in viewport order, behind
    /// hover intent and ahead of warm-up work.
    pub(super) fn prefetch_visible(self: &Arc<Self>, routes: Vec<Route>) {
        for route in routes {
            self.enqueue_prefetch(route, crate::pages::FRESH, PrefetchPriority::Visible);
        }
    }

    /// One warm-up route, without waiting for other pages.
    fn claim_warm(&self, route: &Route) -> WarmClaim {
        if !may_prefetch(route) {
            return WarmClaim::Done;
        }
        let mut state = self.lock();
        if state.prefetch_stopped || state.sign_out_in_progress {
            return WarmClaim::Stop;
        }
        if state.prefetch_offline_until.is_some_and(|until| Instant::now() < until) {
            return WarmClaim::Done;
        }
        if state.pages.fetched_within(route, WARM_FRESH)
            || state.prefetching.contains_key(route)
            || (state.current_route == *route && state.pending_page.is_some())
        {
            return WarmClaim::Done;
        }
        if needs_account(route) {
            if state.account_checking {
                return WarmClaim::WaitAccount;
            }
            let live =
                state.session.is_some() || matches!(state.account, AccountState::SignedIn(_));
            if !live {
                return WarmClaim::Done;
            }
        }
        let cancel = Cancellation::new();
        state.prefetching.insert(
            route.clone(),
            Prefetch {
                cancel: cancel.clone(),
                waiter: None,
                active: true,
                priority: PrefetchPriority::Background,
            },
        );
        let snapshot =
            RequestSession { generation: state.session_generation, session: state.session.clone() };
        WarmClaim::Claimed(Box::new(snapshot), cancel)
    }

    /// Playlists and cards likely to be opened next, after the main warm-up.
    fn likely_detail_routes(&self) -> (Vec<Route>, bool) {
        let (sidebar_ids, sidebar_waiting) = self.sidebar_prefetch_candidates();
        let mut routes: Vec<Route> = sidebar_ids
            .into_iter()
            .take(WARM_SIDEBAR_LIMIT)
            .map(|id| Route::Playlist { id })
            .collect();
        let home_routes: Vec<Route> = {
            let state = self.lock();
            let Some(UiLoadedPage::Home(home)) = state.pages.get(&Route::Home) else {
                return (routes, sidebar_waiting);
            };
            home.shelves
                .iter()
                .flat_map(|shelf| shelf.items.iter())
                .filter_map(media_route)
                .collect()
        };
        for route in home_routes {
            if routes.len() >= WARM_DETAIL_LIMIT {
                break;
            }
            if !routes.contains(&route) {
                routes.push(route);
            }
        }
        if routes.len() > WARM_SIDEBAR_LIMIT + WARM_HOME_LIMIT {
            routes.truncate(WARM_SIDEBAR_LIMIT + WARM_HOME_LIMIT);
        }
        (routes, sidebar_waiting)
    }
    /// Reads the main tabs the user has not seen yet, bounded and together
    /// where safe (Explore with the account check, Library and History together).
    fn run_warm_up(self: Arc<Self>, gap: Duration) {
        let started = Instant::now();
        if !gap.is_zero() {
            std::thread::sleep(gap.min(WARM_PATIENCE));
        }
        let mut waiting = vec![Route::Library { section: LibrarySection::Songs }, Route::History];
        let (checking, live) = {
            let state = self.lock();
            let live =
                state.session.is_some() || matches!(state.account, AccountState::SignedIn(_));
            (state.account_checking, live)
        };
        // When signed out Explore is the only tab to warm. Otherwise it follows
        // Library and History after the account check, so its copy belongs to
        // the confirmed account and a stop there ends it.
        let signed_out = !checking && !live;
        let mut explore_later = !signed_out;
        if signed_out {
            waiting.push(Route::Explore);
        }
        let progress = Arc::new((Mutex::new(0usize), Condvar::new()));
        let mut active: Vec<Cancellation> = Vec::new();
        loop {
            let mut stopped = false;
            let mut index = 0;
            while index < waiting.len() {
                match self.claim_warm(&waiting[index]) {
                    WarmClaim::Claimed(snapshot, cancel) => {
                        let route = waiting.remove(index);
                        active.push(cancel.clone());
                        *progress.0.lock().unwrap_or_else(PoisonError::into_inner) += 1;
                        let worker = Arc::clone(&self);
                        let done = Arc::clone(&progress);
                        self.runner.spawn(
                            "ytm-warm-page",
                            Box::new(move || {
                                worker.run_prefetch(route, *snapshot, cancel);
                                worker.prefetch_slot_finished();
                                let mut pending =
                                    done.0.lock().unwrap_or_else(PoisonError::into_inner);
                                *pending = pending.saturating_sub(1);
                                done.1.notify_all();
                            }),
                        );
                    }
                    WarmClaim::WaitAccount => index += 1,
                    WarmClaim::Done => {
                        waiting.remove(index);
                    }
                    WarmClaim::Stop => {
                        waiting.remove(index);
                        stopped = true;
                    }
                }
            }
            if stopped {
                for cancel in active.drain(..) {
                    cancel.cancel();
                }
                break;
            }
            let pending = *progress.0.lock().unwrap_or_else(PoisonError::into_inner);
            if waiting.is_empty() && pending == 0 {
                if explore_later {
                    explore_later = false;
                    let stop = {
                        let state = self.lock();
                        state.prefetch_stopped || state.sign_out_in_progress
                    };
                    if stop {
                        break;
                    }
                    waiting.push(Route::Explore);
                    continue;
                }
                break;
            }
            if started.elapsed() >= WARM_PATIENCE {
                for cancel in active.drain(..) {
                    cancel.cancel();
                }
                break;
            }
            let guard = progress.0.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = progress
                .1
                .wait_timeout(guard, Duration::from_millis(25))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        self.startup_warmup(StartupStepState::Done);
        if self.lock().prefetch_stopped || self.lock().sign_out_in_progress {
            return;
        }
        let detail_started = Instant::now();
        loop {
            if self.lock().prefetch_stopped || self.lock().sign_out_in_progress {
                return;
            }
            let (routes, sidebar_waiting) = self.likely_detail_routes();
            if routes.is_empty()
                && sidebar_waiting
                && self.has_live_account()
                && detail_started.elapsed() < WARM_PATIENCE
            {
                std::thread::sleep(if gap.is_zero() { Duration::from_millis(25) } else { gap });
                continue;
            }
            for route in routes {
                self.enqueue_prefetch(route, WARM_FRESH, PrefetchPriority::Background);
            }
            break;
        }
    }
}
enum WarmClaim {
    Claimed(Box<RequestSession>, Cancellation),
    WaitAccount,
    Done,
    Stop,
}

impl Controller {
    /// Reports the start to the loading screen. Call once, before the account
    /// check; the screen is left after `limit` at the latest.
    pub fn begin_startup(&self, limit: Duration) {
        let shown = self.inner.lock().pages.contains_key(&Route::Home);
        self.inner.startup_change(|startup| {
            use StartupStepState as S;
            startup.began = Some(Instant::now());
            startup.steps = Some([
                S::Done,
                if shown { S::Done } else { S::Skipped },
                S::Running,
                S::Pending,
                if shown { S::Done } else { S::Running },
                S::Skipped,
            ]);
            true
        });
        let weak = Arc::downgrade(&self.inner);
        let _ = std::thread::Builder::new().name("ytm-startup-limit".to_owned()).spawn(move || {
            let started = Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(50));
                let Some(inner) = weak.upgrade() else { return };
                {
                    let startup = inner.startup.lock().unwrap_or_else(PoisonError::into_inner);
                    let done = |step: Step| {
                        startup.steps.as_ref().is_some_and(|steps| {
                            !matches!(
                                steps[step as usize],
                                StartupStepState::Pending | StartupStepState::Running
                            )
                        })
                    };
                    if startup.late || (done(Step::Account) && done(Step::Home)) {
                        return;
                    }
                }
                if started.elapsed() >= limit {
                    inner.startup_change(|startup| {
                        let waiting = !startup.late && !startup.finished;
                        startup.late = true;
                        waiting
                    });
                    return;
                }
            }
        });
    }

    /// Marks the warm-up as still to come, so a cached Home shown before it
    /// starts does not end the loading screen for a single frame.
    pub fn expect_warm_up(&self) {
        self.inner.startup_warmup(StartupStepState::Pending);
    }

    /// Once per start, warms Explore, Library and History in the background,
    /// bounded and cancellable.
    pub fn start_warm_up(&self, gap: Duration) {
        if self.inner.warmed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.inner.startup_warmup(StartupStepState::Running);
        let weak = Arc::downgrade(&self.inner);
        self.inner.runner.spawn(
            "ytm-warm",
            Box::new(move || {
                let Some(inner) = weak.upgrade() else { return };
                inner.run_warm_up(gap);
            }),
        );
    }

    /// As resting the pointer on a tab or card does.
    pub fn perform_prefetch(&self, route: Route) {
        self.inner.prefetch_hovered(route);
    }

    /// As cards that stayed visible on screen do.
    pub fn perform_prefetch_visible(&self, routes: Vec<Route>) {
        self.inner.prefetch_visible(routes);
    }

    /// Pages and bytes held in memory.
    pub fn page_cache_stats(&self) -> (usize, usize) {
        self.inner.lock().pages.stats()
    }
}
