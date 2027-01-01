//! The sign-in flow against the fake view.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ytm_signin::fake::Fake;
use ytm_signin::{Accept, Answer, Bounds, Export, Flow, HostEvent, Stage, ViewEvent};

const MUSIC: &str = "https://music.youtube.com/";

struct Test {
    fake: Fake,
    flow: Flow,
    dir: PathBuf,
    accepted: Arc<AtomicU32>,
}

impl Test {
    fn new(name: &str, confirm: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("ytm-flow-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("webview")).unwrap();
        let fake = Fake::default();
        let accepted = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&accepted);
        let accept: Accept = Arc::new(move |_, _| {
            count.fetch_add(1, Ordering::SeqCst);
            if confirm { Answer::Stored } else { Answer::Refused("no".into()) }
        });
        let flow = Flow::new(Box::new(fake.clone()), accept, dir.clone());
        Self { fake, flow, dir, accepted }
    }

    fn tick(&mut self) {
        self.flow.tick(Instant::now());
    }

    fn sign_in_on_the_page(&mut self) {
        self.fake.emit(ViewEvent::Ready);
        self.fake.emit(ViewEvent::Loaded(MUSIC.into()));
        self.tick();
        self.fake.emit(ViewEvent::Exported(Some(export())));
        self.tick();
    }

    fn until(&mut self, stage: Stage) {
        let end = Instant::now() + Duration::from_secs(5);
        while *self.flow.stage() != stage {
            assert!(Instant::now() < end, "stuck in {:?}", self.flow.stage());
            self.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn profile(&self) -> PathBuf {
        self.fake.with(|state| state.profiles.last().unwrap().clone())
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn export() -> Export {
    Export { cookie_header: "SAPISID=synthetic".into(), auth_user: 0, page_id: None }
}

fn bounds(width: i32) -> Bounds {
    Bounds { x: 4, y: 80, width, height: 600 }
}

#[test]
fn window_changes_reach_the_view_and_the_host_is_the_real_one() {
    let mut t = Test::new("window", true);
    assert!(!t.flow.is_active() && t.fake.with(|s| s.profiles.is_empty()));
    t.flow.start(bounds(800));
    t.flow.start(bounds(800));
    assert_eq!(t.fake.with(|s| s.profiles.len()), 1);
    t.fake.emit(ViewEvent::Ready);
    t.tick();
    assert_eq!(t.fake.with(|s| s.focused), 1);
    t.flow.host_event(HostEvent::Layout { content: bounds(1200), scale: 1.5 });
    assert_eq!(t.fake.with(|s| s.bounds), bounds(1200));
    t.flow.host_event(HostEvent::Shown(false));
    assert!(!t.fake.with(|s| s.visible));
    t.flow.host_event(HostEvent::Shown(true));
    t.flow.host_event(HostEvent::Focus);
    assert_eq!(t.fake.with(|s| s.focused), 2);
    assert!(t.fake.with(|s| s.visible));
    t.fake.emit(ViewEvent::Navigated("https://accounts.google.co.za/x".into()));
    t.tick();
    assert_eq!(t.flow.host(), "accounts.google.co.za");
}

#[test]
fn verification_pages_are_not_cut_short() {
    let mut t = Test::new("verify", true);
    t.flow.start(bounds(800));
    t.fake.emit(ViewEvent::Ready);
    t.fake.emit(ViewEvent::Loaded("https://accounts.google.com/v3/signin/challenge".into()));
    t.tick();
    // A stray export while not on the finished page is ignored.
    t.fake.emit(ViewEvent::Exported(Some(export())));
    t.tick();
    assert_eq!(*t.flow.stage(), Stage::Browsing);
    assert_eq!(t.fake.with(|s| s.export_requests), 0);
    assert_eq!(t.accepted.load(Ordering::SeqCst), 0);
    // On the finished page but not yet signed in: asked a bounded number of times.
    t.fake.emit(ViewEvent::Loaded(MUSIC.into()));
    let start = Instant::now();
    for second in 0..100 {
        t.flow.tick(start + Duration::from_secs(second));
        t.fake.emit(ViewEvent::Exported(None));
    }
    assert_eq!(t.fake.with(|s| s.export_requests), 20);
    assert_eq!(*t.flow.stage(), Stage::Browsing);
}

#[test]
fn success_closes_the_view_waits_for_it_and_keeps_its_profile() {
    let mut t = Test::new("success", true);
    t.flow.start(bounds(800));
    let profile = t.profile();
    assert!(profile.is_dir());
    t.fake.with(|s| s.lingering = true);
    t.sign_in_on_the_page();
    t.until(Stage::Closing);
    t.tick();
    assert!(profile.is_dir(), "not deleted while the processes run");
    assert!(!t.flow.take_signed_in());
    t.fake.with(|s| s.lingering = false);
    t.until(Stage::Idle);
    assert!(profile.is_dir(), "kept, to renew with");
    assert!(!t.dir.join("webview").exists());
    assert!(t.flow.take_signed_in());
    assert_eq!(t.fake.with(|s| s.closed), 1);
    assert_eq!(t.accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn processes_that_never_end_do_not_hang_the_flow() {
    let mut t = Test::new("hang", true);
    t.flow.start(bounds(800));
    t.fake.with(|s| s.lingering = true);
    t.flow.cancel();
    let start = Instant::now();
    t.flow.tick(start);
    t.flow.tick(start + Duration::from_secs(6));
    assert_eq!(*t.flow.stage(), Stage::Idle);
}

#[test]
fn cancel_failure_and_retry_keep_the_old_profile() {
    let mut t = Test::new("retry", false);
    t.flow.start(bounds(800));
    let first = t.profile();
    t.flow.cancel();
    t.until(Stage::Idle);
    assert!(!first.exists());

    t.flow.start(bounds(800));
    assert_eq!(t.profile(), first, "the one app-private profile");
    t.fake.emit(ViewEvent::Failed);
    t.tick();
    assert_eq!(*t.flow.stage(), Stage::Failed);
    t.flow.retry();
    assert_eq!(*t.flow.stage(), Stage::Creating);

    t.sign_in_on_the_page();
    t.until(Stage::Unconfirmed);
    for _ in 0..5 {
        t.tick();
    }
    assert_eq!(t.accepted.load(Ordering::SeqCst), 1, "no loop");
    t.flow.retry();
    assert_eq!(*t.flow.stage(), Stage::Browsing);
    t.flow.cancel();
    t.until(Stage::Idle);
    assert!(!t.flow.take_signed_in());
    assert!(t.dir.join("webview").is_dir());
}

#[test]
fn a_missing_runtime_is_reported_and_quitting_keeps_the_profile() {
    let mut t = Test::new("quit", true);
    t.flow.start(bounds(800));
    t.fake.emit(ViewEvent::RuntimeMissing);
    t.tick();
    assert_eq!(*t.flow.stage(), Stage::RuntimeMissing);
    t.flow.cancel();
    t.until(Stage::Idle);

    t.flow.start(bounds(800));
    let profile = t.profile();
    t.flow.host_event(HostEvent::Close);
    assert!(profile.is_dir() && !t.flow.is_active());
}
