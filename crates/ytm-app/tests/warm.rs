//! Switching pages, disk copies, warm-up and start progress, against the demo
//! service with a delay on every request.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Gate, Harness, TempDir, wait_until};
use ytm_api::cache::{HomeCache, PageSnapshots};
use ytm_api::error::STOPPED_REASON;
use ytm_api::{
    AccountProfile, AccountState, ApiError, Cancellation, HomePage, LibrarySection, LibraryTarget,
    LikeState, LikeTarget, PlayReport, Session,
};
use ytm_app::controller::{PREFETCH_CONCURRENCY, PREFETCH_QUEUE_LIMIT};
use ytm_app::sign_in::{Credentials, SignIn};
use ytm_app::vault::SessionVault;
use ytm_store::Secrets;
use ytm_ui::view_model::{StartupStepState, StartupVm};
use ytm_ui::{Route, UiAction, UiEvent};

/// What one request took on the owner's line (the log shows 230 to 550 ms).
const LATENCY: Duration = Duration::from_millis(400);
const WAIT: Duration = Duration::from_secs(10);
const GAP: Duration = Duration::from_millis(10);
const COOKIE: &str = "SAPISID=synthetic";
const OTHER: &str = "SAPISID=someone-else";

fn library() -> Route {
    Route::Library { section: LibrarySection::Songs }
}

fn routes() -> Vec<(&'static str, Route)> {
    vec![
        ("Home", Route::Home),
        ("Explore", Route::Explore),
        ("Library", library()),
        ("History", Route::History),
        ("Queue", Route::Queue),
        ("Playlist", Route::Playlist { id: "PLdemo_roadtrip".into() }),
        ("Album", Route::Album { id: "MPREb_demo_01".into() }),
    ]
}

/// Time from the click to the event that carries the page, and what came.
fn visit(h: &mut Harness, route: &Route) -> (Duration, Vec<UiEvent>) {
    let from = Instant::now();
    h.perform(UiAction::Navigate(route.clone()));
    let events = h.events_until(WAIT, |events| loaded(events, route));
    let took = from.elapsed();
    for event in events.clone() {
        h.vm.apply_event(event);
    }
    (took, events)
}

fn loaded(events: &[UiEvent], route: &Route) -> bool {
    events.iter().any(|e| matches!(e, UiEvent::PageLoaded { route: shown, .. } if shown == route))
}

fn announced_loading(events: &[UiEvent]) -> bool {
    events.iter().any(|e| matches!(e, UiEvent::PageLoading { .. }))
}

fn announced_loading_for(events: &[UiEvent], route: &Route) -> bool {
    events.iter().any(|e| matches!(e, UiEvent::PageLoading { route: shown } if shown == route))
}

fn requests(h: &Harness) -> [usize; 3] {
    ["library", "history", "explore"].map(|method| h.api.auth_calls(method))
}

/// Signs in and waits for the sidebar's own read of the library.
fn signed_in_and_settled(name: &str) -> Harness {
    let h = Harness::new(name);
    sign_in(&h, COOKIE, "@first");
    assert!(wait_until(WAIT, || requests(&h) == [1, 0, 0]), "{:?}", requests(&h));
    std::thread::sleep(Duration::from_millis(100));
    h
}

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

fn answer(h: &Harness, cookie: &str, handle: &str) {
    let session = Session::from_cookie_header(cookie);
    h.api.set_session_verification(&session, Ok(AccountState::SignedIn(account(handle))));
}

fn sign_in(h: &Harness, cookie: &str, handle: &str) {
    answer(h, cookie, handle);
    let sign_in = SignIn { credentials: Credentials::Cookies(cookie.into()), context: None };
    h.controller.submit_sign_in(sign_in).recv_timeout(WAIT).expect("answer").expect("accepted");
}

/// Storage that outlives one run.
struct Disk {
    dir: TempDir,
    secrets: Arc<Secrets>,
}

impl Disk {
    fn new(name: &str) -> Self {
        Self { dir: TempDir::new(name), secrets: Arc::new(Secrets::in_memory()) }
    }

    fn cache(&self) -> PathBuf {
        self.dir.path().join("home.json")
    }

    fn run(&self, name: &str) -> Harness {
        let h = Harness::with_home_cache(name, HomeCache::new(self.cache()));
        h.controller
            .set_session_vault(Arc::new(SessionVault::with_secrets(Arc::clone(&self.secrets))));
        h
    }

    fn files(&self) -> Vec<String> {
        let mut files: Vec<String> = std::fs::read_dir(self.dir.path())
            .expect("cache folder")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        files
    }

    /// A first run that signs in and visits the main tabs.
    fn filled(name: &str) -> Self {
        let disk = Self::new(name);
        let mut h = disk.run(&format!("{name}-first"));
        sign_in(&h, COOKIE, "@first");
        // The sign-in clears other accounts' copies in the background; a page
        // saved while it runs can be lost.
        std::thread::sleep(Duration::from_millis(200));
        for route in [Route::Home, Route::Explore, library(), Route::History] {
            visit(&mut h, &route);
        }
        h.controller.flush_session_vault();
        // Only finished files: a save still writing its temporary file would
        // land after whatever the next run removes.
        let saved = || {
            let files = disk.files();
            files.len() == 4 && files.iter().all(|name| name.ends_with(".json"))
        };
        if !wait_until(Duration::from_secs(2), saved) {
            // That clean-up can still catch the Home copy being written: the
            // app only loses the copy, so ask for Home once more.
            visit(&mut h, &Route::Home);
            h.perform(UiAction::Refresh);
        }
        assert!(wait_until(WAIT, saved), "{:?}", disk.files());
        std::thread::sleep(Duration::from_millis(200));
        assert!(saved(), "{:?}", disk.files());
        disk
    }
}

fn explore_copy_of(dir: &Path, cookie: &str, handle: &str) -> bool {
    let session = Session::from_cookie_header(cookie).with_account(account(handle));
    PageSnapshots::new(dir)
        .load::<ytm_api::ExplorePage>("explore", &HomeCache::account_key(&session))
        .is_some()
}

#[test]
fn a_second_visit_is_shown_at_once() {
    let mut h = Harness::new("measure");
    sign_in(&h, COOKIE, "@first");
    h.api.set_latency(LATENCY);
    let mut second = Vec::new();
    for round in ["first", "second"] {
        for (name, route) in routes() {
            let (took, events) = visit(&mut h, &route);
            println!("MEASURE {round} {name} {} ms", took.as_millis());
            if round == "second" {
                second.push((name, took, announced_loading(&events)));
            }
        }
    }
    for (name, took, loading) in second {
        assert!(took < Duration::from_millis(50), "{name} took {took:?}");
        assert!(!loading, "{name} showed a loading state");
    }
    let (pages, bytes) = h.controller.page_cache_stats();
    println!("MEASURE cache {pages} pages {bytes} bytes");
}

#[test]
fn a_like_updates_the_kept_page_and_the_next_visit_reads_it_again() {
    let mut h = Harness::new("like");
    sign_in(&h, COOKIE, "@first");
    let (_, events) = visit(&mut h, &Route::History);
    let id = events
        .iter()
        .find_map(|e| match e {
            UiEvent::PageLoaded { page: ytm_ui::LoadedPage::History(page), .. } => {
                Some(page.groups[0].tracks[0].video_id.clone())
            }
            _ => None,
        })
        .expect("a song");
    visit(&mut h, &Route::Home);
    assert_eq!(h.api.auth_calls("history"), 1);
    // Back within half a minute: shown from memory, nothing asked.
    visit(&mut h, &Route::History);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("history"), 1);
    visit(&mut h, &Route::Home);

    h.perform(UiAction::SetLike { target: LikeTarget::track(id.clone()), state: LikeState::Liked });
    assert!(wait_until(WAIT, || !h.api.like_calls().is_empty()));
    std::thread::sleep(Duration::from_millis(100));
    h.channel.drain();
    let (_, events) = visit(&mut h, &Route::History);
    let like = events.iter().find_map(|e| match e {
        UiEvent::PageLoaded { page: ytm_ui::LoadedPage::History(page), .. } => {
            Some(page.groups[0].tracks[0].like)
        }
        _ => None,
    });
    assert_eq!(like, Some(LikeState::Liked), "the kept page carries the rating");
    assert!(wait_until(WAIT, || h.api.auth_calls("history") == 2), "and it is read again");
}

/// Goes to History from Home and says how often it has been asked for by then.
fn history_visit(h: &mut Harness, expected: usize) {
    visit(h, &Route::Home);
    h.channel.drain();
    visit(h, &Route::History);
    assert!(wait_until(WAIT, || h.api.auth_calls("history") >= expected));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("history"), expected);
}

#[test]
fn a_recent_page_is_asked_for_again_only_after_a_change() {
    let mut h = Harness::new("recent");
    sign_in(&h, COOKIE, "@first");
    history_visit(&mut h, 1);
    history_visit(&mut h, 1);

    h.perform(UiAction::AddToPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        video_id: "demo_track_25".into(),
    });
    assert!(wait_until(WAIT, || h.api.auth_calls("add_to_playlist") == 1));
    std::thread::sleep(Duration::from_millis(100));
    history_visit(&mut h, 2);

    h.perform(UiAction::SetLibrary {
        target: LibraryTarget::Track { video_id: "demo_track_25".into() },
        add: true,
    });
    std::thread::sleep(Duration::from_millis(150));
    history_visit(&mut h, 3);

    h.perform(UiAction::SetNotInterested {
        video_id: "demo_track_25".into(),
        on: true,
        queue_index: None,
    });
    history_visit(&mut h, 4);

    // A play the account's history now holds.
    let generation = h.controller.active_session_generation().expect("signed in");
    let report = h.controller.report_play_for_generation("v", generation, &Cancellation::new());
    assert_eq!(report, PlayReport::Reported);
    history_visit(&mut h, 5);

    // A failed refresh; the next visit asks again.
    h.api.fail_next_auth("history", 1, ApiError::Unavailable("down".into()));
    h.perform(UiAction::Refresh);
    assert!(wait_until(WAIT, || h.api.auth_calls("history") == 6));
    std::thread::sleep(Duration::from_millis(100));
    history_visit(&mut h, 7);
    history_visit(&mut h, 7);

    // Signing out and in drops the kept pages.
    let before = h.api.auth_calls("history");
    h.perform(UiAction::SignOut);
    // It finishes on another thread; a sign-in before that is refused.
    assert!(wait_until(WAIT, || h.controller.current_session().is_none()));
    sign_in(&h, OTHER, "@second");
    visit(&mut h, &Route::Home);
    visit(&mut h, &Route::History);
    assert!(wait_until(WAIT, || h.api.auth_calls("history") > before));
}

#[test]
fn after_a_restart_the_pages_are_there_before_the_account_is_confirmed() {
    let disk = Disk::filled("restart");
    let mut h = disk.run("restart-second");
    let gate = Gate::new();
    let session = Session::from_cookie_header(COOKIE);
    h.api.set_session_verification_gated(
        &session,
        Ok(AccountState::SignedIn(account("@first"))),
        Arc::clone(&gate),
    );
    let controller = h.controller.clone();
    let restore = std::thread::spawn(move || controller.restore_stored_session());
    assert!(gate.wait_started(WAIT));
    for route in [Route::Explore, library(), Route::History, Route::Home] {
        let (took, events) = visit(&mut h, &route);
        assert!(took < Duration::from_millis(50), "{route:?} took {took:?}");
        assert!(!announced_loading(&events), "{route:?}");
    }
    assert_eq!(requests(&h), [0, 0, 0], "nothing is asked for nobody");
    gate.release();
    restore.join().expect("restore");
    assert_eq!(h.controller.wait_for_confirmed_account(WAIT), Ok(()));
    let (took, _) = visit(&mut h, &Route::History);
    assert!(took < Duration::from_millis(50), "confirming the account keeps the pages");
}

#[test]
fn a_launch_keeps_the_saved_home_until_the_account_is_confirmed() {
    let disk = Disk::filled("launch-keeps");
    let mut h = disk.run("launch-keeps-second");
    let gate = Gate::new();
    let session = Session::from_cookie_header(COOKIE);
    h.api.set_session_verification_gated(
        &session,
        Ok(AccountState::SignedIn(account("@first"))),
        Arc::clone(&gate),
    );
    h.controller.restore_stored_session_async();
    h.controller.refresh_background();
    h.perform(UiAction::Refresh);
    assert!(gate.wait_started(WAIT));
    std::thread::sleep(Duration::from_millis(200));
    let held = h.events_until(Duration::from_millis(50), |_| false);
    let asked_for_nobody = h.api.auth_calls("home");
    assert!(!announced_loading(&held), "the saved Home stays");
    assert!(!held.iter().any(|e| matches!(e, UiEvent::Navigated { .. })), "no reload");
    gate.release();
    assert_eq!(asked_for_nobody, 0, "nothing is asked for nobody");
    assert_eq!(h.controller.wait_for_confirmed_account(WAIT), Ok(()));
    assert!(wait_until(WAIT, || h.api.auth_calls("home") >= 1), "then Home is read");
    let after = h.events_until(Duration::from_millis(200), |_| false);
    assert!(!announced_loading(&after), "the saved Home is not blanked");
}

fn explore_title(events: &[UiEvent]) -> Option<String> {
    events.iter().find_map(|event| match event {
        UiEvent::PageLoaded { page: ytm_ui::LoadedPage::Explore(page), .. } => {
            Some(page.title.clone())
        }
        _ => None,
    })
}

fn page_events(events: &[UiEvent]) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(
                e,
                UiEvent::PageLoading { .. }
                    | UiEvent::PageLoaded { .. }
                    | UiEvent::PageFailed { .. }
                    | UiEvent::Navigated { .. }
            )
        })
        .count()
}

#[test]
fn a_quiet_refresh_or_renewal_never_swaps_the_shown_page() {
    let mut h = Harness::new("quiet-hold");
    sign_in(&h, COOKIE, "@first");
    visit(&mut h, &Route::Explore);
    std::thread::sleep(Duration::from_millis(100));
    h.channel.drain();
    let quiet = |h: &Harness, calls: usize| {
        h.controller.refresh_background();
        assert!(wait_until(WAIT, || h.api.auth_calls("explore") == calls));
        h.events_until(Duration::from_millis(200), |_| false)
    };
    assert_eq!(page_events(&quiet(&h, 2)), 0, "equal data changes nothing");
    *h.api.explore_title.lock().unwrap() = Some("Newer".into());
    assert_eq!(page_events(&quiet(&h, 3)), 0, "new data waits");
    h.controller.apply_client_rotation(
        Session::from_cookie_header("SAPISID=synthetic; SIDCC=next")
            .with_account(account("@first")),
    );
    let renewed = h.events_until(Duration::from_millis(200), |_| false);
    assert_eq!(page_events(&renewed), 0, "a renewal keeps the page");
    // The next opening starts with the new content and does not swap again.
    visit(&mut h, &Route::Home);
    let (_, events) = visit(&mut h, &Route::Explore);
    assert_eq!(explore_title(&events).as_deref(), Some("Newer"));
    // Refresh is the user asking: it shows at once.
    *h.api.explore_title.lock().unwrap() = Some("Asked".into());
    h.perform(UiAction::Refresh);
    let events = h.events_until(WAIT, |events| explore_title(events).is_some());
    assert_eq!(explore_title(&events).as_deref(), Some("Asked"));
}

fn ready(events: &[UiEvent]) -> bool {
    startup(events).iter().any(|view| view.ready)
}

/// A second start with saved pages and a stored sign-in, the screen reported.
fn start(disk: &Disk, name: &str, set_up: impl FnOnce(&Harness)) -> (Harness, Instant) {
    let h = disk.run(name);
    set_up(&h);
    let from = Instant::now();
    h.controller.begin_startup(Duration::from_secs(5));
    h.controller.restore_stored_session_async();
    h.controller.refresh_background();
    (h, from)
}

#[test]
fn the_loading_screen_waits_for_the_sign_in_even_with_saved_pages() {
    let disk = Disk::filled("screen-waits");
    let gate = Gate::new();
    let (h, _) = start(&disk, "screen-waits-second", |h| {
        h.api.set_session_verification_gated(
            &Session::from_cookie_header(COOKIE),
            Ok(AccountState::SignedIn(account("@first"))),
            Arc::clone(&gate),
        );
    });
    assert!(gate.wait_started(WAIT));
    let held = h.events_until(Duration::from_millis(300), |_| false);
    assert!(!ready(&held), "Home is saved, but not yet signed in");
    assert!(
        held.iter().any(|e| matches!(e, UiEvent::Account(AccountState::SignedIn(_)))),
        "the remembered account is there at once"
    );
    gate.release();
    let events = h.events_until(WAIT, ready);
    assert!(ready(&events));
    assert_eq!(h.controller.wait_for_confirmed_account(WAIT), Ok(()));
}

#[test]
fn a_slow_check_opens_at_the_limit_and_finishes_behind() {
    let disk = Disk::filled("screen-slow");
    let gate = Gate::new();
    let (h, from) = start(&disk, "screen-slow-second", |h| {
        h.api.set_session_verification_gated(
            &Session::from_cookie_header(COOKIE),
            Ok(AccountState::SignedIn(account("@first"))),
            Arc::clone(&gate),
        );
    });
    let events = h.events_until(WAIT, ready);
    let took = from.elapsed();
    assert!(ready(&events) && took >= Duration::from_secs(5), "{took:?}");
    assert!(took < Duration::from_secs(6), "{took:?}");
    gate.release();
    assert_eq!(h.controller.wait_for_confirmed_account(WAIT), Ok(()));
    let after = h.events_until(Duration::from_millis(300), |_| false);
    assert!(!announced_loading(&after), "confirming does not move the page");
}

#[test]
fn offline_expired_and_signed_out_starts_open_at_once() {
    let disk = Disk::filled("screen-offline");
    let session = Session::from_cookie_header(COOKIE);
    for (name, answer) in
        [("offline", Err(ApiError::Offline)), ("expired", Ok(AccountState::Expired))]
    {
        let (h, from) = start(&disk, &format!("screen-{name}"), |h| {
            h.api.set_session_verification(&session, answer);
        });
        let events = h.events_until(WAIT, ready);
        assert!(ready(&events), "{name}");
        assert!(from.elapsed() < Duration::from_secs(1), "{name} {:?}", from.elapsed());
        if name == "expired" {
            let mut events = events;
            events.extend(h.events_until(Duration::from_millis(200), |_| false));
            assert!(
                events.iter().any(|e| matches!(e, UiEvent::Account(AccountState::Expired))),
                "the sign-in message: {events:?}"
            );
        }
    }
    let empty = Disk::new("screen-signed-out");
    let (h, from) = start(&empty, "screen-signed-out-run", |_| {});
    assert!(ready(&h.events_until(WAIT, ready)));
    assert!(from.elapsed() < Duration::from_secs(1), "{:?}", from.elapsed());
}

/// Not a check: prints the time from the start of the check to a usable,
/// signed-in app at three line speeds.
#[test]
fn measure_the_signed_in_start() {
    let disk = Disk::filled("measure-start");
    for delay in [0, 200, 1000] {
        let (h, from) = start(&disk, &format!("measure-start-{delay}"), |h| {
            h.api.set_latency(Duration::from_millis(delay));
            h.api.set_renewable();
            answer(h, COOKIE, "@first");
        });
        let events = h.events_until(WAIT, ready);
        let screen = from.elapsed();
        assert!(ready(&events));
        assert_eq!(h.controller.wait_for_confirmed_account(WAIT), Ok(()));
        let confirmed = from.elapsed();
        println!(
            "MEASURE start delay {delay} ms: screen left {} ms, signed in {} ms",
            screen.as_millis(),
            confirmed.as_millis()
        );
    }
}

#[test]
fn a_start_sends_one_check_and_one_renewal_and_waits_only_for_the_check() {
    let disk = Disk::filled("start-requests");
    let (h, _) = start(&disk, "start-requests-second", |h| {
        h.api.set_renewable();
        answer(h, COOKIE, "@first");
    });
    assert!(ready(&h.events_until(WAIT, ready)));
    assert!(wait_until(WAIT, || h.api.renewal_calls() == 1), "{}", h.api.renewal_calls());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((h.api.verification_calls().len(), h.api.renewal_calls()), (1, 1));
}

/// A second start with a stored sign-in but no saved pages, the check held.
fn start_without_copies(
    name: &str,
    answer: Result<AccountState, ApiError>,
) -> (Harness, Arc<Gate>) {
    let disk = Disk::filled(name);
    for entry in std::fs::read_dir(disk.dir.path()).expect("cache folder").flatten() {
        let _ = std::fs::remove_file(entry.path());
    }
    let h = disk.run(&format!("{name}-second"));
    let gate = Gate::new();
    let session = Session::from_cookie_header(COOKIE);
    h.api.set_session_verification_gated(&session, answer, Arc::clone(&gate));
    h.controller.begin_startup(Duration::from_secs(5));
    h.controller.restore_stored_session_async();
    h.controller.refresh_background();
    assert!(gate.wait_started(WAIT));
    (h, gate)
}

#[test]
fn a_confirmed_account_never_replaces_a_page_it_just_showed() {
    let (mut h, gate) =
        start_without_copies("no-replace", Ok(AccountState::SignedIn(account("@first"))));
    let mut events = h.events_until(Duration::from_millis(300), |_| false);
    let asked_for_nobody = h.api.auth_calls("home");
    gate.release();
    events.extend(h.events_until(WAIT, |events| loaded(events, &Route::Home)));
    events.extend(h.events_until(Duration::from_millis(300), |_| false));
    let mut replaced = false;
    for event in events {
        if matches!(event, UiEvent::PageLoading { .. }) {
            replaced |= h.vm.content.is_ready();
        }
        h.vm.apply_event(event);
    }
    assert!(!replaced, "a shown page was thrown away");
    assert!(h.vm.content.is_ready(), "the signed-in Home is shown");
    assert_eq!(asked_for_nobody, 0, "nothing is asked for nobody");
}

#[test]
fn a_refused_stored_sign_in_without_copies_still_gets_a_home() {
    let (h, gate) = start_without_copies("refused-home", Ok(AccountState::Expired));
    gate.release();
    let events = h.events_until(WAIT, |events| loaded(events, &Route::Home));
    assert!(loaded(&events, &Route::Home), "{events:?}");
}

#[test]
fn another_account_never_sees_the_kept_pages() {
    let disk = Disk::filled("other");
    let mut h = disk.run("other-second");
    sign_in(&h, OTHER, "@second");
    for route in [Route::Explore, library(), Route::History] {
        let (_, events) = visit(&mut h, &route);
        let first_of_route = events
            .iter()
            .position(|e| matches!(e, UiEvent::PageLoading { route: shown } if *shown == route));
        assert!(first_of_route.is_some(), "{route:?} came from the other account");
    }
    assert!(wait_until(WAIT, || !explore_copy_of(disk.dir.path(), COOKIE, "@first")));
    // And back in memory only: switching in the same run.
    visit(&mut h, &Route::Home);
    sign_in(&h, COOKIE, "@first");
    let (_, events) = visit(&mut h, &Route::History);
    assert!(announced_loading(&events));
}

#[test]
fn a_refused_stored_sign_in_drops_its_pages() {
    let disk = Disk::filled("refused");
    let h = disk.run("refused-second");
    let session = Session::from_cookie_header(COOKIE);
    h.api.set_session_verification(&session, Ok(AccountState::Expired));
    h.controller.restore_stored_session();
    assert!(wait_until(WAIT, || disk.files().is_empty()), "{:?}", disk.files());
    assert_eq!(h.controller.page_cache_stats().0, 0);
}

#[test]
fn signing_out_removes_the_disk_copies() {
    let disk = Disk::filled("sign-out");
    let mut h = disk.run("sign-out-second");
    answer(&h, COOKIE, "@first");
    h.controller.restore_stored_session();
    h.perform(UiAction::SignOut);
    assert!(wait_until(WAIT, || disk.files().is_empty()), "{:?}", disk.files());
}

#[test]
fn warm_up_reads_three_pages_once() {
    let mut h = signed_in_and_settled("warm");
    h.controller.start_warm_up(GAP);
    h.controller.start_warm_up(GAP);
    assert!(wait_until(WAIT, || requests(&h) == [2, 1, 1]), "{:?}", requests(&h));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(requests(&h), [2, 1, 1]);
    h.channel.drain();
    for route in [library(), Route::History, Route::Explore] {
        let (took, _) = visit(&mut h, &route);
        assert!(took < Duration::from_millis(50), "{route:?} took {took:?}");
    }
}

#[test]
fn warm_up_signed_out_reads_explore_only_and_stops_at_a_block() {
    let h = Harness::new("warm-out");
    h.controller.start_warm_up(GAP);
    assert!(wait_until(WAIT, || requests(&h) == [0, 0, 1]), "{:?}", requests(&h));

    let h = signed_in_and_settled("warm-stop");
    h.api.fail_next_auth("history", 1, ApiError::Unavailable(STOPPED_REASON.into()));
    h.controller.start_warm_up(GAP);
    assert!(wait_until(WAIT, || requests(&h) == [2, 1, 0]), "{:?}", requests(&h));
    std::thread::sleep(Duration::from_millis(200));
    h.controller.perform_prefetch(Route::Explore);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(requests(&h), [2, 1, 0]);
}

#[test]
fn a_click_during_a_hover_load_waits_for_it_and_shares_one_fetch() {
    let mut h = Harness::new("hover");
    h.api.set_latency(LATENCY);
    h.perform(UiAction::PrefetchRoute { route: Route::Explore });
    h.perform(UiAction::PrefetchRoute { route: Route::Explore });
    std::thread::sleep(Duration::from_millis(100));
    let (took, _) = visit(&mut h, &Route::Explore);
    assert!(took < LATENCY, "{took:?}");
    assert_eq!(h.api.auth_calls("explore"), 1);

    let playlist = Route::Playlist { id: "PLdemo_roadtrip".into() };
    h.perform(UiAction::PrefetchRoute { route: playlist.clone() });
    h.perform(UiAction::PrefetchRoute { route: playlist.clone() });
    std::thread::sleep(Duration::from_millis(100));
    let (took, events) = visit(&mut h, &playlist);
    assert!(took < LATENCY, "click waited less than a fresh fetch: {took:?}");
    assert_eq!(h.api.auth_calls("playlist"), 1, "hover and click share one fetch");
    let tracks = events.iter().find_map(|event| match event {
        UiEvent::PageLoaded { route, page: ytm_ui::LoadedPage::Playlist(page) }
            if *route == playlist =>
        {
            Some(page.tracks.len())
        }
        _ => None,
    });
    assert!(tracks.unwrap_or(0) > 0, "tracks arrived");
}

fn tracks_of(route: &Route, events: &[UiEvent]) -> Option<usize> {
    events.iter().find_map(|event| match event {
        UiEvent::PageLoaded { route: shown, page } if shown == route => match page {
            ytm_ui::LoadedPage::Playlist(page) => Some(page.tracks.len()),
            ytm_ui::LoadedPage::Album(page) => Some(page.tracks.len()),
            _ => None,
        },
        _ => None,
    })
}

#[test]
fn album_and_playlist_hover_prefetch_make_the_click_instant() {
    let playlist = Route::Playlist { id: "PLdemo_roadtrip".into() };
    let album = Route::Album { id: "MPREb_demo_01".into() };

    // A cold playlist click waits for the network and shows the loading state.
    let mut h = Harness::new("detail-latency");
    sign_in(&h, COOKIE, "@first");
    h.api.set_latency(LATENCY);
    let (cold_took, cold_events) = visit(&mut h, &playlist);
    assert!(cold_took >= Duration::from_millis(350), "cold click took {cold_took:?}");
    assert!(announced_loading(&cold_events));
    assert!(tracks_of(&playlist, &cold_events).unwrap_or(0) > 0);

    // Resting on a playlist starts its load; the click then shows it at once.
    let mut h = Harness::new("detail-hover-playlist");
    sign_in(&h, COOKIE, "@first");
    h.api.set_latency(LATENCY);
    h.perform(UiAction::PrefetchRoute { route: playlist.clone() });
    h.perform(UiAction::PrefetchRoute { route: playlist.clone() });
    assert!(
        wait_until(WAIT, || h.api.auth_calls("playlist") == 1
            && h.controller.page_cache_stats().0 >= 1),
        "prefetch did not finish"
    );
    h.channel.drain();
    let (warm_took, warm_events) = visit(&mut h, &playlist);
    println!(
        "MEASURE detail click cold_playlist={} ms hover_prefetched_playlist={} ms",
        cold_took.as_millis(),
        warm_took.as_millis()
    );
    assert!(warm_took < Duration::from_millis(50), "warm click took {warm_took:?}");
    assert!(!announced_loading_for(&warm_events, &playlist));
    assert!(tracks_of(&playlist, &warm_events).unwrap_or(0) > 0);
    assert_eq!(h.api.auth_calls("playlist"), 1, "the click reused the hover fetch");

    // The same for an album, with focus/hover prefetch and a disk copy.
    let mut h = Harness::new("detail-hover-album");
    h.api.set_latency(LATENCY);
    h.perform(UiAction::PrefetchRoute { route: album.clone() });
    assert!(
        wait_until(WAIT, || h.api.auth_calls("album") == 1
            && h.controller.page_cache_stats().0 >= 1),
        "album prefetch did not finish"
    );
    h.channel.drain();
    let (took, events) = visit(&mut h, &album);
    assert!(took < Duration::from_millis(50), "warm album click took {took:?}");
    assert!(!announced_loading_for(&events, &album));
    assert!(tracks_of(&album, &events).unwrap_or(0) > 0);
    assert_eq!(h.api.auth_calls("album"), 1);
}

#[test]
fn visible_prefetch_batch_makes_first_clicks_instant() {
    let playlist = Route::Playlist { id: "PLdemo_roadtrip".into() };
    let album = Route::Album { id: "MPREb_demo_01".into() };
    let mut h = Harness::new("visible-instant");
    h.api.set_latency(LATENCY);
    h.perform(UiAction::PrefetchVisible { routes: vec![playlist.clone(), album.clone()] });
    assert!(
        wait_until(WAIT, || {
            h.api.auth_calls("playlist") == 1
                && h.api.auth_calls("album") == 1
                && h.controller.page_cache_stats().0 >= 2
        }),
        "visible batch prefetch did not finish"
    );
    h.channel.drain();
    let (playlist_took, playlist_events) = visit(&mut h, &playlist);
    assert!(
        playlist_took < Duration::from_millis(50),
        "visible-prefetched playlist click took {playlist_took:?}"
    );
    assert!(!announced_loading_for(&playlist_events, &playlist));
    assert!(tracks_of(&playlist, &playlist_events).unwrap_or(0) > 0);
    assert_eq!(h.api.auth_calls("playlist"), 1);

    let (album_took, album_events) = visit(&mut h, &album);
    assert!(
        album_took < Duration::from_millis(50),
        "visible-prefetched album click took {album_took:?}"
    );
    assert!(!announced_loading_for(&album_events, &album));
    assert!(tracks_of(&album, &album_events).unwrap_or(0) > 0);
    assert_eq!(h.api.auth_calls("album"), 1);
    println!(
        "MEASURE visible prefetch click playlist={} ms album={} ms",
        playlist_took.as_millis(),
        album_took.as_millis()
    );
}

#[test]
fn clicking_an_in_flight_visible_prefetch_joins_the_same_request() {
    let playlist = Route::Playlist { id: "PLdemo_roadtrip".into() };
    let mut h = Harness::new("visible-join");
    let gate = Gate::new();
    h.api.set_method_gate("playlist", Some(Arc::clone(&gate)));
    h.perform(UiAction::PrefetchVisible { routes: vec![playlist.clone()] });
    assert!(gate.wait_started(WAIT));
    h.channel.drain();
    let from = Instant::now();
    h.perform(UiAction::Navigate(playlist.clone()));
    std::thread::sleep(Duration::from_millis(80));
    gate.release();
    let events = h.events_until(WAIT, |events| loaded(events, &playlist));
    let took = from.elapsed();
    assert!(h.api.auth_calls("playlist") == 1, "click started a duplicate fetch");
    assert_eq!(h.api.method_ids("playlist"), vec!["PLdemo_roadtrip".to_owned()]);
    assert!(tracks_of(&playlist, &events).unwrap_or(0) > 0);
    assert!(announced_loading_for(&events, &playlist));
    println!("MEASURE in-flight visible click waited {} ms for the shared fetch", took.as_millis());
}

#[test]
fn visible_prefetch_is_bounded_and_keeps_top_cards_first() {
    let ids = [
        "PLdemo_roadtrip",
        "PLdemo_evening",
        "PLdemo_discover",
        "PLrecap_2026",
        "PLrecap_sep_nov",
        "PLrecap_jun_aug",
        "PLdemo_community_0_0",
        "PLdemo_community_0_1",
        "PLdemo_community_0_2",
        "PLdemo_community_1_0",
        "PLdemo_community_1_1",
        "PLdemo_community_1_2",
        "PLdemo_community_2_0",
        "PLdemo_community_2_1",
        "PLdemo_community_2_2",
        "PLdemo_community_3_0",
        "PLdemo_community_3_1",
        "PLdemo_community_3_2",
        "PLdemo_community_4_0",
        "PLdemo_community_4_1",
    ];
    let routes: Vec<Route> =
        ids.iter().map(|id| Route::Playlist { id: (*id).to_owned() }).collect();
    let mut h = Harness::new("visible-bounded");
    let gate = Gate::new();
    h.api.set_method_gate("playlist", Some(Arc::clone(&gate)));
    h.perform(UiAction::PrefetchVisible { routes: routes.clone() });
    // Repeating the same visible frame must not add fetches.
    h.perform(UiAction::PrefetchVisible { routes: routes.clone() });
    assert!(gate.wait_started(WAIT));
    assert!(wait_until(WAIT, || { h.api.auth_calls("playlist") == PREFETCH_CONCURRENCY }));
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(h.api.auth_calls("playlist"), PREFETCH_CONCURRENCY);
    assert!(h.api.max_active("playlist") <= PREFETCH_CONCURRENCY);
    let started: std::collections::HashSet<String> =
        h.api.method_ids("playlist").into_iter().collect();
    assert_eq!(
        started,
        [ids[0].to_owned(), ids[1].to_owned()].into_iter().collect(),
        "the first two visible cards start first"
    );
    gate.release();
    let bound = PREFETCH_CONCURRENCY + PREFETCH_QUEUE_LIMIT;
    assert!(wait_until(WAIT, || h.api.auth_calls("playlist") == bound));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("playlist"), bound, "queue stayed bounded");
    assert!(h.api.max_active("playlist") <= PREFETCH_CONCURRENCY);
    let fetched: std::collections::HashSet<String> =
        h.api.method_ids("playlist").into_iter().collect();
    let allowed: std::collections::HashSet<String> =
        ids[..bound].iter().map(|id| (*id).to_owned()).collect();
    assert!(fetched.is_subset(&allowed), "only the top visible cards fetched: {fetched:?}");
    assert_eq!(fetched.len(), bound, "each visible route fetched once");
}

#[test]
fn visible_prefetch_stops_offline_rate_limited_and_skips_signed_out_account_pages() {
    let routes = |from: usize| -> Vec<Route> {
        ["PLdemo_roadtrip", "PLdemo_evening", "PLdemo_discover", "PLrecap_2026"]
            .into_iter()
            .enumerate()
            .map(|(index, id)| Route::Playlist { id: format!("{id}_{}", from + index) })
            .collect()
    };

    let mut h = Harness::new("visible-offline");
    h.api.fail_next_auth("playlist", 10, ApiError::Offline);
    h.perform(UiAction::PrefetchVisible { routes: routes(0) });
    std::thread::sleep(Duration::from_millis(150));
    let calls = h.api.auth_calls("playlist");
    assert!((1..=PREFETCH_CONCURRENCY).contains(&calls), "offline stopped the queue: {calls}");
    h.perform(UiAction::PrefetchVisible { routes: routes(1) });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("playlist"), calls, "offline backoff stops more visible loads");

    let mut h = Harness::new("visible-rate-limit");
    h.api.fail_next_auth("playlist", 10, ApiError::RateLimited { retry_after_secs: Some(60) });
    h.perform(UiAction::PrefetchVisible { routes: routes(0) });
    std::thread::sleep(Duration::from_millis(150));
    let calls = h.api.auth_calls("playlist");
    assert!((1..=PREFETCH_CONCURRENCY).contains(&calls), "rate limit stopped the queue: {calls}");
    h.perform(UiAction::PrefetchVisible { routes: routes(1) });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("playlist"), calls, "rate limit keeps prefetch stopped");

    let mut h = Harness::new("visible-signed-out");
    let playlist = Route::Playlist { id: "PLdemo_roadtrip".into() };
    h.perform(UiAction::PrefetchVisible {
        routes: vec![Route::Library { section: LibrarySection::Songs }, Route::History, playlist],
    });
    assert!(wait_until(WAIT, || h.api.auth_calls("playlist") == 1));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("library"), 0);
    assert_eq!(h.api.auth_calls("history"), 0);
}

#[test]
fn detail_copies_load_from_disk_instantly_and_refresh_without_blanking() {
    let playlist = Route::Playlist { id: "PLdemo_roadtrip".into() };
    let album = Route::Album { id: "MPREb_demo_01".into() };
    let disk = Disk::new("detail-disk");
    {
        let mut h = disk.run("detail-disk-first");
        sign_in(&h, COOKIE, "@first");
        visit(&mut h, &playlist);
        visit(&mut h, &album);
        h.controller.flush_session_vault();
    }
    assert!(wait_until(WAIT, || {
        let files = disk.files();
        files.iter().any(|name| name.starts_with("page-playlist-"))
            && files.iter().any(|name| name.starts_with("page-album-"))
    }));

    // Second run: no account yet confirmed, and the network held on a gate.
    let mut h = disk.run("detail-disk-second");
    let session = Session::from_cookie_header(COOKIE);
    h.api.set_session_verification(&session, Ok(AccountState::SignedIn(account("@first"))));
    h.controller.restore_stored_session();
    assert_eq!(h.controller.wait_for_confirmed_account(WAIT), Ok(()));
    let gate = Gate::new();
    h.api.set_method_gate("playlist", Some(Arc::clone(&gate)));
    h.api.set_latency(LATENCY);
    let (took, events) = visit(&mut h, &playlist);
    assert!(took < Duration::from_millis(50), "disk click took {took:?}");
    assert!(!announced_loading_for(&events, &playlist), "a disk copy must not blank the page");
    assert!(tracks_of(&playlist, &events).unwrap_or(0) > 0, "tracks shown from disk");
    for event in events {
        h.vm.apply_event(event);
    }
    assert!(h.vm.content.is_ready(), "cached tracks stay visible during refresh");
    assert!(gate.wait_started(WAIT), "stale-while-revalidate refresh started");
    std::thread::sleep(Duration::from_millis(100));
    let during = h.channel.drain();
    assert!(
        !during
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoading { route } if *route == playlist)),
        "background refresh must not announce loading"
    );
    for event in during {
        h.vm.apply_event(event);
    }
    assert!(h.vm.content.is_ready(), "refresh keeps the cached tracks visible");
    gate.release();
    assert!(wait_until(WAIT, || h.api.auth_calls("playlist") >= 1));

    let (took, events) = visit(&mut h, &album);
    assert!(took < Duration::from_millis(50), "disk album click took {took:?}");
    assert!(!announced_loading(&events));
    assert!(tracks_of(&album, &events).unwrap_or(0) > 0);
}

#[test]
fn another_account_never_sees_detail_copies_either() {
    let playlist = Route::Playlist { id: "PLdemo_roadtrip".into() };
    let disk = Disk::new("detail-other");
    {
        let mut h = disk.run("detail-other-first");
        sign_in(&h, COOKIE, "@first");
        visit(&mut h, &playlist);
        h.controller.flush_session_vault();
        assert!(wait_until(WAIT, || {
            disk.files().iter().any(|name| name.starts_with("page-playlist-"))
        }));
    }
    let h = disk.run("detail-other-second");
    sign_in(&h, OTHER, "@second");
    let mut h = h;
    let (_, events) = visit(&mut h, &playlist);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::PageLoading { route } if *route == playlist)),
        "the other account must load the playlist from the network"
    );
    let first = Session::from_cookie_header(COOKIE).with_account(account("@first"));
    let name = ytm_api::cache::route_snapshot_name("playlist", "PLdemo_roadtrip");
    assert!(wait_until(WAIT, || {
        PageSnapshots::new(disk.dir.path())
            .load::<ytm_api::PlaylistPage>(&name, &HomeCache::account_key(&first))
            .is_none()
    }));
}

#[test]
fn a_playlist_edit_invalidates_its_memory_and_disk_copy() {
    use ytm_api::PlaylistEdit;
    let playlist = Route::Playlist { id: "PLdemo_roadtrip".into() };
    let disk = Disk::new("detail-edit");
    let mut h = disk.run("detail-edit-run");
    sign_in(&h, COOKIE, "@first");
    visit(&mut h, &playlist);
    assert!(wait_until(WAIT, || {
        disk.files().iter().any(|name| name.starts_with("page-playlist-"))
    }));
    let calls = h.api.auth_calls("playlist");
    h.perform(UiAction::EditPlaylist {
        playlist_id: "PLdemo_roadtrip".into(),
        edit: PlaylistEdit::UpdateDetails {
            title: Some("Renamed Mix".into()),
            description: None,
            privacy: None,
        },
    });
    assert!(wait_until(WAIT, || {
        h.api.edit_calls().len() == 1
            && disk.files().iter().all(|name| !name.starts_with("page-playlist-"))
    }));
    let (took, events) = visit(&mut h, &playlist);
    assert!(took < Duration::from_millis(50), "edited page still shows from memory: {took:?}");
    assert!(!announced_loading(&events));
    assert!(wait_until(WAIT, || h.api.auth_calls("playlist") > calls), "stale page read again");
}

#[test]
fn background_prefetch_is_bounded_deduplicated_and_stops_offline() {
    // Bounded concurrency and in-flight/queued dedup.
    let mut h = Harness::new("bounded");
    let gate = Gate::new();
    h.api.set_method_gate("album", Some(Arc::clone(&gate)));
    let albums: Vec<Route> =
        (1..=6).map(|index| Route::Album { id: format!("MPREb_demo_{index:02}") }).collect();
    for route in &albums {
        h.perform(UiAction::PrefetchRoute { route: route.clone() });
    }
    // Hovering an active or queued route again must not queue another fetch.
    h.perform(UiAction::PrefetchRoute { route: albums[0].clone() });
    h.perform(UiAction::PrefetchRoute { route: albums[4].clone() });
    assert!(gate.wait_started(WAIT));
    assert!(wait_until(WAIT, || h.api.auth_calls("album") == PREFETCH_CONCURRENCY));
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(h.api.auth_calls("album"), PREFETCH_CONCURRENCY);
    assert!(h.api.max_active("album") <= PREFETCH_CONCURRENCY);
    gate.release();
    assert!(wait_until(WAIT, || h.api.auth_calls("album") == albums.len()));
    assert!(h.api.max_active("album") <= PREFETCH_CONCURRENCY);

    // Queue is bounded: more hovered routes than workers plus queue are dropped.
    let mut h = Harness::new("bounded-queue");
    let gate = Gate::new();
    h.api.set_method_gate("playlist", Some(Arc::clone(&gate)));
    let ids = [
        "PLdemo_roadtrip",
        "PLdemo_evening",
        "PLdemo_discover",
        "PLrecap_2026",
        "PLrecap_sep_nov",
        "PLrecap_jun_aug",
        "PLdemo_community_0_0",
        "PLdemo_community_0_1",
        "PLdemo_community_0_2",
        "PLdemo_community_1_0",
        "PLdemo_community_1_1",
        "PLdemo_community_1_2",
        "PLdemo_community_2_0",
        "PLdemo_community_2_1",
        "PLdemo_community_2_2",
        "PLdemo_community_3_0",
        "PLdemo_community_3_1",
        "PLdemo_community_3_2",
        "PLdemo_community_4_0",
        "PLdemo_community_4_1",
    ];
    for id in ids {
        h.perform(UiAction::PrefetchRoute { route: Route::Playlist { id: id.into() } });
    }
    assert!(gate.wait_started(WAIT));
    assert!(wait_until(WAIT, || h.api.auth_calls("playlist") == PREFETCH_CONCURRENCY));
    gate.release();
    let bound = PREFETCH_CONCURRENCY + PREFETCH_QUEUE_LIMIT;
    assert!(wait_until(WAIT, || h.api.auth_calls("playlist") == bound));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("playlist"), bound, "queue stayed bounded");
    assert!(h.api.max_active("playlist") <= PREFETCH_CONCURRENCY);

    // Offline: one failed background load backs off instead of draining the queue.
    let mut h = Harness::new("prefetch-offline");
    h.api.fail_next_auth("playlist", 5, ApiError::Offline);
    h.perform(UiAction::PrefetchRoute { route: Route::Playlist { id: "PLdemo_roadtrip".into() } });
    assert!(wait_until(WAIT, || h.api.auth_calls("playlist") == 1));
    std::thread::sleep(Duration::from_millis(100));
    h.perform(UiAction::PrefetchRoute { route: Route::Playlist { id: "PLdemo_evening".into() } });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("playlist"), 1, "offline backoff stops more prefetches");
}

#[test]
fn sign_out_cancels_an_active_prefetch() {
    let mut h = signed_in_and_settled("prefetch-cancel");
    let gate = Gate::new();
    h.api.set_method_gate("playlist", Some(Arc::clone(&gate)));
    h.perform(UiAction::PrefetchVisible {
        routes: vec![Route::Playlist { id: "PLdemo_evening".into() }],
    });
    assert!(gate.wait_started(WAIT));
    h.perform(UiAction::SignOut);
    assert!(gate.wait_cancel_seen(WAIT), "the active prefetch was cancelled");
    assert_eq!(h.api.auth_calls("playlist"), 1);
}

#[test]
fn warm_up_queues_likely_sidebar_playlists() {
    let mut h = signed_in_and_settled("warm-detail");
    h.controller.start_warm_up(GAP);
    assert!(wait_until(WAIT, || requests(&h) == [2, 1, 1]), "{:?}", requests(&h));
    assert!(wait_until(WAIT, || h.api.auth_calls("playlist") >= 3));
    let playlist = Route::Playlist { id: "PLdemo_evening".into() };
    // Let queued prefetches finish before the click.
    assert!(wait_until(WAIT, || {
        h.api.auth_calls("playlist") >= 4 && h.controller.page_cache_stats().0 >= 3
    }));
    std::thread::sleep(Duration::from_millis(50));
    h.channel.drain();
    let calls = h.api.auth_calls("playlist");
    let (took, events) = visit(&mut h, &playlist);
    assert!(took < Duration::from_millis(50), "warmed playlist click took {took:?}");
    assert!(!announced_loading_for(&events, &playlist));
    assert!(tracks_of(&playlist, &events).unwrap_or(0) > 0);
    assert_eq!(h.api.auth_calls("playlist"), calls);
}

fn startup(events: &[UiEvent]) -> Vec<&StartupVm> {
    events
        .iter()
        .filter_map(|e| match e {
            UiEvent::Startup(vm) => Some(&**vm),
            _ => None,
        })
        .collect()
}

#[test]
fn a_stored_home_is_ready_as_soon_as_the_account_is() {
    let disk = Disk::filled("ready");
    let h = disk.run("ready-second");
    let gate = Gate::new();
    h.api.set_session_verification_gated(
        &Session::from_cookie_header(COOKIE),
        Ok(AccountState::SignedIn(account("@first"))),
        Arc::clone(&gate),
    );
    h.controller.begin_startup(Duration::from_secs(8));
    let controller = h.controller.clone();
    let restore = std::thread::spawn(move || controller.restore_stored_session());
    assert!(gate.wait_started(WAIT));
    let from = Instant::now();
    gate.release();
    let events = h.events_until(WAIT, |events| startup(events).iter().any(|vm| vm.ready));
    assert!(from.elapsed() < Duration::from_millis(500), "{:?}", from.elapsed());
    assert!(startup(&events).iter().any(|vm| vm.ready));
    restore.join().expect("restore");
}

#[test]
fn a_hung_account_check_does_not_hold_the_screen() {
    let disk = Disk::new("hung");
    let h = disk.run("hung");
    let from = Instant::now();
    h.controller.begin_startup(Duration::from_millis(300));
    let events = h.events_until(WAIT, |events| startup(events).iter().any(|vm| vm.ready));
    assert!(from.elapsed() >= Duration::from_millis(300));
    let last = startup(&events).last().copied().expect("progress").clone();
    assert_eq!(last.steps[0].state, StartupStepState::Done);
    assert_eq!(last.steps[1].state, StartupStepState::Running);
    assert!(last.fraction < 1.0);
}

#[test]
fn a_failed_home_ends_the_screen_and_every_step_is_reported() {
    let h = Harness::new("failed");
    h.api.fail_next_auth("home", 9, ApiError::Offline);
    h.controller.begin_startup(Duration::from_secs(8));
    h.controller.no_stored_session();
    h.controller.refresh_background();
    let events = h.events_until(WAIT, |events| startup(events).iter().any(|vm| vm.ready));
    let last = startup(&events).last().copied().expect("progress").clone();
    let states: Vec<_> = last.steps.iter().map(|step| step.state).collect();
    use StartupStepState::Failed;
    // The account and library steps had nothing to do: no lines for them.
    assert_eq!(states, [StartupStepState::Done, Failed]);
    assert_eq!(last.fraction, 1.0);
}

#[test]
fn a_damaged_or_foreign_copy_is_ignored() {
    let disk = TempDir::new("snapshots");
    let pages = PageSnapshots::new(disk.path());
    let page = HomePage { shelves: Vec::new(), continuation: None };
    pages.save("explore", "mine", &page).expect("saved");
    assert!(pages.load::<HomePage>("explore", "mine").is_some());
    assert!(pages.load::<HomePage>("explore", "other").is_none());
    std::fs::write(disk.path().join("page-explore.json"), b"{not json").expect("write");
    assert!(pages.load::<HomePage>("explore", "mine").is_none());
    pages.prune(Some("mine")).expect("pruned");
    assert!(!disk.path().join("page-explore.json").exists());
}

fn home_shelves(events: &[UiEvent]) -> usize {
    events
        .iter()
        .filter_map(|event| match event {
            UiEvent::PageLoaded { route: Route::Home, page: ytm_ui::LoadedPage::Home(home) } => {
                Some(home.shelves.len())
            }
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn step(views: &[&StartupVm], label: &str) -> Vec<StartupStepState> {
    views
        .iter()
        .flat_map(|view| view.steps.iter())
        .filter(|step| step.label == label)
        .map(|step| step.state)
        .collect()
}

#[test]
fn cached_home_is_ready_at_once_with_real_startup_steps_and_quiet_refresh() {
    let disk = Disk::filled("instant-home");
    let h = disk.run("instant-home-second");
    let gate = Gate::new();
    h.api.set_session_verification(
        &Session::from_cookie_header(COOKIE),
        Ok(AccountState::SignedIn(account("@first"))),
    );
    h.api.set_home_gate(Some(gate.clone()));
    h.api.set_latency(Duration::from_millis(300));
    let from = Instant::now();
    h.controller.begin_startup(Duration::from_secs(8));
    h.controller.restore_stored_session_async();
    h.controller.refresh_background();
    h.controller.start_warm_up(GAP);
    let events = h.events_until(WAIT, |events| {
        let views = startup(events);
        home_shelves(events) > 0
            && views.iter().any(|view| {
                view.ready
                    && view.steps.iter().any(|s| {
                        s.label == "Warming up other tabs" && s.state == StartupStepState::Done
                    })
            })
    });
    let took = from.elapsed();
    println!("MEASURE cached Home ready {took:?} (refresh held)");
    assert!(took < Duration::from_millis(500), "cached Home took {took:?}");
    assert!(!gate.is_open(), "cached Home waited for the network refresh");
    let views = startup(&events);
    let pages = step(&views, "Loading your saved pages");
    assert!(pages.contains(&StartupStepState::Done), "{pages:?}");
    let home = step(&views, "Loading Home");
    assert!(home.contains(&StartupStepState::Done), "{home:?}");
    let warm = step(&views, "Warming up other tabs");
    assert!(
        warm.contains(&StartupStepState::Running) || warm.contains(&StartupStepState::Done),
        "{warm:?}"
    );
    assert!(warm.contains(&StartupStepState::Done), "{warm:?}");
    assert!(views.iter().any(|view| view.ready), "{views:?}");
    gate.release();
    assert!(wait_until(WAIT, || h.api.auth_calls("home") >= 1));
}

#[test]
fn a_cold_start_asks_for_home_once_the_stored_account_check_passes() {
    let disk = Disk::filled("parallel-start");
    for entry in std::fs::read_dir(disk.dir.path()).expect("cache folder").flatten() {
        if entry.path().is_file() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let h = disk.run("parallel-start-second");
    let gate = Gate::new();
    let session = Session::from_cookie_header(COOKIE);
    h.api.set_session_verification_gated(
        &session,
        Ok(AccountState::SignedIn(account("@first"))),
        Arc::clone(&gate),
    );
    h.api.set_latency(LATENCY);
    let from = Instant::now();
    h.controller.begin_startup(Duration::from_secs(8));
    h.controller.restore_stored_session_async();
    h.controller.refresh_background();
    h.controller.start_warm_up(GAP);
    assert!(
        gate.wait_started(WAIT) || h.controller.account_checking(),
        "account check never started"
    );
    std::thread::sleep(LATENCY * 2);
    assert_eq!(h.api.auth_calls("home"), 0, "nothing is asked for nobody");
    gate.release();
    let first = h.events_until(WAIT, |events| home_shelves(events) > 0);
    let first_at = from.elapsed();
    assert!(home_shelves(&first) > 0);
    let all = h.events_until(WAIT, |events| home_shelves(events) >= 7);
    println!("MEASURE cold Home first shelves at {first_at:?}; all at {:?}", from.elapsed());
    assert!(home_shelves(&all) >= 7, "Home continuation did not load: {:?}", home_shelves(&all));
    let mut views = startup(&first);
    views.extend(startup(&all));
    let warm = step(&views, "Warming up other tabs");
    assert!(
        warm.contains(&StartupStepState::Running) || warm.contains(&StartupStepState::Done),
        "{warm:?}"
    );
    let account_steps = step(&views, "Signing you in");
    assert!(account_steps.contains(&StartupStepState::Running), "{account_steps:?}");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.api.auth_calls("home"), 2, "Home continuation fetched once");
    assert!(wait_until(WAIT, || h.controller.wait_for_confirmed_account(WAIT).is_ok()));
    assert!(wait_until(WAIT, || requests(&h)[1] >= 1), "{:?}", requests(&h));
}

#[test]
fn warm_up_prefetches_tabs_in_parallel_and_reports_progress() {
    let h = signed_in_and_settled("warm-parallel");
    h.api.set_latency(LATENCY);
    h.controller.begin_startup(Duration::from_secs(8));
    let from = Instant::now();
    h.controller.start_warm_up(GAP);
    let events = h.events_until(WAIT, |events| {
        requests(&h) == [2, 1, 1]
            && startup(events).iter().any(|view| {
                view.steps.iter().any(|step| {
                    step.label == "Warming up other tabs" && step.state == StartupStepState::Done
                })
            })
    });
    let took = from.elapsed();
    println!("MEASURE warm-up three tabs {took:?} (one request latency {LATENCY:?})");
    assert_eq!(requests(&h), [2, 1, 1], "{:?}", requests(&h));
    // Sequential loading of three tabs would take at least 3 * LATENCY.
    assert!(took < Duration::from_millis(1000), "warm-up was not parallel: {took:?}");
    let views = startup(&events);
    let warm = step(&views, "Warming up other tabs");
    assert!(warm.contains(&StartupStepState::Running), "{warm:?}");
    assert!(warm.contains(&StartupStepState::Done), "{warm:?}");
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(requests(&h), [2, 1, 1], "warm-up sent duplicate requests");
}

#[test]
fn home_continuation_is_bounded_and_reported_progressively() {
    let h = Harness::new("home-progressive");
    h.api.set_latency(LATENCY);
    h.controller.begin_startup(Duration::from_secs(8));
    h.controller.no_stored_session();
    h.controller.refresh_background();
    h.controller.start_warm_up(GAP);
    let from = Instant::now();
    let first = h.events_until(WAIT, |events| home_shelves(events) >= 4);
    let first_at = from.elapsed();
    assert!(home_shelves(&first) >= 4, "{:?}", home_shelves(&first));
    let all = h.events_until(WAIT, |events| home_shelves(events) >= 7);
    let all_at = from.elapsed();
    println!("MEASURE Home first shelves at {first_at:?}; all shelves at {all_at:?}");
    assert!(home_shelves(&all) >= 7, "all Home shelves never arrived: {:?}", home_shelves(&all));
    assert!(first_at < Duration::from_millis(800), "first Home content took {first_at:?}");
    assert!(all_at >= first_at);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(h.api.auth_calls("home"), 2, "Home continuation requested once");
}

#[test]
fn foreground_and_background_page_loads_notify_artwork_prefetch() {
    let mut h = Harness::new("artwork-hook");
    let seen = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let log = Arc::clone(&seen);
    h.controller.set_artwork_prefetch(Arc::new(move |page| {
        let kind = match page {
            ytm_ui::LoadedPage::Home(_) => "home",
            ytm_ui::LoadedPage::Explore(_) => "explore",
            ytm_ui::LoadedPage::Search(_) => "search",
            ytm_ui::LoadedPage::Artist(_) => "artist",
            ytm_ui::LoadedPage::Album(_) => "album",
            ytm_ui::LoadedPage::Playlist(_) => "playlist",
            ytm_ui::LoadedPage::Library(_) => "library",
            ytm_ui::LoadedPage::History(_) => "history",
            ytm_ui::LoadedPage::Queue(_) => "queue",
            ytm_ui::LoadedPage::Lyrics(_) => "lyrics",
        };
        log.lock().unwrap().push(kind);
    }));
    let route = Route::Playlist { id: "PLdemo_roadtrip".into() };
    let _ = visit(&mut h, &route);
    assert!(seen.lock().unwrap().contains(&"playlist"), "{:?}", seen.lock().unwrap());
    // A background prefetch that never becomes the current page still warms
    // its artwork hook.
    let album = Route::Album { id: "MPREb_demo_01".into() };
    h.controller.perform_prefetch(album);
    assert!(
        wait_until(WAIT, || seen.lock().unwrap().contains(&"album")),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn after_the_users_own_change_the_next_opening_shows_the_new_answer_at_once() {
    let mut h = Harness::new("quiet-after-write");
    sign_in(&h, COOKIE, "@first");
    visit(&mut h, &Route::Explore);
    visit(&mut h, &Route::Home);
    *h.api.explore_title.lock().unwrap() = Some("Newer".into());
    let target = LibraryTarget::Album { browse_id: "MPREb_demo_01".into() };
    h.perform(UiAction::SetLibrary { target, add: true });
    let said = |events: &[UiEvent]| events.iter().any(|e| matches!(e, UiEvent::Notice(_)));
    assert!(said(&h.events_until(WAIT, said)), "the write is done");
    h.channel.drain();
    h.perform(UiAction::Navigate(Route::Explore));
    let newest = |events: &[UiEvent]| {
        events.iter().rev().find_map(|e| explore_title(std::slice::from_ref(e)))
    };
    let events = h.events_until(WAIT, |events| newest(events).as_deref() == Some("Newer"));
    assert_eq!(newest(&events).as_deref(), Some("Newer"));
}

#[test]
fn a_start_in_the_tray_checks_once_and_the_window_opens_signed_in() {
    let disk = Disk::filled("tray");
    let mut h = disk.run("tray-second");
    answer(&h, COOKIE, "@first");
    // No window yet, so no loading screen is asked for.
    h.controller.restore_stored_session_async();
    h.controller.refresh_background();
    assert_eq!(h.controller.wait_for_confirmed_account(WAIT), Ok(()));
    let before = h.events_until(Duration::from_millis(500), |_| false);
    assert!(startup(&before).is_empty(), "no loading screen");
    assert!(before.iter().any(|e| matches!(e, UiEvent::Account(AccountState::SignedIn(_)))));
    for event in before {
        h.vm.apply_event(event);
    }
    // The window opens later.
    let (_, events) = visit(&mut h, &Route::Explore);
    assert!(!announced_loading(&events), "the page is there at once");
    assert_eq!(h.api.verification_calls().len(), 1);
}

#[test]
fn signing_out_during_the_check_takes_the_remembered_account_off_the_screen() {
    let disk = Disk::filled("sign-out-checking");
    let gate = Gate::new();
    let (mut h, _) = start(&disk, "sign-out-checking-second", |h| {
        h.api.set_session_verification_gated(
            &Session::from_cookie_header(COOKIE),
            Ok(AccountState::SignedIn(account("@first"))),
            Arc::clone(&gate),
        );
    });
    assert!(gate.wait_started(WAIT));
    h.perform(UiAction::SignOut);
    let gone = |events: &[UiEvent]| {
        events.iter().any(|e| matches!(e, UiEvent::Account(AccountState::SignedOut)))
    };
    assert!(gone(&h.events_until(WAIT, gone)));
    gate.release();
    let later = h.events_until(Duration::from_millis(300), |_| false);
    assert!(!later.iter().any(|e| matches!(e, UiEvent::Account(AccountState::SignedIn(_)))));
    assert!(wait_until(WAIT, || disk.files().is_empty()), "{:?}", disk.files());
}
