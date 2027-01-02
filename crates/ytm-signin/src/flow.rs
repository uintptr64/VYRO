//! The life of one sign-in, from the click to the deleted profile.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use crate::{Bounds, HostEvent, policy, profile};

/// How often the signed-in state is asked for while on music.youtube.com.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// Checks per page load; after that the page stays open until it navigates.
const CHECKS_PER_PAGE: u32 = 20;
/// Longest wait for the view's processes to end.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// The same when the app is quitting: a profile still locked is deleted at the
/// next start.
const QUIT_CLOSE_WAIT: Duration = Duration::from_millis(400);

/// The session taken from the page in one step. Secret: no `Debug`.
pub struct Export {
    /// A `Cookie:` header for music.youtube.com.
    pub cookie_header: String,
    /// `SESSION_INDEX`.
    pub auth_user: u32,
    /// `DELEGATED_SESSION_ID` (brand channel).
    pub page_id: Option<String>,
}

/// What a view reports.
pub enum ViewEvent {
    /// Created and loading the first page.
    Ready,
    /// The WebView2 Runtime is not installed.
    RuntimeMissing,
    /// The view could not be created, or its process died.
    Failed,
    /// The top-level page changed.
    Navigated(String),
    /// A page load finished.
    Loaded(String),
    /// A refused link the user clicked.
    OpenExternal(String),
    /// Answer to [`View::request_export`]; `None` while not signed in.
    Exported(Option<Export>),
}

/// How a hidden renewal ended.
pub enum Renewed {
    /// The profile is signed in; these are its cookies.
    Cookies(Box<Export>),
    /// Google wants the user: a sign-in page or a challenge.
    NeedsUser,
    /// No sign-in ever left a profile, so nothing here can renew.
    NoProfile,
    /// No view, or too slow. Says nothing about the session.
    Unavailable,
}

/// What one hidden view cost. Holds no account data.
#[derive(Debug, Clone, Copy)]
pub struct HiddenReport {
    pub outcome: &'static str,
    /// From its first tick until its processes ended (or were given up on).
    pub lifetime: Duration,
    /// Highest private bytes seen, sampled twice a second.
    pub peak_bytes: Option<u64>,
    /// False when the browser process was still alive after the wait.
    pub processes_ended: bool,
}

/// Longest life of the hidden view.
const HIDDEN_WAIT: Duration = Duration::from_secs(30);

struct Hidden {
    view: Box<dyn View>,
    done: std::sync::mpsc::Sender<Renewed>,
    url: String,
    deadline: Option<Instant>,
    checks_left: u32,
    next_check: Option<Instant>,
}

/// One embedded web view. Every call returns at once.
pub trait View {
    /// Before anything else, for a view nobody sees: never shown, muted, no
    /// media loaded.
    fn background(&mut self) {}

    /// Private memory of the view's processes, where it is cheap to read.
    fn private_bytes(&mut self) -> Option<u64> {
        None
    }
    fn set_bounds(&mut self, bounds: Bounds);
    fn set_visible(&mut self, visible: bool);
    fn focus(&mut self);
    fn navigate(&mut self, url: &str);
    fn request_export(&mut self);
    /// Events since the last call.
    fn poll(&mut self) -> Vec<ViewEvent>;
    /// Closes the view. [`View::is_gone`] then turns true when its processes end.
    fn close(&mut self);
    fn is_gone(&mut self) -> bool;
}

/// Creates a view with its own empty profile in `profile`, showing `url`.
pub trait ViewFactory {
    fn create(&self, profile: PathBuf, url: &str, bounds: Bounds) -> Box<dyn View>;
}

/// What the app made of a session. The texts are shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Confirmed and stored.
    Stored,
    /// Confirmed and in use, but only until the app closes.
    NotStored(String),
    /// Not accepted; nothing was kept.
    Refused(String),
}

/// Hands a session to the app. Called off the UI thread. The flag turns true
/// when the user cancels, and the app then gives up if it still can.
pub type Accept = Arc<dyn Fn(Export, Arc<AtomicBool>) -> Answer + Send + Sync>;

/// What the screen around the view shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// No sign-in is running.
    Idle,
    /// The view is being created.
    Creating,
    /// The user is on the page.
    Browsing,
    /// The app is confirming the account.
    Confirming,
    /// The account could not be confirmed; "Try again" or "Cancel".
    Unconfirmed,
    /// Signed in for this run only; "Try again" or "Continue".
    NotStored,
    /// The view or its runtime failed; "Try again" or "Cancel".
    Failed,
    /// The runtime is missing.
    RuntimeMissing,
    /// Closing, before the profile is deleted.
    Closing,
}

/// Runs `job` here, or on a thread of its own. What a quit cuts short is
/// removed at the next start.
fn delete(background: bool, job: impl FnOnce() + Send + 'static) {
    if !background {
        job();
    } else if std::thread::Builder::new().name("ytm-signin-clean".to_string()).spawn(job).is_err() {
        // Left for the next start.
    }
}

/// The sign-in controller. All methods are for the UI thread and never block.
pub struct Flow {
    factory: Box<dyn ViewFactory>,
    accept: Accept,
    data_dir: PathBuf,
    stage: Stage,
    view: Option<Box<dyn View>>,
    profile: Option<PathBuf>,
    url: String,
    checks_left: u32,
    next_check: Option<Instant>,
    confirming: Option<Receiver<Answer>>,
    cancelled: Arc<AtomicBool>,
    problem: String,
    stored: bool,
    close_deadline: Option<Instant>,
    signed_in: bool,
    external: Vec<String>,
    bounds: Bounds,
    visible: bool,
    start_url: String,
    background_delete: bool,
    /// The running sign-in made the profile, so giving up removes it.
    created: bool,
    hidden: Option<Hidden>,
    /// Peak of the running hidden view, and when it was last read.
    hidden_peak: Option<u64>,
    hidden_sampled: Option<Instant>,
    hidden_since: Option<Instant>,
    hidden_outcome: &'static str,
    hidden_report: Option<HiddenReport>,
    /// The hidden view that is closing: at most one view at a time.
    hidden_closing: Option<(Box<dyn View>, Option<Instant>)>,
}

impl Flow {
    pub fn new(factory: Box<dyn ViewFactory>, accept: Accept, data_dir: PathBuf) -> Self {
        Self {
            factory,
            accept,
            data_dir,
            stage: Stage::Idle,
            view: None,
            profile: None,
            url: String::new(),
            checks_left: 0,
            next_check: None,
            confirming: None,
            cancelled: Arc::default(),
            problem: String::new(),
            stored: false,
            close_deadline: None,
            signed_in: false,
            external: Vec::new(),
            bounds: Bounds::default(),
            visible: true,
            start_url: policy::SIGN_IN_URL.to_owned(),
            background_delete: false,
            created: false,
            hidden: None,
            hidden_peak: None,
            hidden_sampled: None,
            hidden_since: None,
            hidden_outcome: "",
            hidden_report: None,
            hidden_closing: None,
        }
    }

    /// Deletes profiles on a thread of their own, for a caller that draws:
    /// removing files can take long.
    pub fn delete_in_background(&mut self) {
        self.background_delete = true;
    }

    /// Replaces the first page (the local test page of debug builds).
    pub fn set_start_url(&mut self, url: String) {
        self.start_url = url;
    }

    pub fn stage(&self) -> &Stage {
        &self.stage
    }

    /// Why [`Stage::Unconfirmed`] or [`Stage::NotStored`] was reached.
    pub fn problem(&self) -> &str {
        &self.problem
    }

    pub fn is_active(&self) -> bool {
        self.stage != Stage::Idle
    }

    /// The real host of the page on screen.
    pub fn host(&self) -> String {
        policy::https_host(&self.url).unwrap_or_default()
    }

    /// Starts signing in. Does nothing while a sign-in is running.
    pub fn start(&mut self, bounds: Bounds) {
        if self.is_active() {
            return;
        }
        self.bounds = bounds;
        self.signed_in = false;
        self.stored = false;
        self.confirming = None;
        self.open();
    }

    fn open(&mut self) {
        // Leftovers of a crashed sign-in go first.
        if self.background_delete {
            let data_dir = self.data_dir.clone();
            delete(true, move || profile::remove_leftovers(&data_dir));
        } else {
            profile::remove_temporary(&self.data_dir);
        }
        self.end_hidden(Renewed::Unavailable);
        self.created = !profile::exists(&self.data_dir);
        match profile::persistent(&self.data_dir) {
            Ok(path) => {
                let mut view = self.factory.create(path.clone(), &self.start_url, self.bounds);
                view.set_visible(self.visible);
                self.view = Some(view);
                self.profile = Some(path);
                self.url = self.start_url.clone();
                self.checks_left = 0;
                self.next_check = None;
                self.stage = Stage::Creating;
            }
            Err(_) => self.stage = Stage::Failed,
        }
    }

    /// Renews the kept session: loads music.youtube.com once in a view nobody
    /// sees and reads its cookies. Answers once on `done`.
    pub fn renew_hidden(&mut self, done: std::sync::mpsc::Sender<Renewed>) {
        if !profile::exists(&self.data_dir) {
            let _ = done.send(Renewed::NoProfile);
            return;
        }
        if self.is_active() || self.hidden.is_some() || self.hidden_closing.is_some() {
            let _ = done.send(Renewed::Unavailable);
            return;
        }
        let Ok(path) = profile::persistent(&self.data_dir) else {
            let _ = done.send(Renewed::Unavailable);
            return;
        };
        let url = "https://music.youtube.com/";
        let mut view = self.factory.create(path, url, Bounds::default());
        view.background();
        view.set_visible(false);
        self.hidden = Some(Hidden {
            view,
            done,
            url: url.to_owned(),
            deadline: None,
            checks_left: 0,
            next_check: None,
        });
    }

    /// Whether [`Self::tick`] is needed for a hidden view.
    pub fn is_renewing(&self) -> bool {
        self.hidden.is_some() || self.hidden_closing.is_some()
    }

    /// What the last hidden view cost, once, after it ended.
    pub fn take_hidden_report(&mut self) -> Option<HiddenReport> {
        self.hidden_report.take()
    }

    fn sample_hidden(&mut self) {
        if let Some(hidden) = self.hidden.as_mut() {
            self.hidden_peak = self.hidden_peak.max(hidden.view.private_bytes());
        }
    }

    fn end_hidden(&mut self, answer: Renewed) {
        self.sample_hidden();
        if let Some(mut hidden) = self.hidden.take() {
            self.hidden_outcome = match &answer {
                Renewed::Cookies(_) => "renewed",
                Renewed::NeedsUser => "needs sign-in",
                Renewed::NoProfile => "no profile",
                Renewed::Unavailable => "unavailable",
            };
            hidden.view.close();
            let _ = hidden.done.send(answer);
            self.hidden_closing = Some((hidden.view, None));
        }
    }

    fn tick_hidden(&mut self, now: Instant) {
        // Closed properly, so the browser writes its cookies out; one that
        // never ends is given up on.
        let closed = self.hidden_closing.as_mut().and_then(|(view, deadline)| {
            let gone = view.is_gone();
            (gone || now >= *deadline.get_or_insert(now + CLOSE_WAIT)).then_some(gone)
        });
        if let Some(gone) = closed {
            self.hidden_report = Some(HiddenReport {
                outcome: self.hidden_outcome,
                lifetime: self
                    .hidden_since
                    .take()
                    .map_or(Duration::ZERO, |since| now.saturating_duration_since(since)),
                peak_bytes: self.hidden_peak.take(),
                processes_ended: gone,
            });
            self.hidden_closing = None;
            // A sign-out while it ran could not delete the open profile.
            let _ = profile::finish_removal(&self.data_dir);
        }
        let Some(hidden) = self.hidden.as_mut() else { return };
        let deadline = *hidden.deadline.get_or_insert(now + HIDDEN_WAIT);
        self.hidden_since.get_or_insert(now);
        if self.hidden_sampled.is_none_or(|at| now >= at + CHECK_EVERY) {
            self.hidden_sampled = Some(now);
            self.hidden_peak = self.hidden_peak.max(hidden.view.private_bytes());
        }
        let mut answer = (now >= deadline).then_some(Renewed::Unavailable);
        for event in hidden.view.poll() {
            match event {
                ViewEvent::Navigated(url) => hidden.url = url,
                ViewEvent::Loaded(url) => {
                    hidden.url = url;
                    if policy::is_music(&hidden.url) {
                        hidden.checks_left = CHECKS_PER_PAGE;
                        hidden.next_check = Some(now);
                    } else {
                        // A page that stays is a sign-in page or a challenge.
                        answer = Some(Renewed::NeedsUser);
                    }
                }
                ViewEvent::Exported(Some(export)) if policy::is_music(&hidden.url) => {
                    answer = Some(Renewed::Cookies(Box::new(export)));
                }
                ViewEvent::RuntimeMissing | ViewEvent::Failed => {
                    answer = Some(Renewed::Unavailable);
                }
                _ => {}
            }
        }
        if answer.is_none() && hidden.next_check.is_some_and(|at| now >= at) {
            if hidden.checks_left > 0 {
                hidden.view.request_export();
                hidden.checks_left -= 1;
                hidden.next_check = Some(now + CHECK_EVERY);
            } else {
                // Still signed out on the finished page.
                answer = Some(Renewed::NeedsUser);
            }
        }
        if let Some(answer) = answer {
            self.end_hidden(answer);
        }
    }

    /// Cancel, or dismissing a failure.
    pub fn cancel(&mut self) {
        if self.is_active() {
            self.cancelled.store(true, Ordering::Release);
            self.begin_close();
        }
    }

    /// Tries again after [`Stage::Unconfirmed`] or [`Stage::Failed`]. Only ever
    /// on a click, so nothing can loop.
    pub fn retry(&mut self) {
        match self.stage {
            Stage::Unconfirmed | Stage::NotStored => {
                if let Some(view) = self.view.as_mut() {
                    view.set_visible(self.visible);
                    view.navigate("https://music.youtube.com/");
                    self.stage = Stage::Browsing;
                }
            }
            Stage::Failed | Stage::RuntimeMissing if self.view.is_none() => self.open(),
            _ => {}
        }
    }

    /// Applies a change of the application window.
    pub fn host_event(&mut self, event: HostEvent) {
        match event {
            HostEvent::Layout { content, .. } => self.set_bounds(content),
            HostEvent::Shown(shown) => self.set_visible(shown),
            HostEvent::Focus => self.focus_page(),
            HostEvent::Close => self.shutdown(|| {}),
        }
    }

    fn set_bounds(&mut self, bounds: Bounds) {
        if bounds != self.bounds {
            self.bounds = bounds;
            if let Some(view) = self.view.as_mut() {
                view.set_bounds(bounds);
            }
        }
    }

    fn set_visible(&mut self, visible: bool) {
        if visible != self.visible {
            self.visible = visible;
            if let Some(view) = self.view.as_mut() {
                view.set_visible(visible);
            }
        }
    }

    fn focus_page(&mut self) {
        if let Some(view) = self.view.as_mut() {
            view.focus();
        }
    }

    /// Links to open in the default browser.
    pub fn take_external(&mut self) -> Vec<String> {
        std::mem::take(&mut self.external)
    }

    /// True once after a successful sign-in has fully ended.
    pub fn take_signed_in(&mut self) -> bool {
        self.stage == Stage::Idle && std::mem::take(&mut self.signed_in)
    }

    /// Advances the flow. Call every frame while active.
    pub fn tick(&mut self, now: Instant) {
        self.tick_hidden(now);
        let events = self.view.as_mut().map(|view| view.poll()).unwrap_or_default();
        for event in events {
            if self.stage == Stage::Closing {
                break;
            }
            self.handle(event, now);
        }
        self.tick_confirm();
        self.tick_check(now);
        self.tick_close(now);
    }

    fn handle(&mut self, event: ViewEvent, now: Instant) {
        match event {
            ViewEvent::Ready => {
                self.stage = Stage::Browsing;
                if let Some(view) = self.view.as_mut() {
                    view.set_bounds(self.bounds);
                    view.set_visible(self.visible);
                    view.focus();
                }
            }
            ViewEvent::RuntimeMissing => self.fail(Stage::RuntimeMissing),
            ViewEvent::Failed => self.fail(Stage::Failed),
            ViewEvent::Navigated(url) => {
                if !policy::is_music(&url) {
                    self.next_check = None;
                }
                self.url = url;
            }
            ViewEvent::Loaded(url) => {
                if policy::is_music(&url) && self.stage == Stage::Browsing {
                    self.checks_left = CHECKS_PER_PAGE;
                    self.next_check = Some(now);
                }
                self.url = url;
            }
            ViewEvent::OpenExternal(url) => {
                if policy::external(&url) {
                    self.external.push(url);
                }
            }
            ViewEvent::Exported(export) => {
                // Only from the finished page, and only once.
                if self.stage == Stage::Browsing
                    && policy::is_music(&self.url)
                    && let Some(export) = export
                {
                    self.confirm(export);
                }
            }
        }
    }

    fn fail(&mut self, stage: Stage) {
        if let Some(mut view) = self.view.take() {
            view.close();
        }
        self.next_check = None;
        self.stage = stage;
    }

    fn confirm(&mut self, export: Export) {
        self.next_check = None;
        self.stage = Stage::Confirming;
        if let Some(view) = self.view.as_mut() {
            view.set_visible(false);
        }
        let (sender, receiver) = channel();
        let accept = Arc::clone(&self.accept);
        self.cancelled = Arc::default();
        let cancelled = Arc::clone(&self.cancelled);
        std::thread::spawn(move || {
            let _ = sender.send(accept(export, cancelled));
        });
        self.confirming = Some(receiver);
    }

    fn tick_confirm(&mut self) {
        let Some(receiver) = &self.confirming else { return };
        let answer = match receiver.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Answer::Refused("Checking your account failed. Try again.".to_owned())
            }
            Ok(answer) => answer,
        };
        self.confirming = None;
        match answer {
            Answer::Stored => {
                // Even if Cancel came too late: the account is stored now.
                self.signed_in = true;
                self.stored = true;
                if self.is_active() && self.stage != Stage::Closing {
                    self.begin_close();
                }
            }
            Answer::NotStored(problem) => {
                self.signed_in = true;
                if self.stage == Stage::Confirming {
                    self.problem = problem;
                    self.stage = Stage::NotStored;
                }
            }
            Answer::Refused(problem) => {
                if self.stage == Stage::Confirming {
                    self.problem = problem;
                    self.stage = Stage::Unconfirmed;
                }
            }
        }
    }

    fn tick_check(&mut self, now: Instant) {
        if self.stage == Stage::Browsing
            && self.next_check.is_some_and(|at| now >= at)
            && self.checks_left > 0
            && let Some(view) = self.view.as_mut()
        {
            view.request_export();
            self.checks_left -= 1;
            self.next_check = (self.checks_left > 0).then(|| now + CHECK_EVERY);
        }
    }

    fn begin_close(&mut self) {
        self.next_check = None;
        if let Some(view) = self.view.as_mut() {
            view.close();
        }
        self.close_deadline = None;
        self.stage = Stage::Closing;
    }

    fn tick_close(&mut self, now: Instant) {
        if self.stage != Stage::Closing {
            return;
        }
        let deadline = *self.close_deadline.get_or_insert(now + CLOSE_WAIT);
        let gone = self.view.as_mut().is_none_or(|view| view.is_gone());
        if !gone && now < deadline {
            return;
        }
        self.view = None;
        self.finish();
    }

    fn finish(&mut self) {
        // The profile is kept: it can renew the session. One that a given-up
        // first sign-in made is removed, at the latest at the next start.
        if let Some(path) = self.profile.take()
            && self.created
            && !self.signed_in
        {
            delete(self.background_delete, move || {
                let _ = profile::remove_tree(&path);
            });
        }
        let _ = profile::finish_removal(&self.data_dir);
        self.stage = Stage::Idle;
        self.url.clear();
        // The first build's profile stays until a sign-in replaced it for good.
        if self.stored {
            let data_dir = self.data_dir.clone();
            delete(self.background_delete, move || {
                let _ = profile::remove_old(&data_dir);
            });
        }
    }

    /// Quitting during sign-in: closes and waits, bounded, then deletes.
    /// `pump` lets the view deliver its events while waiting.
    fn shutdown(&mut self, mut pump: impl FnMut()) {
        self.end_hidden(Renewed::Unavailable);
        if !self.is_active() {
            return;
        }
        self.cancelled.store(true, Ordering::Release);
        self.begin_close();
        let deadline = Instant::now() + QUIT_CLOSE_WAIT;
        while Instant::now() < deadline && self.view.as_mut().is_some_and(|view| !view.is_gone()) {
            pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        self.view = None;
        self.created = false;
        self.finish();
    }
}
