//! Discovery: what the Home page suggests, the queue as slides, and the queue
//! filling itself.
//!
//! One thread owns everything here, so a swipe, a track change and a sign-out
//! are handled one after another. The controller only sends it messages; the
//! candidate requests run on their own thread.

pub mod book;
pub mod fetch;
pub mod home;
pub mod limits;
mod listen;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use ytm_api::{Cancellation, HomePage, PlayStop};
use ytm_core::command::QueueAddRequest;
use ytm_core::{
    Command, EventBus, PlayerState, Queue, QueueItem, RepeatMode, Subscription, Track, VideoState,
};
use ytm_recommend::{Engine, Feedback, ListenEnd, SongRef, Source};
use ytm_ui::{HomeVm, LoadedPage};

use self::book::TrackBook;
pub(crate) use self::book::queue_item;
use self::fetch::{CandidateApi, Fetched, Plan};
use self::home::{HomeStore, Sample};
use self::limits::Limits;
pub use self::listen::Intent;
use self::listen::Session;

/// Setting: fill the queue with recommendations.
pub const AUTOPLAY_KEY: &str = "playback.autoplayRecommendations";
/// Setting: learn from what the user does.
pub const LEARN_KEY: &str = "recommendations.enabled";
/// Folder inside the user data directory, one sub folder per account.
pub const DIR: &str = "recommendations";

const FILL: usize = 20;
const TOP_UP: usize = 10;
const LOW: usize = 5;
const REFRESH_SECS: u64 = 30 * 60;
/// Waits after refreshes that failed or left the pool low, in a row.
const BACKOFF_SECS: [u64; 4] = [5 * 60, 10 * 60, 20 * 60, 30 * 60];
const POOL_LOW: usize = 20;
const SAVE_AFTER: Duration = Duration::from_secs(5);
/// How long a queue edit may take to show before the next one goes ahead.
const EDIT_WAIT: Duration = Duration::from_millis(1000);
/// How long top-up waits for its songs to show before it may add again.
const ADD_WAIT: Duration = Duration::from_secs(30);
/// Beyond this, what is kept about songs no longer queued is dropped.
const KEEP_IDS: usize = 200;
/// A Next or a pick older than this did not cause the change.
const INTENT_WAIT: Duration = Duration::from_secs(10);

/// What discovery needs from the app. Called only on the discovery thread.
pub trait Host: Send + Sync {
    /// The player as shown, including a saved queue that is not loaded yet.
    fn player(&self) -> PlayerState;
    /// Sends a queue or playback command.
    fn edit(&self, command: Command);
    /// Shows `snapshot` paused, if nothing was loaded or saved. Never starts sound.
    fn offer_paused(&self, snapshot: PlayerState) -> bool;
    /// Where this account's data lives; `None` while the account is being checked.
    fn account(&self) -> Option<String>;
    /// Whether the setting `key` is on.
    fn setting(&self, key: &str) -> bool;
    /// Sends the Home page's cards to the UI.
    fn show(&self, vm: HomeVm);
    /// Sends the songs marked "Not interested".
    fn not_interested(&self, ids: Arc<HashSet<String>>);
    /// Sends the Home shelves and cards the user hid.
    fn home_hidden(&self, _shelves: Arc<HashSet<String>>, _cards: Arc<HashSet<String>>) {}
    /// The playing song was marked "Not interested": go to the next one.
    fn skip(&self, video_id: &str);
    /// Plays these songs as the queue.
    fn play_mix(&self, songs: Vec<SongRef>);
    /// Appends these songs as recommendations and starts the first one when
    /// nothing follows the current song. Never runs while the queue is empty.
    fn play_recommended(&self, songs: Vec<SongRef>);
    /// Shows a short notice to the user.
    fn notice(&self, notice: ytm_ui::Notice);
    /// A queue entry was removed by the menu's "Not interested".
    fn not_interested_removed(
        &self,
        _video_id: &str,
        _index: usize,
        _item: QueueItem,
        _queue_index: Option<usize>,
    ) {
    }
}

/// Runs the candidate requests off the discovery thread.
pub type Spawn = Arc<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;

/// How discovery is built.
#[derive(Clone)]
pub struct Options {
    /// Folder where the account's discovery data lives.
    pub dir: PathBuf,
    /// Candidate source (the real API or a fake in tests).
    pub api: Arc<dyn CandidateApi>,
    /// Ids of songs whose playback failed.
    pub failures: Option<EventBus<String>>,
    /// Everything is stopped after a block or bot check: ask nothing.
    pub blocked: Arc<dyn Fn() -> bool + Send + Sync>,
    /// A request was answered with one: stop everything.
    pub stop: Arc<dyn Fn(PlayStop) + Send + Sync>,
    /// Seconds that only move forward, for the request limit.
    pub uptime: limits::Uptime,
    /// How candidate requests are run off the discovery thread.
    pub spawn: Spawn,
    /// Minimum pause between two candidate requests.
    pub spacing: Duration,
    /// How long the app runs before the genres ask anything, so that no start
    /// costs a request more.
    pub genre_after: u64,
    /// Seconds since 1970.
    pub clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Options {
    /// Builds default options for `dir` and `api`.
    pub fn new(dir: PathBuf, api: Arc<dyn CandidateApi>) -> Self {
        Self {
            dir,
            api,
            failures: None,
            blocked: Arc::new(|| false),
            stop: Arc::new(|_| {}),
            uptime: {
                let start = Instant::now();
                Arc::new(move || start.elapsed().as_secs())
            },
            spawn: Arc::new(|job| {
                if let Err(error) =
                    std::thread::Builder::new().name("ytm-discover-fetch".to_owned()).spawn(job)
                {
                    ytm_log::warn!("could not fetch suggestions: {error}");
                }
            }),
            spacing: Duration::from_secs(1),
            genre_after: 10 * 60,
            clock: Arc::new(|| {
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
            }),
        }
    }
}

enum Msg {
    /// The first page is up: discovery may show, fill and fetch.
    Start,
    NotInterested {
        video_id: String,
        on: bool,
        queue_index: Option<usize>,
    },
    PlayMix(String),
    /// A page the app loaded anyway.
    Page(Box<LoadedPage>),
    FocusLists(Vec<String>),
    Sampled(u64, Sample),
    Player(Box<PlayerState>),
    Home(Box<HomePage>),
    /// More of the Home page on screen: only for song details.
    HomeShown(Box<HomePage>),
    /// The user asked for another song; the id when they picked one.
    Intent(Intent, Option<String>),
    /// The player reached the end of its queue: fill it and keep playing.
    EndOfQueue,
    Failed(String),
    Rated(String, Feedback),
    /// Whether the app's own requests get through.
    Online(bool),
    /// The account may have changed, or a setting did.
    Poke,
    Fetched(u64, Fetched),
    Reset,
    QueueCleared,
    QueueEdited,
    FocusMode(bool),
    HideHomeShelf(String),
    HideHomeCard(String),
    Shutdown(Sender<()>),
}

/// A queue edit sent but not yet in the player state.
struct Pending {
    video_id: String,
    /// It should appear (undo) or be gone (disregard).
    added: bool,
    until: Instant,
}

/// The controller's side. Nothing here blocks except [`Self::shutdown`].
pub struct Handle {
    tx: Mutex<Sender<Msg>>,
    /// Songs the app queued by itself; the user's songs go before them.
    auto: Arc<Mutex<HashSet<String>>>,
    /// Shared copy of the current hidden/not-interested ids.
    hidden: Arc<Mutex<HashSet<String>>>,
    book: Arc<TrackBook>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Handle {
    /// Starts the discovery thread and returns its handle.
    pub fn spawn(options: Options, host: Arc<dyn Host>, book: Arc<TrackBook>) -> Self {
        let (mut worker, rx) = Worker::new(options, host, book);
        let handle = Self {
            tx: Mutex::new(worker.tx.clone()),
            auto: Arc::clone(&worker.auto),
            hidden: Arc::clone(&worker.hidden_out),
            book: Arc::clone(&worker.book),
        };
        if let Err(error) = std::thread::Builder::new()
            .name("ytm-discover".to_owned())
            .spawn(move || worker.run(&rx))
        {
            ytm_log::warn!("suggestions are unavailable: {error}");
        }
        handle
    }

    fn send(&self, msg: Msg) {
        let _ = lock(&self.tx).send(msg);
    }

    /// Titles of the songs discovery queues.
    pub fn book(&self) -> &TrackBook {
        &self.book
    }

    /// The first page is up: discovery may show, fill and fetch.
    pub fn start(&self) {
        self.send(Msg::Start);
    }

    /// Keeps what a loaded page tells about collections, artists and genres.
    pub fn page(&self, page: &LoadedPage) {
        self.send(Msg::Page(Box::new(page.clone())));
    }

    /// The focus playlists shown, whose plays say nothing about taste.
    pub fn focus_lists(&self, ids: Vec<String>) {
        self.send(Msg::FocusLists(ids));
    }

    /// Plays one of the Discover mixes.
    pub fn play_mix(&self, id: String) {
        self.send(Msg::PlayMix(id));
    }

    /// Reports the current player state.
    pub fn player(&self, state: &PlayerState) {
        self.send(Msg::Player(Box::new(state.clone())));
    }

    /// Reports a new Home page.
    pub fn home(&self, page: &HomePage) {
        self.send(Msg::Home(Box::new(page.clone())));
    }

    /// Keeps the details of songs further down the Home page.
    pub fn home_shown(&self, page: &HomePage) {
        self.send(Msg::HomeShown(Box::new(page.clone())));
    }

    /// Notes a change of song the user asked for, before the player acts.
    pub fn intent(&self, intent: Intent, video_id: Option<String>) {
        self.send(Msg::Intent(intent, video_id));
    }

    /// The player reached the end of its queue: fill it and keep playing.
    pub fn end_of_queue(&self) {
        self.send(Msg::EndOfQueue);
    }

    /// A like, playlist add or queue add made elsewhere in the app.
    pub fn rated(&self, video_id: &str, feedback: Feedback) {
        self.send(Msg::Rated(video_id.to_owned(), feedback));
    }

    /// Reports whether the app's requests get through.
    pub fn online(&self, online: bool) {
        self.send(Msg::Online(online));
    }

    /// Re-checks settings, account and the queue.
    pub fn poke(&self) {
        self.send(Msg::Poke);
    }

    /// Clears the learned recommendations and request limit.
    pub fn reset(&self) {
        self.send(Msg::Reset);
    }

    /// The queue was cleared: do not top it up again until the user acts or
    /// the song ends.
    pub fn queue_cleared(&self) {
        self.send(Msg::QueueCleared);
    }

    /// The user edited the queue: autoplay top-up may run again.
    pub fn queue_edited(&self) {
        self.send(Msg::QueueEdited);
    }

    /// Menu "Not interested": set or clear the local suggestion ban.
    pub fn set_not_interested(&self, video_id: String, on: bool, queue_index: Option<usize>) {
        self.send(Msg::NotInterested { video_id, on, queue_index });
    }

    /// Hide a whole Home shelf; kept across restarts until recommendations reset.
    pub fn hide_home_shelf(&self, shelf: String) {
        self.send(Msg::HideHomeShelf(shelf));
    }

    /// Hide one Home card; kept across restarts until recommendations reset.
    pub fn hide_home_card(&self, card: String) {
        self.send(Msg::HideHomeCard(card));
    }

    /// The ids currently marked not interested.
    pub fn hidden_ids(&self) -> HashSet<String> {
        lock(&self.hidden).clone()
    }

    /// Focus plays stay out of Chill's learning data.
    pub fn set_focus_mode(&self, on: bool) {
        self.send(Msg::FocusMode(on));
    }

    /// The songs autoplay added to the queue.
    pub fn auto_ids(&self) -> HashSet<String> {
        lock(&self.auto).clone()
    }

    /// Where a song added by the user belongs: before the automatic ones.
    pub fn user_insert_index(&self, state: &PlayerState) -> Option<usize> {
        let auto = lock(&self.auto);
        let queue = state.queue.as_ref()?;
        let first = first_upcoming(state);
        (first..queue.items.len()).find(|&i| auto.contains(&queue.items[i].video_id))
    }

    /// Saves and stops, waiting at most `limit`.
    pub fn shutdown(&self, limit: Duration) {
        let (tx, rx) = mpsc::channel();
        self.send(Msg::Shutdown(tx));
        let _ = rx.recv_timeout(limit);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.send(Msg::Shutdown(mpsc::channel().0));
    }
}

/// A song of which only the id is known.
fn unknown_song(video_id: &str) -> SongRef {
    SongRef {
        video_id: video_id.to_owned(),
        title: String::new(),
        artists: Vec::new(),
        album: None,
        duration_secs: None,
        artwork_url: None,
        explicit: false,
    }
}

/// Index of the first queue entry after the current one.
fn first_upcoming(state: &PlayerState) -> usize {
    match (&state.queue, &state.track) {
        (Some(queue), Some(_)) => (queue.selected_item_index + 1).min(queue.items.len()),
        _ => 0,
    }
}

fn upcoming(state: &PlayerState) -> &[QueueItem] {
    state.queue.as_ref().map_or(&[], |queue| &queue.items[first_upcoming(state)..])
}

fn queue_ids(state: &PlayerState) -> HashSet<String> {
    let mut ids: HashSet<String> = state
        .queue
        .iter()
        .flat_map(|q| q.items.iter().chain(&q.automix_items))
        .map(|item| item.video_id.clone())
        .collect();
    ids.extend(state.track.iter().map(|track| track.id.clone()));
    ids
}

fn current_id(state: &PlayerState) -> Option<&str> {
    state.track.as_ref().map(|track| track.id.as_str())
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Meta {
    auto: Vec<String>,
    last_refresh: u64,
    charts_day: u64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct HiddenHome {
    shelves: BTreeSet<String>,
    cards: BTreeSet<String>,
}

/// Hidden shelf and card keys shared with the UI.
type HiddenHomeSets = (Arc<HashSet<String>>, Arc<HashSet<String>>);

struct Worker {
    options: Options,
    host: Arc<dyn Host>,
    book: Arc<TrackBook>,
    tx: Sender<Msg>,
    auto: Arc<Mutex<HashSet<String>>>,
    account: Option<String>,
    engine: Option<Engine>,
    meta: Meta,
    /// Counts account changes and resets, to drop older answers.
    epoch: u64,
    started: bool,
    /// The empty-queue fill happened, or is no longer wanted.
    filled: bool,
    /// The user cleared the queue; automatic top-up stays off until they act
    /// or the song ends.
    cleared_queue: bool,
    /// Focus mood: plays are not learned into Chill's suggestions.
    focus: bool,
    /// Song playing when Focus was left; not learned as a Chill listen.
    ignore_current: Option<String>,
    /// Shared copy of `hidden` for the controller.
    hidden_out: Arc<Mutex<HashSet<String>>>,
    /// Songs top-up sent that the queue does not show yet, and since when.
    sent: HashSet<String>,
    /// Videos the player reported as podcast episodes.
    episodes: HashSet<String>,
    sent_at: Instant,
    pending: Option<Pending>,
    /// Marks made while a queue edit is pending, in order.
    backlog: VecDeque<(String, bool, Option<usize>)>,
    fetching: Option<Cancellation>,
    /// The hourly limit, shared with the fetch thread.
    limits: Arc<Limits>,
    offline: bool,
    /// Refreshes in a row that failed or left the pool low.
    streak: u32,
    pool_low: bool,
    /// Never suggested: the engine's never-return list and, for this session
    /// only, what was marked with learning off.
    hidden: Arc<HashSet<String>>,
    unrecorded: HashSet<String>,
    /// The last player state without its progress, to tell a tick from a change.
    last_seen: Option<PlayerState>,
    /// Details of the songs on the Home page.
    home: HashMap<String, SongRef>,
    home_songs: Vec<String>,
    /// What the curated cards are made of.
    cards: HomeStore,
    /// The Home page answered, or cannot.
    home_seen: bool,
    sampling: Option<Cancellation>,
    /// Album and playlist the song being listened to was played from.
    listen_from: (Option<(String, String)>, Option<String>),
    listen: Option<Session>,
    intent: Option<(Intent, Instant)>,
    /// The song the user just picked.
    picked: Option<String>,
    _failures: Option<Subscription<String>>,
    save_due: Option<Instant>,
    /// The engine has something new to write.
    changed: bool,
    /// Home shelves and cards hidden by the user.
    hidden_home: HiddenHome,
    /// Hidden Home choices are not written yet.
    hidden_home_dirty: bool,
    /// Last hidden Home sets sent to the UI.
    shown_home_hidden: Option<HiddenHomeSets>,
    shown: Option<HomeVm>,
    shown_hidden: Arc<HashSet<String>>,
    /// What the engine was told, in order.
    #[cfg(test)]
    told: Vec<(String, Feedback)>,
}

impl Worker {
    fn new(options: Options, host: Arc<dyn Host>, book: Arc<TrackBook>) -> (Self, Receiver<Msg>) {
        let (tx, rx) = mpsc::channel();
        let failures = options.failures.as_ref().map(|bus| {
            let tx = Mutex::new(tx.clone());
            bus.subscribe(move |video_id: &String| {
                let _ = lock(&tx).send(Msg::Failed(video_id.clone()));
            })
        });
        let limits = Arc::new(Limits::open(&options.dir, Arc::clone(&options.uptime)));
        let worker = Self {
            limits,
            options,
            host,
            book,
            tx,
            auto: Arc::default(),
            account: None,
            engine: None,
            meta: Meta::default(),
            epoch: 0,
            started: false,
            filled: false,
            cleared_queue: false,
            focus: false,
            ignore_current: None,
            hidden_out: Arc::default(),
            sent: HashSet::new(),
            episodes: HashSet::new(),
            sent_at: Instant::now(),
            pending: None,
            backlog: VecDeque::new(),
            fetching: None,
            offline: false,
            streak: 0,
            pool_low: false,
            hidden: Arc::default(),
            unrecorded: HashSet::new(),
            home: HashMap::new(),
            last_seen: None,
            home_songs: Vec::new(),
            cards: HomeStore::default(),
            home_seen: false,
            sampling: None,
            listen_from: (None, None),
            listen: None,
            intent: None,
            picked: None,
            _failures: failures,
            save_due: None,
            changed: false,
            hidden_home: HiddenHome::default(),
            hidden_home_dirty: false,
            shown_home_hidden: None,
            shown: None,
            shown_hidden: Arc::default(),
            #[cfg(test)]
            told: Vec::new(),
        };
        (worker, rx)
    }

    fn run(&mut self, rx: &Receiver<Msg>) {
        loop {
            // No timer at all while there is nothing to wait for.
            let due = [self.save_due, self.pending.as_ref().map(|p| p.until)];
            let msg = match due.into_iter().flatten().min() {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
            };
            match msg {
                Ok(Msg::Shutdown(ack)) => {
                    self.close();
                    let _ = ack.send(());
                    return;
                }
                Ok(msg) => {
                    let quiet = self.handle(msg);
                    self.tick(quiet);
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick(false);
        }
    }

    fn close(&mut self) {
        // The engine ends a preview when it shuts down; stopping it here would
        // let the song sound again while quitting.
        for cancel in [self.fetching.take(), self.sampling.take()].into_iter().flatten() {
            cancel.cancel();
        }
        self.cut_listening();
        self.save();
        self.limits.save();
    }

    /// Timers, then whatever became due.
    /// A `quiet` tick followed a progress report: nothing on screen changed.
    fn tick(&mut self, quiet: bool) {
        if self.save_due.is_some_and(|due| due <= Instant::now()) {
            self.save();
        }
        self.resolve_edits();
        if self.started {
            if !quiet {
                self.fill();
            }
            self.fetch();
            self.sample();
            if !quiet {
                self.publish();
            }
        }
    }

    /// Returns whether only the playback position moved.
    fn handle(&mut self, msg: Msg) -> bool {
        let account = self.account.clone();
        self.sync_account();
        let mut quiet = false;
        // A stop ends the listen at once, whatever the player does next.
        if self.listen.is_some() && (self.options.blocked)() {
            self.cut_listening();
        }
        match msg {
            Msg::Start => self.started = true,
            Msg::NotInterested { video_id, on, queue_index } => {
                self.mark(video_id, on, queue_index);
            }
            Msg::PlayMix(id) => self.play_mix(&id),
            Msg::Page(page) => {
                self.cards.saw(&page);
                self.dirty();
            }
            Msg::FocusLists(ids) => {
                self.cards.saw_focus(&ids);
                self.dirty();
            }
            Msg::Sampled(epoch, sample) => self.sampled(epoch, sample),
            Msg::Player(state) => {
                quiet = self.account == account && self.only_progress(&state);
                self.observe_player(&state);
            }
            Msg::Home(page) => {
                self.home_seen = true;
                self.observe_home(&page);
                self.cards.saw(&LoadedPage::Home(*page));
                self.dirty();
            }
            Msg::HomeShown(page) => self.keep_home(&page),
            Msg::Intent(intent, video_id) => {
                self.cleared_queue = false;
                self.intent = Some((intent, Instant::now()));
                self.picked = video_id;
            }
            Msg::EndOfQueue => {
                self.end_of_queue();
            }
            Msg::Failed(video_id) => {
                if let Some(listen) = self.listen.as_mut().filter(|l| l.video_id == video_id) {
                    listen.failed = true;
                }
            }
            Msg::Rated(video_id, feedback) => self.rate(&video_id, feedback),
            Msg::Online(online) => self.set_online(online),
            Msg::QueueCleared => {
                self.cleared_queue = true;
                self.sent.clear();
                self.filled = true;
            }
            Msg::QueueEdited => self.cleared_queue = false,
            Msg::FocusMode(on) => {
                if on != self.focus {
                    if on {
                        self.focus = true;
                        // A Chill listen in progress is dropped; Focus plays are not learned.
                        self.listen = None;
                        self.intent = None;
                    } else {
                        self.focus = false;
                        // The Focus song still playing must not become a Chill listen.
                        self.ignore_current =
                            self.host.player().track.as_ref().map(|track| track.id.clone());
                    }
                }
            }
            Msg::Poke | Msg::Shutdown(_) => {}
            Msg::HideHomeShelf(shelf) => {
                let shelf = shelf.trim().to_lowercase();
                if !shelf.is_empty() && self.hidden_home.shelves.insert(shelf) {
                    self.hidden_home_dirty = true;
                    self.dirty();
                }
            }
            Msg::HideHomeCard(card) => {
                let card = card.trim().to_owned();
                if !card.is_empty() && self.hidden_home.cards.insert(card) {
                    self.hidden_home_dirty = true;
                    self.dirty();
                }
            }
            Msg::Fetched(epoch, found) => self.fetched(epoch, found),
            Msg::Reset => self.reset(),
        }
        quiet
    }

    /// Whether `state` differs from the last one in its position alone. Compares
    /// in place; the state is only copied when something else changed.
    fn only_progress(&mut self, state: &PlayerState) -> bool {
        let same = self.last_seen.as_ref().is_some_and(|last| {
            last.track_state == state.track_state
                && last.ad_playing == state.ad_playing
                && last.track == state.track
                && last.queue == state.queue
        });
        if !same {
            self.last_seen = Some(state.clone());
        }
        same && self.pending.is_none()
    }

    fn now(&self) -> u64 {
        (self.options.clock)()
    }

    fn account_dir(&self, account: &str) -> PathBuf {
        self.options.dir.join(account)
    }

    fn sync_account(&mut self) {
        // `None` while the account is being checked: keep what is open.
        let Some(account) = self.host.account() else { return };
        let account = Some(account);
        if account == self.account {
            return;
        }
        self.cut_listening();
        self.save();
        self.forget_session();
        self.account = account;
        self.engine = None;
        self.meta = Meta::default();
        if let Some(account) = self.account.clone() {
            let dir = self.account_dir(&account);
            self.engine = Some(Engine::open(&dir, self.now()));
            if let Some(meta) = std::fs::read(dir.join("app.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Meta>(&bytes).ok())
            {
                lock(&self.auto).extend(meta.auto.iter().cloned());
                self.meta = meta;
            }
            self.cards = std::fs::read(dir.join("home.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            self.hidden_home = std::fs::read(dir.join("hidden.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<HiddenHome>(&bytes).ok())
                .unwrap_or_default();
            self.hidden_home_dirty = false;
            if let Some(engine) = self.engine.as_ref() {
                self.cards.adopt(&engine.seeds(20));
            }
            self.refresh_hidden();
            self.rank();
        }
    }

    /// Everything that belongs to one account or one set of learning data.
    fn forget_session(&mut self) {
        self.epoch += 1;
        for cancel in [self.fetching.take(), self.sampling.take()].into_iter().flatten() {
            cancel.cancel();
        }
        lock(&self.auto).clear();
        self.hidden = Arc::default();
        self.unrecorded.clear();
        self.home_songs.clear();
        self.cards = HomeStore::default();
        self.hidden_home = HiddenHome::default();
        self.hidden_home_dirty = false;
        self.listen = None;
        self.intent = None;
        self.picked = None;
        self.last_seen = None;
        self.sent.clear();
        self.pending = None;
        self.backlog.clear();
        self.pool_low = false;
    }

    fn set_online(&mut self, online: bool) {
        if online && self.offline {
            // Back: ask again without waiting out the back-off.
            self.meta.last_refresh = 0;
            self.streak = 0;
        }
        self.offline = !online;
        // No page is coming: show what there is.
        self.home_seen |= !online;
    }

    /// Deletes this account's learning data, also a damaged copy set aside.
    /// A stop stays: only its own reset lifts that.
    fn reset(&mut self) {
        let Some(account) = self.account.clone() else { return };
        self.forget_session();
        self.engine = None;
        self.changed = false;
        self.save_due = None;
        self.meta = Meta::default();
        let dir = self.account_dir(&account);
        let removed = std::fs::remove_dir_all(&dir);
        self.engine = Some(Engine::open(&dir, self.now()));
        // Still banned where the data could not be deleted.
        self.refresh_hidden();
        match removed {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                ytm_log::warn!("could not delete the recommendations: {error}");
                self.host.notice(ytm_ui::Notice::Failed(
                    "Couldn't delete all recommendation data".into(),
                ));
            }
            _ => self.host.notice(ytm_ui::Notice::RecommendationsReset),
        }
    }

    fn save(&mut self) {
        self.save_due = None;
        let Some(account) = self.account.clone() else { return };
        let dir = self.account_dir(&account);
        if self.hidden_home_dirty {
            let written = std::fs::create_dir_all(&dir).map_err(|e| e.to_string()).and_then(|()| {
                let bytes = serde_json::to_vec(&self.hidden_home).map_err(|e| e.to_string())?;
                ytm_store::atomic::write_atomic(&dir.join("hidden.json"), &bytes)
                    .map_err(|e| e.to_string())
            });
            match written {
                Ok(()) => self.hidden_home_dirty = false,
                Err(error) => ytm_log::warn!("could not save the hidden Home choices: {error}"),
            }
        }
        let Some(engine) = self.engine.as_mut() else { return };
        if self.changed {
            match std::fs::create_dir_all(&dir).and_then(|()| engine.save()) {
                Ok(()) => self.changed = false,
                Err(error) => ytm_log::warn!("could not save the recommendations: {error}"),
            }
        }
        // With learning off nothing new is written.
        if !self.host.setting(LEARN_KEY) {
            return;
        }
        if self.cards.dirty {
            let written = std::fs::create_dir_all(&dir).map_err(|e| e.to_string()).and_then(|()| {
                let bytes = serde_json::to_vec(&self.cards).map_err(|e| e.to_string())?;
                ytm_store::atomic::write_atomic(&dir.join("home.json"), &bytes)
                    .map_err(|e| e.to_string())
            });
            match written {
                Ok(()) => self.cards.dirty = false,
                Err(error) => ytm_log::warn!("could not save the Home cards: {error}"),
            }
        }
        self.meta.auto = lock(&self.auto).iter().cloned().collect();
        let written = std::fs::create_dir_all(&dir).map_err(|e| e.to_string()).and_then(|()| {
            let bytes = serde_json::to_vec(&self.meta).map_err(|e| e.to_string())?;
            ytm_store::atomic::write_atomic(&dir.join("app.json"), &bytes)
                .map_err(|e| e.to_string())
        });
        if let Err(error) = written {
            ytm_log::warn!("could not save the recommendations: {error}");
        }
    }

    fn refresh_hidden(&mut self) {
        let mut hidden = self.unrecorded.clone();
        if let Some(engine) = &self.engine {
            hidden.extend(engine.banned().map(str::to_owned));
        }
        *lock(&self.hidden_out) = hidden.clone();
        self.hidden = Arc::new(hidden);
    }

    fn dirty(&mut self) {
        self.save_due.get_or_insert_with(|| Instant::now() + SAVE_AFTER);
    }

    /// Automatic recommendation filling is on only with both switches on.
    fn autoplay_enabled(&self) -> bool {
        self.host.setting(AUTOPLAY_KEY) && self.host.setting(LEARN_KEY)
    }

    /// Everything known about a song, from what was fetched or is queued.
    fn song(&self, video_id: &str, state: &PlayerState) -> Option<SongRef> {
        if let Some(song) = self.book.get(video_id).or_else(|| self.home.get(video_id).cloned()) {
            return Some(song);
        }
        let from_queue = state
            .queue
            .iter()
            .flat_map(|q| q.items.iter().chain(&q.automix_items))
            .find(|item| item.video_id == video_id && !item.title.is_empty())
            .map(|item| SongRef {
                video_id: video_id.to_owned(),
                title: item.title.clone(),
                artists: vec![(None, item.author.clone())],
                album: None,
                duration_secs: (item.duration > 0).then_some(item.duration),
                artwork_url: item.thumbnails.last().map(|t| t.url.clone()),
                explicit: false,
            });
        from_queue.or_else(|| {
            let track = state.track.as_ref().filter(|t| t.id == video_id && !t.title.is_empty())?;
            Some(song_of_track(track))
        })
    }

    /// Feeds the engine, when learning is on. Returns whether it did.
    fn learn(&mut self, song: &SongRef, feedback: Feedback) -> bool {
        if self.episodes.contains(&song.video_id) || !self.host.setting(LEARN_KEY) {
            return false;
        }
        let now = self.now();
        let Some(engine) = self.engine.as_mut() else { return false };
        #[cfg(test)]
        self.told.push((song.video_id.clone(), feedback.clone()));
        engine.feedback(song, feedback, now);
        self.changed = true;
        self.dirty();
        true
    }

    fn rate(&mut self, video_id: &str, feedback: Feedback) {
        let state = self.host.player();
        if let Some(song) = self.song(video_id, &state) {
            self.learn(&song, feedback);
        }
    }

    fn keep_home(&mut self, page: &HomePage) {
        for item in page.shelves.iter().flat_map(|shelf| &shelf.items) {
            if let Some(song) = fetch::from_item(item) {
                self.home.insert(song.video_id.clone(), song);
            }
        }
    }

    fn observe_home(&mut self, page: &HomePage) {
        self.keep_home(page);
        let mut found = Vec::new();
        for shelf in &page.shelves {
            for song in shelf.items.iter().filter_map(fetch::from_item) {
                found.push((song, Source::Home { shelf: shelf.title.clone() }));
            }
        }
        self.home_songs = found.iter().take(20).map(|f| f.0.video_id.clone()).collect();
        self.observe(found);
    }

    fn observe(&mut self, mut found: Vec<(SongRef, Source)>) {
        found.retain(|(song, _)| !self.episodes.contains(&song.video_id));
        let now = self.now();
        let learning = self.host.setting(LEARN_KEY);
        let Some(engine) = self.engine.as_mut() else { return };
        if found.is_empty() || !learning {
            return;
        }
        engine.observe_candidates(found, now);
        self.changed = true;
        self.dirty();
        self.rank();
    }

    /// Updates what depends on the engine's ranking: today's mixes.
    fn rank(&mut self) {
        let now = self.now();
        let Some(engine) = self.engine.as_mut() else { return };
        let ranked = engine.recommend(200, &self.hidden, now);
        self.pool_low = ranked.len() < POOL_LOW;
        if self.cards.mixes_due(now) {
            for r in &ranked {
                self.book.remember(&r.song);
            }
            self.cards.make_mixes(&ranked, now);
        }
    }

    /// Takes `n` recommendations that are not queued, marked as automatic.
    fn pick(&mut self, n: usize, state: &PlayerState) -> Vec<SongRef> {
        let now = self.now();
        let mut exclude = queue_ids(state);
        exclude.extend(self.sent.iter().cloned());
        exclude.extend(self.hidden.iter().cloned());
        let Some(engine) = self.engine.as_mut() else { return Vec::new() };
        let picked = engine.recommend(n, &exclude, now);
        picked
            .into_iter()
            .map(|r| {
                self.book.remember(&r.song);
                r.song
            })
            .collect()
    }

    /// An empty queue at start gets recommendations, selected and paused.
    fn fill(&mut self) {
        if self.filled || self.engine.is_none() || !self.autoplay_enabled() {
            return;
        }
        let state = self.host.player();
        if state.track.is_some() || state.queue.as_ref().is_some_and(|q| !q.is_empty()) {
            self.filled = true;
            return;
        }
        let picked = self.pick(FILL, &state);
        let Some(first) = picked.first() else { return };
        self.filled = true;
        let items: Vec<QueueItem> = picked.iter().map(queue_item).collect();
        let track = track_of_song(first);
        let snapshot = PlayerState {
            track_state: VideoState::Paused,
            volume: state.volume,
            muted: state.muted,
            track: Some(track),
            queue: Some(Queue { items, ..Queue::default() }),
            ..PlayerState::default()
        };
        if self.host.offer_paused(snapshot) {
            lock(&self.auto).extend(picked.into_iter().map(|song| song.video_id));
            self.dirty();
        }
    }

    /// Notes the episodes the player reports, so nothing is learned from them.
    fn note_episodes(&mut self, state: &PlayerState) {
        let queued = state.queue.iter().flat_map(|q| q.items.iter().chain(&q.automix_items));
        let found = queued
            .filter(|item| item.podcast.is_some())
            .map(|item| &item.video_id)
            .chain(state.track.iter().filter(|t| t.podcast.is_some()).map(|t| &t.id));
        for id in found {
            if !self.episodes.contains(id) {
                self.episodes.insert(id.clone());
            }
        }
    }

    fn observe_player(&mut self, state: &PlayerState) {
        self.note_episodes(state);
        // A new song that plays shows the network is back.
        if state.track_state == VideoState::Playing
            && current_id(state) != self.listen.as_ref().map(|l| l.video_id.as_str())
            && self.offline
        {
            self.set_online(true);
        }
        if self.focus {
            self.listen = None;
            self.forget_old(state);
            if state.track.is_some() {
                self.filled = true;
            }
            return;
        }
        self.count_listening(state);
        self.forget_old(state);
        if state.track.is_some() {
            self.filled = true;
        }
        self.top_up(state);
    }

    /// Notes which sent songs arrived, and keeps the id lists short.
    fn forget_old(&mut self, state: &PlayerState) {
        let long = lock(&self.auto).len() > KEEP_IDS;
        if (self.sent.is_empty() && !long) || state.queue.as_ref().is_none_or(Queue::is_empty) {
            return;
        }
        let queued = queue_ids(state);
        self.sent.retain(|id| !queued.contains(id));
        let keep = |id: &String| queued.contains(id) || self.sent.contains(id);
        let mut auto = lock(&self.auto);
        if auto.len() > KEEP_IDS {
            auto.retain(keep);
        }
    }

    /// Fewer than five songs left while playing: add ten.
    fn top_up(&mut self, state: &PlayerState) {
        if self.cleared_queue {
            return;
        }
        let Some(queue) = state.queue.as_ref().filter(|_| state.track.is_some()) else { return };
        if upcoming(state).len() >= LOW {
            return;
        }
        // Songs still on their way, also across a track change.
        if !self.sent.is_empty() {
            if self.sent_at.elapsed() < ADD_WAIT {
                return;
            }
            self.sent.clear();
        }
        let radio = queue.is_infinite || queue.is_generating || !queue.automix_items.is_empty();
        if !self.started
            || radio
            || state.track_state != VideoState::Playing
            || !matches!(queue.repeat_mode, RepeatMode::None | RepeatMode::Unknown)
            || !self.autoplay_enabled()
        {
            return;
        }
        let picked = self.pick(TOP_UP, state);
        if picked.is_empty() {
            return;
        }
        self.sent_at = Instant::now();
        for song in picked {
            self.sent.insert(song.video_id.clone());
            lock(&self.auto).insert(song.video_id.clone());
            self.host.edit(Command::QueueAdd(QueueAddRequest {
                video_id: song.video_id,
                playlist_id: None,
                index: None,
            }));
        }
        self.dirty();
    }

    /// The queue reached its end (last song ended or Next with nothing after
    /// it): add recommendations and start the first one. Nothing happens
    /// with recommendations or autoplay switched off.
    fn end_of_queue(&mut self) {
        if !self.started
            || self.focus
            || self.offline
            || (self.options.blocked)()
            || !self.autoplay_enabled()
        {
            return;
        }
        let state = self.host.player();
        let Some(queue) = state.queue.as_ref() else { return };
        if state.track.is_none() {
            return;
        }
        if !upcoming(&state).is_empty() {
            return;
        }
        // Songs still on their way must not be sent again.
        if !self.sent.is_empty() {
            if self.sent_at.elapsed() < ADD_WAIT {
                return;
            }
            self.sent.clear();
        }
        let radio = queue.is_infinite || queue.is_generating || !queue.automix_items.is_empty();
        if radio || !matches!(queue.repeat_mode, RepeatMode::None | RepeatMode::Unknown) {
            return;
        }
        // A song that was playing and ended, or a manual Next at the end, is
        // paused by the engine; anything still playing has songs to come.
        if state.track_state == VideoState::Playing || state.track_state == VideoState::Buffering {
            return;
        }
        let picked = self.pick(TOP_UP, &state);
        if picked.is_empty() {
            return;
        }
        // Playback goes on from here, so the queue is topped up again too.
        self.cleared_queue = false;
        self.sent_at = Instant::now();
        for song in &picked {
            self.sent.insert(song.video_id.clone());
            lock(&self.auto).insert(song.video_id.clone());
        }
        self.host.play_recommended(picked);
        self.dirty();
    }

    /// Follows the song playing, and reports each listen once it is over.
    fn count_listening(&mut self, state: &PlayerState) {
        if (self.options.blocked)() {
            self.cut_listening();
            return;
        }
        let id = current_id(state);
        if let Some(ignore) = self.ignore_current.clone() {
            if id == Some(ignore.as_str()) {
                self.listen = None;
                return;
            }
            self.ignore_current = None;
        }
        let intent = self.intent.filter(|i| i.1.elapsed() < INTENT_WAIT).map(|i| i.0);
        let same = self.listen.as_ref().is_some_and(|l| Some(l.video_id.as_str()) == id);
        // Next onto the same song (queued twice) is a new listen; Previous
        // only starts this one over.
        let again = same
            && self.listen.as_ref().is_some_and(|l| l.back_at_start(state))
            && intent.is_some();
        if again && intent != Some(Intent::Next) {
            self.intent = None;
        }
        if !same || (again && intent == Some(Intent::Next)) {
            if let Some(done) = self.listen.take() {
                let end = done.changed_end(intent);
                self.report(done, end);
                self.intent = None;
            }
            self.listen = id.map(|id| {
                let chosen = self.picked.as_deref() == Some(id);
                if chosen {
                    self.picked = None;
                }
                Session::new(id, chosen)
            });
        }
        if let Some(track) = state.track.as_ref().filter(|t| Some(t.id.as_str()) == id) {
            let album = track.album.as_ref().map(|a| (a.id.clone(), a.text.clone()));
            let from = (album, state.playlist_id.clone());
            if !same {
                self.listen_from = from;
            }
        }
        let song = match &self.listen {
            Some(listen) if listen.song.is_none() => self.song(&listen.video_id, state),
            _ => None,
        };
        if let Some(listen) = self.listen.as_mut() {
            listen.song = listen.song.take().or(song);
            listen.observe(state);
        }
    }

    /// Exit, another account or the stop: the listen ends here.
    fn cut_listening(&mut self) {
        if let Some(done) = self.listen.take() {
            let end = done.cut_end();
            self.report(done, end);
        }
    }

    fn report(&mut self, done: Session, end: ListenEnd) {
        if let Some(feedback) = done.feedback(end)
            && let Some(song) = &done.song
        {
            let heard = matches!(feedback, Feedback::Listened { heard_secs, .. } if f64::from(heard_secs) >= 30.0);
            if self.learn(song, feedback) && heard {
                let now = self.now();
                let album = self.listen_from.0.as_ref().map(|(i, t)| (i.as_str(), t.as_str()));
                self.cards.heard(song, album, self.listen_from.1.as_deref(), now);
            }
        }
    }

    fn mark(&mut self, video_id: String, on: bool, queue_index: Option<usize>) {
        // Indices come from the queue, so an edit on its way must show first.
        if self.pending.is_some() {
            self.backlog.push_back((video_id, on, queue_index));
            return;
        }
        self.set_not_interested(video_id, on, queue_index);
    }

    /// Goes on with waiting marks once the pending edit shows, or gave up.
    fn resolve_edits(&mut self) {
        if let Some(pending) = &self.pending {
            let state = self.host.player();
            let shown = upcoming(&state).iter().any(|i| i.video_id == pending.video_id);
            if shown != pending.added && Instant::now() < pending.until {
                return;
            }
            self.pending = None;
        }
        while self.pending.is_none() {
            let Some((video_id, on, queue_index)) = self.backlog.pop_front() else { return };
            self.set_not_interested(video_id, on, queue_index);
        }
    }

    /// Menu "Not interested", set or cleared. Set on the song that is playing,
    /// the next one starts at once; clearing it does not jump back.
    fn set_not_interested(&mut self, video_id: String, on: bool, queue_index: Option<usize>) {
        let state = self.host.player();
        if on == self.hidden.contains(&video_id) {
            return;
        }
        let song = self.song(&video_id, &state).unwrap_or_else(|| unknown_song(&video_id));
        if !on {
            self.lift_ban(&song);
            return;
        }
        if !self.learn(&song, Feedback::NotInterested { on: true }) {
            self.unrecorded.insert(video_id.clone());
        }
        lock(&self.auto).remove(&video_id);
        self.refresh_hidden();
        if current_id(&state) == Some(&video_id)
            && matches!(state.track_state, VideoState::Playing | VideoState::Buffering)
        {
            // The mark is the verdict: the cut-short listen adds none.
            if let Some(listen) = self.listen.as_mut() {
                listen.silent = true;
            }
            self.host.skip(&video_id);
            return;
        }
        let Some(ui_index) = queue_index else { return };
        let first = first_upcoming(&state);
        let items = state.queue.as_ref().map(|queue| &queue.items[..]).unwrap_or(&[]);
        let selected = state.queue.as_ref().map(|queue| queue.selected_item_index).unwrap_or(0);
        let candidate = selected.saturating_add(1).saturating_add(ui_index);
        let index = if items.get(candidate).is_some_and(|item| item.video_id == video_id) {
            Some(candidate)
        } else {
            upcoming(&state)
                .iter()
                .position(|item| item.video_id == video_id)
                .map(|offset| first + offset)
        };
        if let Some(index) = index
            && let Some(item) = items.get(index).cloned()
        {
            self.host.edit(Command::QueueRemove(index));
            self.expect(&video_id, false);
            self.host.not_interested_removed(&video_id, index, item, Some(ui_index));
        }
    }

    /// Takes a rejection back, however it was made.
    fn lift_ban(&mut self, song: &SongRef) {
        self.unrecorded.remove(&song.video_id);
        let now = self.now();
        if let Some(engine) = self.engine.as_mut() {
            engine.retract(&song.video_id);
            // An older decision, or one already folded away, can still ban it.
            if engine.banned().any(|id| id == song.video_id) {
                engine.feedback(song, Feedback::NotInterested { on: false }, now);
            }
            self.changed = true;
            self.dirty();
        }
        self.refresh_hidden();
    }

    fn expect(&mut self, video_id: &str, added: bool) {
        self.pending = Some(Pending {
            video_id: video_id.to_owned(),
            added,
            until: Instant::now() + EDIT_WAIT,
        });
    }

    fn play_mix(&mut self, id: &str) {
        let songs = self.cards.mix(id, &self.hidden);
        if songs.is_empty() {
            self.host.notice(ytm_ui::Notice::Failed("That mix is empty now.".into()));
            return;
        }
        for song in &songs {
            self.book.remember(song);
        }
        self.cleared_queue = false;
        self.intent = Some((Intent::Other, Instant::now()));
        self.picked = songs.first().map(|song| song.video_id.clone());
        lock(&self.auto).extend(songs.iter().map(|song| song.video_id.clone()));
        self.dirty();
        self.host.play_mix(songs);
    }

    /// Asks about one genre, rarely: see [`home::GENRE_WEEKLY`].
    fn sample(&mut self) {
        if self.sampling.is_some()
            || self.fetching.is_some()
            || self.offline
            || self.engine.is_none()
            || (self.options.uptime)() < self.options.genre_after
            || (self.options.blocked)()
            || !self.host.setting(LEARN_KEY)
            || !self.limits.has_room()
        {
            return;
        }
        let now = self.now();
        let Some(ask) = self.cards.genre_ask(now) else { return };
        self.cards.genre_started(now);
        // Counted here, before anything is asked: never more than the week allows.
        let allowed: Vec<bool> =
            (0..home::GENRE_RUN).map(|_| self.cards.genre_spent(1, now)).collect();
        self.dirty();
        let cancel = Cancellation::single_attempt();
        self.sampling = Some(cancel.clone());
        let api = Arc::clone(&self.options.api);
        let blocked = Arc::clone(&self.options.blocked);
        let limits = Arc::clone(&self.limits);
        let stop = Arc::clone(&self.options.stop);
        let tx = self.tx.clone();
        let epoch = self.epoch;
        let spacing = self.options.spacing;
        (self.options.spawn)(Box::new(move || {
            let budget = allowed.iter().filter(|a| **a).count() as u32;
            let (sample, block) = fetch::sample(&*api, &ask, spacing, &cancel, budget, &|cost| {
                !blocked() && limits.take(cost)
            });
            if let Some(kind) = block {
                stop(kind);
            }
            let _ = tx.send(Msg::Sampled(epoch, sample));
        }));
    }

    fn sampled(&mut self, epoch: u64, sample: Sample) {
        if epoch != self.epoch {
            return;
        }
        self.sampling = None;
        let now = self.now();
        self.cards.sampled(sample, now);
        self.dirty();
    }

    fn fetch(&mut self) {
        // With learning off nothing new is collected, so nothing is asked.
        if self.fetching.is_some()
            || self.offline
            || (self.options.blocked)()
            || !self.host.setting(LEARN_KEY)
            || !self.limits.has_room()
        {
            return;
        }
        let now = self.now();
        let Some(engine) = self.engine.as_ref() else { return };
        // A clock set back must not postpone the next refresh for that long.
        self.meta.last_refresh = self.meta.last_refresh.min(now);
        let wait = if self.pool_low || self.streak > 0 {
            let step = (self.streak.max(1) as usize).min(BACKOFF_SECS.len());
            BACKOFF_SECS[step - 1]
        } else {
            REFRESH_SECS
        };
        if self.meta.last_refresh != 0 && now.saturating_sub(self.meta.last_refresh) < wait {
            return;
        }
        let state = self.host.player();
        let mut seeds: Vec<String> =
            engine.seeds(fetch::SEEDS).into_iter().map(|s| s.video_id).collect();
        let fallback = current_id(&state)
            .into_iter()
            .chain(upcoming(&state).iter().map(|i| i.video_id.as_str()))
            .chain(self.home_songs.iter().map(String::as_str));
        for id in fallback {
            if seeds.len() < fetch::SEEDS && !seeds.iter().any(|seed| seed == id) {
                seeds.push(id.to_owned());
            }
        }
        let today = now / 86_400;
        let plan =
            Plan { seeds, charts: self.meta.charts_day != today, spacing: self.options.spacing };
        self.meta.last_refresh = now.max(1);
        let cancel = Cancellation::single_attempt();
        self.fetching = Some(cancel.clone());
        let api = Arc::clone(&self.options.api);
        let blocked = Arc::clone(&self.options.blocked);
        let limits = Arc::clone(&self.limits);
        let stop = Arc::clone(&self.options.stop);
        let tx = self.tx.clone();
        let epoch = self.epoch;
        (self.options.spawn)(Box::new(move || {
            let found = fetch::run(&*api, &plan, &cancel, &|cost| !blocked() && limits.take(cost));
            // Here, so that an account change cannot lose it.
            if let Some(kind) = found.blocked {
                stop(kind);
            }
            let _ = tx.send(Msg::Fetched(epoch, found));
        }));
    }

    fn fetched(&mut self, epoch: u64, found: Fetched) {
        if epoch != self.epoch {
            return;
        }
        self.fetching = None;
        self.offline = found.offline;
        let empty = found.requests > 0 && found.found.is_empty();
        if found.charts_done {
            self.meta.charts_day = self.now() / 86_400;
        }
        self.dirty();
        self.cards.saw_releases(found.releases);
        self.observe(found.found);
        if empty || self.pool_low {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 0;
        }
    }

    /// Sends what changed, so an idle app stays idle.
    fn publish(&mut self) {
        if self.hidden != self.shown_hidden {
            self.shown_hidden = Arc::clone(&self.hidden);
            self.host.not_interested(Arc::clone(&self.hidden));
        }
        let shelves: Arc<HashSet<String>> =
            Arc::new(self.hidden_home.shelves.iter().cloned().collect());
        let cards: Arc<HashSet<String>> =
            Arc::new(self.hidden_home.cards.iter().cloned().collect());
        let shown = (Arc::clone(&shelves), Arc::clone(&cards));
        if self.shown_home_hidden.as_ref() != Some(&shown) {
            self.shown_home_hidden = Some(shown);
            self.host.home_hidden(shelves, cards);
        }
        if self.engine.is_none() {
            return;
        }
        let vm = self.cards.view(&self.hidden, self.home_seen);
        if self.shown.as_ref() != Some(&vm) {
            self.shown = Some(vm.clone());
            self.host.show(vm);
        }
    }
}

pub(crate) fn track_of_song(song: &SongRef) -> Track {
    let item = queue_item(song);
    let mut track = Track::placeholder(song.video_id.clone());
    track.title = item.title;
    track.author = item.author;
    track.duration_seconds = item.duration;
    track.thumbnails = item.thumbnails;
    track.metadata_filled = true;
    track
}

fn song_of_track(track: &Track) -> SongRef {
    SongRef {
        video_id: track.id.clone(),
        title: track.title.clone(),
        artists: vec![(
            (!track.channel_id.is_empty()).then(|| track.channel_id.clone()),
            track.author.clone(),
        )],
        album: track.album.as_ref().map(|a| (Some(a.id.clone()), a.text.clone())),
        duration_secs: (track.duration_seconds > 0).then_some(track.duration_seconds),
        artwork_url: track.thumbnails.last().map(|t| t.url.clone()),
        explicit: false,
    }
}
