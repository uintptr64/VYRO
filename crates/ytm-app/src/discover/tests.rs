//! Each rule of discovery, with a fake player and fake requests. The worker is
//! driven by hand, so nothing depends on timing.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ytm_api::{ApiError, ExploreLink, ItemKind, MediaItem, Shelf, Track as ApiTrack};

use super::*;
use ytm_api::LikeState;

#[derive(Default)]
struct Player {
    state: PlayerState,
    commands: Vec<Command>,
    offers: Vec<PlayerState>,
    notices: Vec<String>,
    shown: VecDeque<HomeVm>,
    hidden: Arc<HashSet<String>>,
    home_hidden: Option<super::HiddenHomeSets>,
    skipped: Vec<String>,
    mixes: Vec<Vec<String>>,
    recommended: Vec<Vec<String>>,
    account: Option<String>,
    off: HashSet<String>,
    /// Edits are recorded but reach the queue only with `deliver`.
    slow: bool,
    held: Vec<Command>,
    /// Queue entries removed by the menu's "Not interested".
    removed: Vec<(String, usize, QueueItem, Option<usize>)>,
}

struct FakeHost(Mutex<Player>);

fn apply(player: &mut Player, command: Command) {
    let Some(queue) = player.state.queue.as_mut() else { return };
    match command {
        Command::QueueRemove(index) => {
            queue.items.remove(index);
        }
        Command::QueueAdd(request) => {
            let at = request.index.unwrap_or(queue.items.len());
            queue.items.insert(at, QueueItem::new(request.video_id, ""));
        }
        _ => {}
    }
}

impl Host for FakeHost {
    fn player(&self) -> PlayerState {
        lock(&self.0).state.clone()
    }

    fn edit(&self, command: Command) {
        let mut player = lock(&self.0);
        player.commands.push(command.clone());
        if player.slow {
            player.held.push(command);
        } else {
            apply(&mut player, command);
        }
    }

    fn offer_paused(&self, snapshot: PlayerState) -> bool {
        let mut player = lock(&self.0);
        player.offers.push(snapshot.clone());
        player.state = snapshot;
        true
    }

    fn account(&self) -> Option<String> {
        lock(&self.0).account.clone()
    }

    fn setting(&self, key: &str) -> bool {
        !lock(&self.0).off.contains(key)
    }

    fn show(&self, vm: HomeVm) {
        lock(&self.0).shown.push_back(vm);
    }

    fn not_interested(&self, ids: Arc<HashSet<String>>) {
        lock(&self.0).hidden = ids;
    }

    fn home_hidden(&self, shelves: Arc<HashSet<String>>, cards: Arc<HashSet<String>>) {
        lock(&self.0).home_hidden = Some((shelves, cards));
    }

    fn skip(&self, video_id: &str) {
        lock(&self.0).skipped.push(video_id.to_owned());
    }

    fn play_mix(&self, songs: Vec<SongRef>) {
        lock(&self.0).mixes.push(songs.into_iter().map(|song| song.video_id).collect());
    }

    fn play_recommended(&self, songs: Vec<SongRef>) {
        let mut player = lock(&self.0);
        player.recommended.push(songs.iter().map(|song| song.video_id.clone()).collect());
        let Some(first) = songs.first() else { return };
        let (current, mut items, autoplay, shuffle_enabled, repeat_mode) =
            match player.state.queue.as_ref() {
                Some(queue) => (
                    queue.selected_item_index.min(queue.items.len().saturating_sub(1)),
                    queue.items.clone(),
                    queue.autoplay,
                    queue.shuffle_enabled,
                    queue.repeat_mode,
                ),
                None => return,
            };
        let tail = (current + 1).min(items.len());
        items.truncate(tail);
        let first_index = items.len();
        items.extend(songs.iter().map(queue_item));
        player.state.track = Some(track_of_song(first));
        player.state.track_state = VideoState::Playing;
        player.state.queue = Some(Queue {
            items,
            automix_items: Vec::new(),
            selected_item_index: first_index,
            autoplay,
            is_generating: false,
            is_infinite: false,
            shuffle_enabled,
            repeat_mode,
        });
    }

    fn notice(&self, notice: ytm_ui::Notice) {
        lock(&self.0).notices.push(notice.text(1));
    }

    fn not_interested_removed(
        &self,
        video_id: &str,
        index: usize,
        item: QueueItem,
        queue_index: Option<usize>,
    ) {
        lock(&self.0).removed.push((video_id.to_owned(), index, item, queue_index));
    }
}

fn track(id: String) -> ApiTrack {
    ApiTrack {
        video_id: id.clone(),
        title: format!("Title {id}"),
        artists: Vec::new(),
        album: None,
        duration_secs: Some(200),
        artwork: None,
        explicit: false,
        is_video: false,
        like: LikeState::Unknown,
        in_library: false,
        set_video_id: None,
        play_count: None,
    }
}

/// Counts requests; radio returns 25 songs, or a block.
#[derive(Default)]
struct FakeApi {
    calls: Mutex<Vec<&'static str>>,
    blocked: bool,
    /// Every answer is empty.
    empty: bool,
    offline: AtomicBool,
    /// The setup page is never cached.
    setup: bool,
    /// Who the tiles of each genre name.
    genres: Vec<(&'static str, &'static str)>,
    /// New-release tiles.
    releases: Vec<MediaItem>,
    /// Genre requests answer with a bot check.
    genre_blocked: bool,
}

impl CandidateApi for FakeApi {
    fn needs_setup(&self) -> bool {
        self.setup
    }

    fn related(&self, _: &str, _: &Cancellation) -> Result<Vec<MediaItem>, ApiError> {
        lock(&self.calls).push("related");
        if self.blocked {
            return Err(ApiError::Server { status: 403, message: "bot check".into() });
        }
        if self.offline.load(Ordering::SeqCst) {
            return Err(ApiError::Offline);
        }
        Ok(Vec::new())
    }

    fn radio(&self, seed: &str, _: &Cancellation) -> Result<Vec<ApiTrack>, ApiError> {
        lock(&self.calls).push("radio");
        if self.empty {
            return Ok(Vec::new());
        }
        Ok((0..25).map(|i| track(format!("{seed}-{i}"))).collect())
    }

    fn charts(&self, _: &Cancellation) -> Result<Vec<Shelf>, ApiError> {
        lock(&self.calls).push("charts");
        Ok(Vec::new())
    }

    fn new_releases(&self, _: &Cancellation) -> Result<Vec<Shelf>, ApiError> {
        lock(&self.calls).push("new");
        Ok(vec![shelf(self.releases.clone())])
    }

    fn categories(&self, _: &Cancellation) -> Result<Vec<ExploreLink>, ApiError> {
        lock(&self.calls).push("categories");
        if self.genre_blocked {
            return Err(ApiError::Server { status: 403, message: "bot check".into() });
        }
        Ok(self
            .genres
            .iter()
            .map(|(title, _)| ExploreLink {
                title: (*title).to_owned(),
                browse_id: home::CATEGORY_PAGE.to_owned(),
                params: Some((*title).to_owned()),
                color: None,
            })
            .collect())
    }

    fn category(
        &self,
        _: &str,
        params: Option<&str>,
        _: &Cancellation,
    ) -> Result<Vec<Shelf>, ApiError> {
        lock(&self.calls).push("category");
        let line = self.genres.iter().find(|g| Some(g.0) == params).map_or("", |g| g.1);
        let id = format!("RDCLAK{}", params.unwrap_or_default());
        Ok(vec![shelf(vec![tile(ItemKind::Playlist, &id, "A list", line)])])
    }

    fn playlist(&self, _: &str, _: &Cancellation) -> Result<Vec<ApiTrack>, ApiError> {
        lock(&self.calls).push("playlist");
        Ok(Vec::new())
    }
}

struct Rig {
    worker: Worker,
    rx: Receiver<Msg>,
    host: Arc<FakeHost>,
    api: Arc<FakeApi>,
    clock: Arc<AtomicU64>,
    /// What the system clock is off by; the request limit must not care.
    skew: Arc<AtomicU64>,
    /// The app's shared stop, which outlives a restart.
    stopped: Arc<AtomicBool>,
    _dir: Arc<tempdir::Dir>,
}

mod tempdir {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    pub struct Dir(pub PathBuf);

    impl Dir {
        pub fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("ytm-discover-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

impl Rig {
    fn new(api: FakeApi, state: PlayerState) -> Self {
        let clock = Arc::new(AtomicU64::new(1_000_000));
        Self::on(Arc::new(tempdir::Dir::new()), clock, api, state)
    }

    /// The same data and time after a restart of the app.
    fn restart(&mut self, api: FakeApi, state: PlayerState) -> Self {
        self.worker.close();
        let rig = Self::on(Arc::clone(&self._dir), Arc::clone(&self.clock), api, state);
        rig.stopped.store(self.stopped.load(Ordering::SeqCst), Ordering::SeqCst);
        rig
    }

    fn on(dir: Arc<tempdir::Dir>, clock: Arc<AtomicU64>, api: FakeApi, state: PlayerState) -> Self {
        let api = Arc::new(api);
        let mut options = Options::new(dir.0.clone(), Arc::clone(&api) as Arc<dyn CandidateApi>);
        options.genre_after = 0;
        options.spawn = Arc::new(|job| job());
        options.spacing = Duration::ZERO;
        let skew = Arc::new(AtomicU64::new(0));
        let (now, off) = (Arc::clone(&clock), Arc::clone(&skew));
        options.clock = Arc::new(move || now.load(Ordering::SeqCst) + off.load(Ordering::SeqCst));
        let up = Arc::clone(&clock);
        options.uptime = Arc::new(move || up.load(Ordering::SeqCst));
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stopped);
        options.blocked = Arc::new(move || flag.load(Ordering::SeqCst));
        let flag = Arc::clone(&stopped);
        options.stop = Arc::new(move |_| flag.store(true, Ordering::SeqCst));
        let host = Arc::new(FakeHost(Mutex::new(Player {
            state,
            account: Some("signed-out".to_owned()),
            ..Player::default()
        })));
        let (worker, rx) = Worker::new(options, Arc::clone(&host) as Arc<dyn Host>, Arc::default());
        Self { worker, rx, host, api, clock, skew, stopped, _dir: dir }
    }

    fn send(&mut self, msg: Msg) {
        let quiet = self.worker.handle(msg);
        self.worker.tick(quiet);
        while let Ok(msg) = self.rx.try_recv() {
            let quiet = self.worker.handle(msg);
            self.worker.tick(quiet);
        }
    }

    /// The menu's "Not interested", from anywhere but a queue row.
    fn mark(&mut self, video_id: &str, on: bool) {
        self.row(video_id, on, None);
    }

    fn row(&mut self, video_id: &str, on: bool, queue_index: Option<usize>) {
        self.send(Msg::NotInterested { video_id: video_id.into(), on, queue_index });
    }

    fn hidden(&self) -> Arc<HashSet<String>> {
        Arc::clone(&self.player().hidden)
    }

    /// Seconds pass, then something happens in the app.
    fn pass(&mut self, secs: u64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
        self.send(Msg::Poke);
    }

    /// Requests sent so far; `related` is two.
    fn requests(&self) -> usize {
        lock(&self.api.calls).iter().map(|c| if *c == "related" { 2 } else { 1 }).sum()
    }

    /// Refreshes so far: each ends with the new releases.
    fn refreshes(&self) -> usize {
        lock(&self.api.calls).iter().filter(|c| **c == "new").count()
    }

    fn player(&self) -> MutexGuard<'_, Player> {
        lock(&self.host.0)
    }

    fn vm(&self) -> HomeVm {
        self.player().shown.back().cloned().expect("a view")
    }

    /// The player catches up with the held edits and says so.
    fn deliver(&mut self) {
        {
            let mut player = self.player();
            for command in std::mem::take(&mut player.held) {
                apply(&mut player, command);
            }
        }
        self.report();
    }

    fn upcoming(&self) -> Vec<String> {
        upcoming(&self.player().state).iter().map(|item| item.video_id.clone()).collect()
    }

    fn report(&mut self) {
        let state = self.player().state.clone();
        self.send(Msg::Player(Box::new(state)));
    }
}

fn queue(ids: &[&str]) -> PlayerState {
    PlayerState {
        track_state: VideoState::Paused,
        track: ids.first().map(|id| Track::placeholder((*id).to_owned())),
        queue: Some(Queue {
            items: ids.iter().map(|id| QueueItem::new(*id, format!("Title {id}"))).collect(),
            ..Queue::default()
        }),
        ..PlayerState::default()
    }
}

fn playing(ids: &[&str]) -> PlayerState {
    PlayerState { track_state: VideoState::Playing, ..queue(ids) }
}

fn shelf(items: Vec<MediaItem>) -> Shelf {
    Shelf { title: "Picks".into(), subtitle: None, items, continuation: None }
}

fn tile(kind: ItemKind, id: &str, title: &str, subtitle: &str) -> MediaItem {
    MediaItem {
        id: id.to_owned(),
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        kind,
        artwork: None,
        duration_secs: None,
        video_id: None,
        browse_id: None,
        playlist_id: None,
        explicit: false,
        play_count: None,
    }
}

fn home_of(ids: usize) -> HomePage {
    let items = (0..ids)
        .map(|i| MediaItem {
            id: format!("h{i}"),
            title: format!("Home {i}"),
            subtitle: format!("Song • Artist {i}"),
            kind: ytm_api::ItemKind::Song,
            artwork: None,
            duration_secs: Some(180),
            video_id: Some(format!("h{i}")),
            browse_id: None,
            playlist_id: None,
            explicit: false,
            play_count: None,
        })
        .collect();
    let shelf = Shelf { title: "Picks".into(), subtitle: None, items, continuation: None };
    HomePage { shelves: vec![shelf], continuation: None }
}

#[test]
fn an_empty_start_is_filled_with_twenty_paused_songs_and_no_command() {
    let mut rig = Rig::new(FakeApi::default(), PlayerState::default());
    rig.send(Msg::Home(Box::new(home_of(30))));
    assert!(rig.player().offers.is_empty(), "nothing before the start");
    rig.send(Msg::Start);
    let player = rig.player();
    assert_eq!(player.offers.len(), 1);
    assert_eq!(player.offers[0].track_state, VideoState::Paused);
    assert_eq!(player.offers[0].queue.as_ref().map(|q| q.items.len()), Some(20));
    assert!(player.commands.is_empty(), "nothing may start sound");
}

#[test]
fn a_restored_queue_or_the_switch_prevents_the_fill() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b"]));
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    assert!(rig.player().offers.is_empty());

    let mut rig = Rig::new(FakeApi::default(), PlayerState::default());
    rig.player().off.insert(AUTOPLAY_KEY.to_owned());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    assert!(rig.player().offers.is_empty());
}

#[test]
fn ten_songs_are_added_below_five_left_only_while_it_should() {
    let added = |state: PlayerState, off: bool| {
        let mut rig = Rig::new(FakeApi::default(), state);
        if off {
            rig.player().off.insert(AUTOPLAY_KEY.to_owned());
        }
        rig.send(Msg::Home(Box::new(home_of(30))));
        rig.send(Msg::Start);
        rig.report();
        rig.report();
        let player = rig.player();
        player.commands.iter().filter(|c| matches!(c, Command::QueueAdd(_))).count()
    };
    assert_eq!(added(playing(&["a", "b"]), false), 10);
    assert_eq!(added(queue(&["a", "b"]), false), 0, "paused");
    assert_eq!(added(playing(&["a", "b"]), true), 0, "switched off");
    assert_eq!(added(playing(&["a", "b", "c", "d", "e", "f"]), false), 0, "enough left");
    let mut repeat = playing(&["a"]);
    repeat.queue.as_mut().expect("queue").repeat_mode = RepeatMode::All;
    assert_eq!(added(repeat, false), 0, "repeat");
    let mut radio = playing(&["a"]);
    radio.queue.as_mut().expect("queue").is_infinite = true;
    assert_eq!(added(radio, false), 0, "radio continues");
}

#[test]
fn a_user_song_goes_before_the_automatic_ones() {
    let mut rig = Rig::new(FakeApi::default(), playing(&["a", "u"]));
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.report();
    let auto = Arc::clone(&rig.worker.auto);
    let handle = Handle {
        tx: Mutex::new(rig.worker.tx.clone()),
        auto,
        hidden: Arc::default(),
        book: Arc::default(),
    };
    assert_eq!(handle.user_insert_index(&rig.player().state), Some(2));
    // The handle's drop asks the worker to stop; the rig no longer reads that.
}

#[test]
fn a_refresh_is_polite() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c", "d"]));
    rig.send(Msg::Start);
    let first = lock(&rig.api.calls).clone();
    let requests: usize = first.iter().map(|c| if *c == "related" { 2 } else { 1 }).sum();
    assert!(requests <= 12, "{first:?}");
    assert!(first.contains(&"charts"));
    rig.clock.fetch_add(60, Ordering::SeqCst);
    rig.send(Msg::Poke);
    assert_eq!(lock(&rig.api.calls).len(), first.len(), "not again after a minute");
    rig.clock.fetch_add(31 * 60, Ordering::SeqCst);
    rig.send(Msg::Poke);
    let calls = lock(&rig.api.calls).clone();
    assert!(calls.len() > first.len());
    assert_eq!(calls.iter().filter(|c| **c == "charts").count(), 1, "charts once a day");
}

#[test]
fn a_bot_check_raises_the_shared_stop_and_only_its_reset_lifts_it() {
    let api = FakeApi { blocked: true, ..FakeApi::default() };
    let mut rig = Rig::new(api, queue(&["a", "b"]));
    rig.send(Msg::Start);
    assert_eq!(*lock(&rig.api.calls), ["related"]);
    assert!(rig.stopped.load(Ordering::SeqCst));
    rig.pass(3600);
    assert_eq!(rig.requests(), 2);

    let mut rig = rig.restart(FakeApi::default(), queue(&["a", "b"]));
    rig.send(Msg::Start);
    rig.pass(86_400);
    rig.send(Msg::Reset);
    assert_eq!(rig.requests(), 0, "resetting recommendations does not lift it");
    rig.stopped.store(false, Ordering::SeqCst);
    rig.send(Msg::Poke);
    assert!(rig.requests() > 0);
}

#[test]
fn a_moved_clock_gives_no_new_allowance() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c", "d"]));
    rig.send(Msg::Start);
    for _ in 0..6 {
        rig.send(Msg::Online(false));
        rig.send(Msg::Online(true));
    }
    let used = rig.requests();
    assert!((20..=30).contains(&used), "{used}");
    for jump in [86_400, 0, 10 * 86_400] {
        rig.skew.store(jump, Ordering::SeqCst);
        rig.send(Msg::Online(false));
        rig.send(Msg::Online(true));
    }
    assert!(rig.requests() <= 30, "{}", rig.requests());
    let mut rig = rig.restart(FakeApi::default(), queue(&["a", "b", "c", "d"]));
    rig.skew.store(20 * 86_400, Ordering::SeqCst);
    rig.send(Msg::Start);
    assert!(used + rig.requests() <= 30);
}

#[test]
fn a_damaged_limit_file_means_an_hour_without_requests_not_for_ever() {
    let mut first = Rig::new(FakeApi::default(), queue(&["a"]));
    // Damaged after the app quit: quitting writes the file, so close first.
    first.worker.close();
    std::fs::create_dir_all(&first._dir.0).expect("dir");
    std::fs::write(first._dir.0.join("requests.json"), "{broken").expect("write");
    let (dir, clock) = (Arc::clone(&first._dir), Arc::clone(&first.clock));
    let mut rig = Rig::on(dir, clock, FakeApi::default(), queue(&["a"]));
    rig.send(Msg::Start);
    rig.pass(1800);
    assert_eq!(rig.requests(), 0);
    rig.pass(1801);
    assert!(rig.requests() > 0);
}

#[test]
fn the_setup_page_is_counted() {
    let api = FakeApi { setup: true, ..FakeApi::default() };
    let mut rig = Rig::new(api, queue(&["a"]));
    rig.send(Msg::Start);
    // One seed: five requests, and the setup page with each of the four steps.
    let saved = std::fs::read_to_string(rig._dir.0.join("requests.json")).expect("saved");
    assert_eq!(saved.matches('0').count(), 9, "{saved}");
}

#[test]
fn never_more_than_thirty_requests_in_any_hour_even_across_restarts() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c", "d"]));
    rig.send(Msg::Start);
    // (when, requests sent at that step)
    let mut sent = vec![(0u64, rig.requests())];
    for minute in 1..=180u64 {
        if minute % 20 == 0 {
            rig = rig.restart(FakeApi::default(), queue(&["a", "b", "c", "d"]));
            rig.send(Msg::Start);
        }
        let before = rig.requests();
        rig.clock.fetch_add(60, Ordering::SeqCst);
        // Coming back online asks at once: the most eager the worker gets.
        rig.send(Msg::Online(false));
        rig.send(Msg::Online(true));
        let step = if minute % 20 == 0 { rig.requests() } else { rig.requests() - before };
        sent.push((minute * 60, step));
    }
    for (start, _) in &sent {
        let hour: usize =
            sent.iter().filter(|(at, _)| at >= start && *at < start + 3600).map(|s| s.1).sum();
        assert!(hour <= 30, "{hour} from {start}");
    }
    let total: usize = sent.iter().map(|s| s.1).sum();
    assert!(total > 60, "the limit frees up again: {total}");
}

#[test]
fn failed_refreshes_back_off_five_ten_twenty_then_thirty_minutes() {
    let api = FakeApi { empty: true, ..FakeApi::default() };
    let mut rig = Rig::new(api, queue(&["a"]));
    rig.send(Msg::Start);
    assert_eq!(rig.refreshes(), 1);
    for (index, minutes) in [5u64, 10, 20, 30, 30].into_iter().enumerate() {
        rig.pass(minutes * 60 - 1);
        assert_eq!(rig.refreshes(), index + 1, "too early for {minutes} minutes");
        rig.pass(1);
        assert_eq!(rig.refreshes(), index + 2, "after {minutes} minutes");
    }
}

#[test]
fn offline_sends_nothing_until_the_app_is_back_online() {
    let api = FakeApi { offline: AtomicBool::new(true), ..FakeApi::default() };
    let mut rig = Rig::new(api, queue(&["a"]));
    rig.send(Msg::Start);
    assert_eq!(*lock(&rig.api.calls), ["related"]);
    for _ in 0..10 {
        rig.pass(3600);
    }
    assert_eq!(rig.requests(), 2);
    rig.api.offline.store(false, Ordering::SeqCst);
    rig.send(Msg::Online(true));
    assert!(rig.requests() > 2);
}

#[test]
fn a_running_radio_is_never_topped_up_and_the_end_of_it_is() {
    let mut radio = playing(&["a", "b"]);
    radio.queue.as_mut().expect("queue").is_infinite = true;
    let mut rig = Rig::new(FakeApi::default(), radio);
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    for position in 0..5 {
        rig.player().state.video_progress = f64::from(position);
        rig.report();
    }
    assert!(rig.player().commands.is_empty());
    // The last page arrived: the engine drops the flag.
    rig.player().state.queue.as_mut().expect("queue").is_infinite = false;
    rig.report();
    assert_eq!(rig.upcoming().len(), 11);
}

/// One 200 s song after another.
fn set_song(rig: &mut Rig, id: &str) {
    let mut track = Track::placeholder(id.to_owned());
    track.title = format!("Title {id}");
    track.duration_seconds = 200;
    let mut player = rig.player();
    player.state.track = Some(track);
    player.state.track_state = VideoState::Playing;
    player.state.video_progress = 0.0;
}

fn listening() -> Rig {
    let mut rig = Rig::new(FakeApi::default(), playing(&["a", "b", "c", "d", "e", "f", "g"]));
    rig.send(Msg::Start);
    set_song(&mut rig, "a");
    rig.report();
    rig
}

fn at(rig: &mut Rig, position: u32) {
    rig.player().state.video_progress = f64::from(position);
    rig.report();
}

fn hear(rig: &mut Rig, from: u32, to: u32) {
    for position in (from..=to).step_by(2) {
        at(rig, position);
    }
}

fn change(rig: &mut Rig, id: &str) {
    set_song(rig, id);
    rig.report();
}

struct Heard {
    id: String,
    heard: f32,
    position: f32,
    repeats: u16,
    chosen: bool,
    end: ListenEnd,
}

fn listens(rig: &Rig) -> Vec<Heard> {
    rig.worker
        .told
        .iter()
        .filter_map(|(id, feedback)| match *feedback {
            Feedback::Listened { heard_secs, position, repeats, chosen, end, .. } => {
                Some(Heard { id: id.clone(), heard: heard_secs, position, repeats, chosen, end })
            }
            _ => None,
        })
        .collect()
}

fn only(rig: &Rig) -> Heard {
    let mut all = listens(rig);
    assert_eq!(all.len(), 1);
    all.remove(0)
}

#[test]
fn focus_plays_are_not_learned_into_chill() {
    let mut rig = listening();
    rig.send(Msg::FocusMode(true));
    // The Chill listen that was in progress is dropped, not reported.
    change(&mut rig, "b");
    hear(&mut rig, 2, 200);
    change(&mut rig, "c");
    assert!(listens(&rig).is_empty(), "Focus plays were learned into Chill");

    // Leaving Focus while a Focus song is still playing does not learn it.
    rig.send(Msg::FocusMode(false));
    hear(&mut rig, 2, 200);
    change(&mut rig, "d");
    assert!(listens(&rig).is_empty(), "the Focus song became a Chill listen");

    // The next song started in Chill is learned normally.
    hear(&mut rig, 2, 200);
    change(&mut rig, "e");
    let learned = listens(&rig);
    assert_eq!(learned.len(), 1);
    assert_eq!(learned[0].id, "d");
}

#[test]
fn three_loops_are_one_listen_with_two_repeats() {
    let mut rig = listening();
    rig.player().state.queue.as_mut().expect("queue").repeat_mode = RepeatMode::One;
    for _ in 0..3 {
        at(&mut rig, 0);
        hear(&mut rig, 2, 200);
    }
    assert!(listens(&rig).is_empty(), "nothing until it is over");
    change(&mut rig, "b");
    let done = only(&rig);
    assert_eq!((done.heard, done.repeats, done.end), (600.0, 2, ListenEnd::Finished));
}

#[test]
fn a_restart_after_most_of_it_is_a_repeat_and_a_small_seek_back_is_not() {
    let mut rig = listening();
    hear(&mut rig, 2, 150);
    at(&mut rig, 0);
    hear(&mut rig, 2, 10);
    change(&mut rig, "b");
    let done = only(&rig);
    assert_eq!((done.heard, done.repeats), (160.0, 1));

    let mut rig = listening();
    hear(&mut rig, 2, 100);
    at(&mut rig, 90);
    hear(&mut rig, 92, 100);
    change(&mut rig, "b");
    let done = only(&rig);
    assert_eq!((done.heard, done.repeats), (110.0, 0));
}

#[test]
fn a_skip_tells_how_far_and_how_much() {
    for reached in [20, 120, 190] {
        let mut rig = listening();
        hear(&mut rig, 2, reached);
        rig.send(Msg::Intent(Intent::Next, None));
        change(&mut rig, "b");
        let done = only(&rig);
        assert_eq!(done.end, ListenEnd::Skipped);
        assert_eq!(done.position, reached as f32 / 200.0);
        assert_eq!(done.heard, reached as f32);
        assert!(!done.chosen);
    }
    let mut rig = listening();
    hear(&mut rig, 2, 10);
    at(&mut rig, 180);
    at(&mut rig, 182);
    rig.send(Msg::Intent(Intent::Next, None));
    change(&mut rig, "b");
    let done = only(&rig);
    assert_eq!((done.heard, done.end), (12.0, ListenEnd::Skipped), "a seek is not listening");
}

#[test]
fn a_crossfade_end_is_finished_and_a_pick_replaces() {
    let mut rig = listening();
    hear(&mut rig, 2, 190);
    change(&mut rig, "b");
    assert_eq!(only(&rig).end, ListenEnd::Finished);

    hear(&mut rig, 2, 20);
    rig.send(Msg::Intent(Intent::Other, Some("c".into())));
    change(&mut rig, "c");
    hear(&mut rig, 2, 20);
    change(&mut rig, "d");
    let all = listens(&rig);
    assert_eq!((all[1].id.as_str(), all[1].end), ("b", ListenEnd::Replaced));
    assert_eq!((all[2].id.as_str(), all[2].chosen), ("c", true));
    assert_eq!(all[2].end, ListenEnd::Stopped, "a change out of nowhere is unsure");
}

#[test]
fn an_error_a_stop_or_an_exit_never_count_as_a_skip() {
    let mut rig = listening();
    hear(&mut rig, 2, 20);
    rig.send(Msg::Failed("a".into()));
    rig.send(Msg::Intent(Intent::Next, None));
    change(&mut rig, "b");
    assert_eq!(only(&rig).end, ListenEnd::Stopped);

    let mut rig = listening();
    hear(&mut rig, 2, 20);
    rig.stopped.store(true, Ordering::SeqCst);
    rig.send(Msg::Poke);
    rig.send(Msg::Intent(Intent::Next, None));
    change(&mut rig, "b");
    assert_eq!(only(&rig).end, ListenEnd::Stopped);

    let mut rig = listening();
    hear(&mut rig, 2, 20);
    rig.worker.close();
    assert_eq!(only(&rig).end, ListenEnd::Stopped);
}

#[test]
fn a_mark_on_the_playing_song_is_the_only_thing_recorded() {
    let mut rig = listening();
    hear(&mut rig, 2, 20);
    rig.mark("a", true);
    change(&mut rig, "b");
    assert_eq!(rig.worker.told, [("a".to_owned(), Feedback::NotInterested { on: true })]);
}

/// A long mix is music; only what is flagged as an episode is left out.
#[test]
fn episodes_are_not_learned_from_and_long_mixes_are() {
    for (podcast, learned) in [(None, 1), (Some(String::new()), 0)] {
        let mut rig = listening();
        let mut track = rig.player().state.track.clone().expect("track");
        track.duration_seconds = 3 * 3600;
        track.podcast = podcast;
        rig.player().state.track = Some(track);
        hear(&mut rig, 2, 20);
        rig.worker.close();
        assert_eq!(listens(&rig).len(), learned);
    }
}

#[test]
fn learning_off_observes_writes_and_asks_nothing() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c"]));
    rig.player().off.insert(LEARN_KEY.to_owned());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.mark("b", true);
    rig.worker.save();
    assert_eq!(rig.requests(), 0);
    assert!(!rig._dir.0.join("signed-out").exists());
}

#[test]
fn reset_deletes_the_learning_files_of_the_account() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c"]));
    rig.send(Msg::Start);
    rig.mark("b", true);
    rig.worker.save();
    let dir = rig._dir.0.join("signed-out");
    std::fs::write(dir.join("recommend.json.bad"), "old").expect("write");
    rig.player().off.insert(LEARN_KEY.to_owned());
    rig.send(Msg::Reset);
    assert!(!dir.exists());
    assert_eq!(rig.player().notices, ["Recommendations were reset"]);
}

#[test]
fn quick_queue_marks_wait_for_the_queue_and_stay_in_order() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c", "d"]));
    rig.send(Msg::Start);
    rig.player().slow = true;
    rig.row("b", true, Some(0));
    rig.row("c", true, Some(1));
    assert_eq!(rig.player().commands.len(), 1, "one edit at a time");
    rig.deliver();
    rig.deliver();
    assert_eq!(rig.upcoming(), ["d"]);
}

#[test]
fn a_track_change_during_a_top_up_adds_nothing_twice() {
    let mut rig = Rig::new(FakeApi::default(), playing(&["a", "b"]));
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.player().slow = true;
    rig.send(Msg::Start);
    rig.report();
    assert_eq!(rig.player().commands.len(), 10);
    rig.player().state.track = Some(Track::placeholder("b".to_owned()));
    rig.player().state.queue.as_mut().expect("queue").selected_item_index = 1;
    rig.report();
    assert_eq!(rig.player().commands.len(), 10, "they are still on their way");
    rig.deliver();
    let mut ids = rig.upcoming();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 10);
}

#[test]
fn ids_of_songs_that_left_the_queue_are_dropped() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b"]));
    rig.send(Msg::Start);
    lock(&rig.worker.auto).extend((0..500).map(|i| format!("old{i}")));
    lock(&rig.worker.auto).insert("b".to_owned());
    rig.report();
    assert_eq!(lock(&rig.worker.auto).len(), 1);
}

#[test]
fn menu_not_interested_removes_an_upcoming_queue_row_and_toggles_off() {
    let mut rig = Rig::new(FakeApi::default(), playing(&["a", "b", "c"]));
    rig.send(Msg::Start);
    rig.row("c", true, Some(1));
    assert!(rig.hidden().contains("c"));
    assert_eq!(rig.upcoming(), ["b"], "upcoming row removed");
    assert_eq!(rig.player().commands, [Command::QueueRemove(2)]);
    let removed = rig.player().removed.clone();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].0, "c");
    assert_eq!(removed[0].1, 2);
    assert_eq!(removed[0].2.video_id, "c");
    assert_eq!(removed[0].3, Some(1));
    assert_eq!(rig.player().state.track.as_ref().map(|t| t.id.as_str()), Some("a"));

    rig.mark("c", false);
    assert!(!rig.hidden().contains("c"), "rating cleared");
    assert_eq!(rig.player().commands.len(), 1, "clearing does not touch the queue");
}

#[test]
fn menu_not_interested_outside_the_queue_only_teaches() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c"]));
    rig.send(Msg::Start);
    rig.mark("b", true);
    assert!(rig.hidden().contains("b"));
    assert_eq!(rig.upcoming(), ["b", "c"], "playlist/album menu keeps the song queued");
    assert!(rig.player().commands.is_empty(), "no queue edit outside queue rows");
    assert!(rig.player().removed.is_empty());
}

#[test]
fn menu_not_interested_persists_and_can_be_cleared_after_restart() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c"]));
    rig.send(Msg::Start);
    rig.mark("b", true);
    rig.worker.save();
    let mut again = rig.restart(FakeApi::default(), queue(&["a", "b", "c"]));
    again.send(Msg::Start);
    assert!(again.hidden().contains("b"));
    again.mark("b", false);
    assert!(!again.hidden().contains("b"));
    again.worker.save();
    let mut third = again.restart(FakeApi::default(), queue(&["a", "b", "c"]));
    third.send(Msg::Start);
    assert!(!third.hidden().contains("b"));
}

#[test]
fn hidden_home_shelves_and_cards_persist_and_reset_clears_them() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c"]));
    rig.send(Msg::Start);
    rig.send(Msg::HideHomeShelf(" Made for You ".into()));
    rig.send(Msg::HideHomeCard("pl:PLamapiano".into()));
    rig.row("v1", true, None);
    rig.send(Msg::HideHomeCard("video:v1".into()));
    let (shelves, cards) = rig.player().home_hidden.clone().expect("hidden Home event");
    assert!(shelves.contains("made for you"), "{shelves:?}");
    assert!(cards.contains("pl:PLamapiano"), "{cards:?}");
    assert!(cards.contains("video:v1"), "{cards:?}");
    assert!(rig.hidden().contains("v1"), "song not interested was recorded");
    rig.worker.save();

    let mut again = rig.restart(FakeApi::default(), queue(&["a", "b", "c"]));
    again.send(Msg::Start);
    let (shelves, cards) = again.player().home_hidden.clone().expect("restored hidden Home");
    assert!(shelves.contains("made for you"), "{shelves:?}");
    assert!(cards.contains("pl:PLamapiano"), "{cards:?}");
    assert!(cards.contains("video:v1"), "{cards:?}");
    assert!(again.hidden().contains("v1"));

    again.send(Msg::Reset);
    let (shelves, cards) = again.player().home_hidden.clone().expect("reset hidden Home");
    assert!(shelves.is_empty(), "{shelves:?}");
    assert!(cards.is_empty(), "{cards:?}");

    let mut third = again.restart(FakeApi::default(), queue(&["a", "b", "c"]));
    third.send(Msg::Start);
    let (shelves, cards) = third.player().home_hidden.clone().expect("empty after reset");
    assert!(shelves.is_empty() && cards.is_empty(), "{shelves:?} {cards:?}");
    assert!(!third.hidden().contains("v1"), "reset also cleared song feedback");
}

#[test]
fn hidden_home_choices_persist_with_learning_off() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b", "c"]));
    rig.player().off.insert(LEARN_KEY.to_owned());
    rig.send(Msg::Start);
    rig.send(Msg::HideHomeShelf("made for you".into()));
    rig.worker.save();
    assert!(rig._dir.0.join("signed-out").join("hidden.json").exists());
    let mut again = rig.restart(FakeApi::default(), queue(&["a", "b", "c"]));
    again.player().off.insert(LEARN_KEY.to_owned());
    again.send(Msg::Start);
    let (shelves, _) = again.player().home_hidden.clone().expect("restored hidden Home");
    assert!(shelves.contains("made for you"), "{shelves:?}");
}

#[test]
fn clearing_the_queue_stops_automatic_top_up_until_the_user_acts() {
    let mut rig = Rig::new(FakeApi::default(), playing(&["a"]));
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.send(Msg::QueueCleared);
    rig.report();
    assert!(
        !rig.player().commands.iter().any(|c| matches!(c, Command::QueueAdd(_))),
        "cleared queue was topped up automatically"
    );
    rig.send(Msg::QueueEdited);
    rig.report();
    assert_eq!(
        rig.player().commands.iter().filter(|c| matches!(c, Command::QueueAdd(_))).count(),
        10,
        "user action should allow top-up again"
    );
}

#[test]
fn not_interested_on_the_playing_song_skips_it_from_menu_and_queue_and_undo_only_clears() {
    for row in [None, Some(0)] {
        let mut rig = Rig::new(FakeApi::default(), playing(&["a", "b", "c"]));
        rig.send(Msg::Start);
        rig.row("a", true, row);
        assert!(rig.hidden().contains("a"));
        assert_eq!(rig.player().skipped, ["a"]);
        assert!(rig.player().commands.is_empty(), "the skip is the whole edit");
        rig.mark("a", false);
        assert!(!rig.hidden().contains("a"));
        assert_eq!(rig.player().skipped, ["a"], "undo jumps nowhere");
        assert!(rig.player().commands.is_empty());
    }
}

#[test]
fn a_paused_or_other_song_marked_starts_nothing() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b"]));
    rig.send(Msg::Start);
    rig.mark("a", true);
    rig.mark("b", true);
    assert!(rig.player().skipped.is_empty());
}

#[test]
fn a_marked_song_is_never_auto_queued_again() {
    let mut rig = Rig::new(FakeApi::default(), playing(&["a", "b"]));
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.mark("h3", true);
    rig.send(Msg::Start);
    rig.report();
    assert!(!rig.upcoming().contains(&"h3".to_owned()));
    assert_eq!(rig.upcoming().len(), 11);
}

/// Genre requests so far.
fn asked(rig: &Rig) -> usize {
    lock(&rig.api.calls)
        .iter()
        .filter(|c| matches!(**c, "categories" | "category" | "playlist"))
        .count()
}

/// A rig that has heard two artists, with the genres of `api`.
fn listened(api: FakeApi) -> Rig {
    let mut rig = Rig::new(api, queue(&["a", "b"]));
    rig.send(Msg::Start);
    for (id, artist) in [("s1", "Ann"), ("s2", "Bo"), ("s3", "Ann")] {
        let mut song = unknown_song(id);
        song.artists = vec![(None, artist.to_owned())];
        rig.worker.cards.heard(&song, None, None, 1_000_000);
    }
    rig
}

const NAMES: &str = "Ann, Bo, C, D, E";

#[test]
fn a_start_asks_about_no_genre_and_a_week_about_at_most_ten() {
    let api = FakeApi {
        genres: (0..20)
            .map(|i| (Box::leak(format!("G{i}").into_boxed_str()) as &str, "Ann"))
            .collect(),
        ..FakeApi::default()
    };
    let mut rig = listened(api);
    rig.worker.options.genre_after = 1_000_600;
    rig.pass(0);
    assert_eq!(asked(&rig), 0, "not at a start");
    rig.pass(600);
    assert_eq!(asked(&rig), 1, "the category list");
    for _ in 0..24 * 6 {
        rig.pass(3600);
    }
    assert!((5..=10).contains(&asked(&rig)), "{}", asked(&rig));
}

#[test]
fn without_listening_no_genre_is_asked() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a"]));
    rig.send(Msg::Start);
    rig.pass(2 * 86_400);
    assert_eq!(asked(&rig), 0);
}

#[test]
fn a_bot_check_on_a_genre_stops_everything() {
    let mut rig = listened(FakeApi { genre_blocked: true, ..FakeApi::default() });
    rig.pass(86_400);
    assert!(rig.stopped.load(Ordering::SeqCst));
    let calls = lock(&rig.api.calls).len();
    rig.pass(8 * 86_400);
    assert_eq!(lock(&rig.api.calls).len(), calls);
}

#[test]
fn a_genre_is_claimed_only_when_the_listening_points_at_it() {
    let api = FakeApi { genres: vec![("Indie", NAMES), ("Jazz", "X, Y, Z")], ..FakeApi::default() };
    let mut rig = listened(api);
    let mut home = home_of(0);
    home.shelves[0].items = vec![tile(ItemKind::Playlist, "RDTMAK1", "My Mix 1", "")];
    rig.send(Msg::Home(Box::new(home)));
    assert!(rig.vm().genres_are_mixes);
    assert_eq!(rig.vm().genres[0].title, "My Mix 1");
    for _ in 0..3 {
        rig.pass(86_400);
    }
    let vm = rig.vm();
    assert!(!vm.genres_are_mixes);
    let titles: Vec<&str> = vm.genres.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, ["Indie"]);
    assert!(matches!(
        &vm.genres[0].open,
        ytm_ui::HomeOpen::Page(ytm_ui::Route::ExploreDetail { params, .. })
            if params.as_deref() == Some("Indie")
    ));
}

#[test]
fn focus_playlists_count_towards_no_genre() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a"]));
    rig.send(Msg::Start);
    let cards = &mut rig.worker.cards;
    let list = cards.collections_title("PLf", "Deep Focus");
    let mut song = unknown_song("s");
    song.artists = vec![(None, "Ann".to_owned())];
    cards.heard(&song, None, Some(list), 1);
    cards.saw_focus(&["VLPLg".to_owned()]);
    cards.heard(&song, None, Some("PLg"), 2);
    assert!(!cards.knows_artists());
}

#[test]
fn a_new_account_shows_skeletons_then_only_what_youtube_offers() {
    let mut rig = Rig::new(FakeApi::default(), PlayerState::default());
    rig.send(Msg::Start);
    assert!(rig.vm().loading);
    let mut home = home_of(0);
    home.shelves[0].items = vec![tile(ItemKind::Playlist, "VLPL1", "Hits", "Playlist")];
    rig.send(Msg::Home(Box::new(home)));
    let vm = rig.vm();
    assert!(!vm.loading && vm.releases.is_empty() && vm.discover.is_empty());
    assert_eq!(vm.quick.len(), 1);
    assert_eq!(vm.quick[0].play.as_deref(), Some("PL1"));
}

#[test]
fn releases_by_followed_and_played_artists_come_first() {
    let api = FakeApi {
        releases: vec![
            tile(ItemKind::Album, "MPREx", "Other", "Album • Zed"),
            tile(ItemKind::Album, "MPREy", "Mine", "Single • Ann"),
        ],
        ..FakeApi::default()
    };
    let mut rig = listened(api);
    rig.pass(31 * 60);
    let titles: Vec<String> = rig.vm().releases.iter().map(|c| c.title.clone()).collect();
    assert_eq!(titles, ["Mine", "Other"]);
}

#[test]
fn mixes_leave_out_what_was_marked_when_shown_and_when_played() {
    let mut rig = Rig::new(FakeApi::default(), queue(&["a", "b"]));
    rig.send(Msg::Start);
    let mixes = rig.vm().discover.clone();
    assert!((1..=6).contains(&mixes.len()), "{}", mixes.len());
    assert!(mixes.iter().all(|card| !card.subtitle.is_empty()));
    let id = mixes[0].id.clone();
    rig.send(Msg::PlayMix(id.clone()));
    let first = rig.player().mixes[0].clone();
    rig.mark(&first[0], true);
    rig.send(Msg::PlayMix(id));
    let second = rig.player().mixes[1].clone();
    assert_eq!(second, first[1..]);
}

/// A one-song radio queue that has not been topped up yet (its radio flag
/// keeps the ordinary low-queue top-up off while it plays).
fn one_song_radio() -> PlayerState {
    let mut state = playing(&["a"]);
    state.queue.as_mut().expect("queue").is_infinite = true;
    state
}

/// The last song ended: the engine pauses it, drops the radio flag and reports
/// the end of the queue.
fn end_song(rig: &mut Rig) {
    rig.player().state.track_state = VideoState::Paused;
    rig.player().state.video_progress = 200.0;
    rig.player().state.queue.as_mut().expect("queue").is_infinite = false;
    rig.report();
    rig.send(Msg::EndOfQueue);
}

#[test]
fn the_end_of_a_single_song_queue_fills_and_plays_recommendations() {
    let mut rig = Rig::new(FakeApi::default(), one_song_radio());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.report();
    assert!(rig.player().recommended.is_empty(), "not while still playing");
    end_song(&mut rig);
    let player = rig.player();
    assert_eq!(player.recommended.len(), 1);
    assert_eq!(player.recommended[0].len(), TOP_UP);
    assert_eq!(player.state.track_state, VideoState::Playing);
    assert_eq!(
        player.state.track.as_ref().map(|track| track.id.clone()),
        Some(player.recommended[0][0].clone())
    );
    assert_eq!(player.state.queue.as_ref().map(|q| q.items.len()), Some(1 + TOP_UP));
    assert_eq!(player.state.queue.as_ref().map(|q| q.selected_item_index), Some(1));
}

#[test]
fn next_with_empty_upcoming_fills_and_plays() {
    let mut rig = Rig::new(FakeApi::default(), one_song_radio());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.report();
    rig.player().state.track_state = VideoState::Paused;
    rig.player().state.queue.as_mut().expect("queue").is_infinite = false;
    rig.report();
    rig.send(Msg::Intent(Intent::Next, None));
    rig.send(Msg::EndOfQueue);
    let player = rig.player();
    assert_eq!(player.recommended.len(), 1);
    assert_eq!(player.state.track_state, VideoState::Playing);
    assert!(!player.state.queue.as_ref().expect("queue").items.is_empty());
}

#[test]
fn recommendations_disabled_does_not_auto_fill_at_the_end() {
    let mut rig = Rig::new(FakeApi::default(), one_song_radio());
    rig.player().off.insert(LEARN_KEY.to_owned());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.report();
    rig.player().state.track_state = VideoState::Paused;
    rig.player().state.queue.as_mut().expect("queue").is_infinite = false;
    rig.report();
    rig.send(Msg::EndOfQueue);
    assert!(rig.player().recommended.is_empty());
    assert_eq!(rig.player().state.queue.as_ref().map(|q| q.items.len()), Some(1));
}

#[test]
fn a_cleared_queue_fills_again_when_the_song_ends() {
    let mut rig = Rig::new(FakeApi::default(), one_song_radio());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.send(Msg::QueueCleared);
    rig.report();
    rig.player().state.track_state = VideoState::Paused;
    rig.player().state.queue.as_mut().expect("queue").is_infinite = false;
    rig.report();
    rig.send(Msg::EndOfQueue);
    assert!(!rig.player().recommended.is_empty());
}

#[test]
fn end_of_queue_never_duplicates_songs_or_recommendations() {
    let mut rig = Rig::new(FakeApi::default(), one_song_radio());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.report();
    end_song(&mut rig);
    rig.send(Msg::EndOfQueue);
    let player = rig.player();
    assert_eq!(player.recommended.len(), 1, "second end-of-queue is ignored");
    let items = &player.state.queue.as_ref().expect("queue").items;
    let mut ids: Vec<&str> = items.iter().map(|i| i.video_id.as_str()).collect();
    let total = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), total, "duplicates in queue");
}

#[test]
fn offline_or_stopped_does_not_fill_at_the_end() {
    let mut rig = Rig::new(FakeApi::default(), one_song_radio());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.report();
    rig.player().state.track_state = VideoState::Paused;
    rig.player().state.queue.as_mut().expect("queue").is_infinite = false;
    rig.send(Msg::Online(false));
    rig.send(Msg::EndOfQueue);
    assert!(rig.player().recommended.is_empty(), "offline");

    let mut rig = Rig::new(FakeApi::default(), one_song_radio());
    rig.send(Msg::Home(Box::new(home_of(30))));
    rig.send(Msg::Start);
    rig.report();
    rig.player().state.track_state = VideoState::Paused;
    rig.player().state.queue.as_mut().expect("queue").is_infinite = false;
    rig.stopped.store(true, Ordering::SeqCst);
    rig.send(Msg::EndOfQueue);
    assert!(rig.player().recommended.is_empty(), "stopped");
}
