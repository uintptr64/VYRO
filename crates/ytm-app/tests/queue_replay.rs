//! The queue page against the real controller and the real engine: the card is
//! always the player bar's song, and what is listed is what plays.

mod common;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{FakeHost, RecordingSink, RecordingWindowBackend, TempDir, TestApi, wait_until};
use ytm_app::controller::{Controller, ControllerConfig, HostControl};
use ytm_app::lifecycle::{Lifecycle, LifecycleConfig};
use ytm_app::{ThreadTaskRunner, UiChannel};
use ytm_core::testing::block_on;
use ytm_core::{PlayerBackend, PlayerState, RepeatMode};
use ytm_native_audio::resolver::{ResolveRequest, StreamAudio};
use ytm_native_audio::{
    NativeAudioBackend, NativeAudioConfig, NativeAudioError, OutputConfig, PolitenessConfig,
    ResolutionError, ResolvedStream, StreamResolver,
};
use ytm_state::StateStore;
use ytm_store::{SettingsStore, StorePaths};
use ytm_ui::route::LoadState;
use ytm_ui::{ContentState, Route, UiAction, UiEvent, ViewModel};

const WAIT: Duration = Duration::from_secs(6);
const TONE: &[u8] = include_bytes!("../../ytm-native-audio/tests/fixtures/tone_1s.webm");
const PLAYLIST: &str = "PLdemo_evening";
const UNPLAYABLE: &str = "demo_track_27";

/// Serves the one-second tone, but only once the test lets a song end.
struct Media {
    address: SocketAddr,
    releases: Arc<Mutex<HashMap<String, u64>>>,
}

impl Media {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let releases: Arc<Mutex<HashMap<String, u64>>> = Arc::default();
        let seen = Arc::clone(&releases);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let releases = Arc::clone(&seen);
                std::thread::spawn(move || serve(stream, &releases));
            }
        });
        Self { address, releases }
    }

    /// Lets the requests now waiting for `id` through.
    fn release(&self, id: &str) {
        *self.releases.lock().unwrap().entry(id.to_owned()).or_default() += 1;
    }
}

fn serve(mut stream: TcpStream, releases: &Mutex<HashMap<String, u64>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let (mut first, mut line, mut start) = (String::new(), String::new(), 0usize);
    if reader.read_line(&mut first).is_err() {
        return;
    }
    while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
        let lower = line.to_ascii_lowercase();
        if let Some(range) = lower.strip_prefix("range: bytes=") {
            start = range.split('-').next().and_then(|v| v.parse().ok()).unwrap_or(0);
        }
        line.clear();
    }
    let id = first.split(' ').nth(1).unwrap_or("/").trim_start_matches('/').to_owned();
    let count = || releases.lock().unwrap().get(&id).copied().unwrap_or(0);
    let before = count();
    let body = &TONE[start.min(TONE.len() - 1)..];
    let header = format!(
        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        TONE.len() - 1,
        TONE.len(),
        body.len()
    );
    if stream.write_all(header.as_bytes()).is_err() {
        return;
    }
    // A byte now and then keeps the request alive until the song is let end.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut sent = 0;
    while count() == before && Instant::now() < deadline && sent < 40.min(body.len()) {
        if stream.write_all(&body[sent..=sent]).is_err() {
            return;
        }
        sent += 1;
        std::thread::sleep(Duration::from_millis(500));
    }
    let _ = stream.write_all(&body[sent..]);
}

struct Resolver(SocketAddr);

impl StreamResolver for Resolver {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        if request.video_id == UNPLAYABLE {
            return Err(NativeAudioError::Resolution(ResolutionError::AgeRestricted {
                reason: "age".to_owned(),
            }));
        }
        Ok(ResolvedStream {
            video_id: request.video_id.clone(),
            url: format!("http://{}/{}", self.0, request.video_id),
            itag: 251,
            mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
            codec: ytm_native_audio::resolver::AudioCodec::Opus,
            bitrate_bps: None,
            content_length: Some(TONE.len() as u64),
            duration_ms: Some(1000),
            client_label: "test",
            user_agent: "test".to_owned(),
            signed_in: false,
            obtained_at: Instant::now(),
            audio: StreamAudio::default(),
            is_live: false,
            hls: false,
        })
    }
}

struct Rig {
    dir: TempDir,
    channel: UiChannel,
    controller: Controller,
    player: Arc<ytm_app::Player>,
    media: Media,
    vm: ViewModel,
    toasts: Vec<String>,
}

impl Rig {
    fn new(name: &str, resume: Option<&[u8]>) -> Self {
        let dir = TempDir::new(name);
        if let Some(bytes) = resume {
            std::fs::write(dir.path().join("resume.json"), bytes).expect("seed resume");
        }
        let media = Media::start();
        let store = SettingsStore::load(StorePaths::from_user_data(dir.path())).expect("settings");
        let state = StateStore::load(store.clone());
        let channel = UiChannel::new();
        let lifecycle = Arc::new(Lifecycle::new(LifecycleConfig {
            store: store.clone(),
            state: state.clone(),
            backend: Arc::new(RecordingWindowBackend::new()),
            channel: channel.clone(),
            start_hidden: false,
            app_version: ytm_store::DEFAULT_APP_VERSION.to_string(),
        }));
        let api = TestApi::new();
        let address = media.address;
        let player = ytm_app::Player::build(Some(channel.clone()), move |_| {
            let config = NativeAudioConfig {
                output: OutputConfig::Null,
                politeness: PolitenessConfig::for_tests(),
                allow_insecure_loopback_tests: true,
                api: Some(Arc::new(ytm_api::DemoApi::new())),
                ..NativeAudioConfig::default()
            };
            Arc::new(NativeAudioBackend::with_resolver(config, Arc::new(Resolver(address))))
        });
        // The songs the playlist page recommends: none of the queue's.
        let recommended = block_on(recommended_songs(&api));
        *api.recommended.lock().unwrap() = recommended;
        let controller = Controller::new(ControllerConfig {
            api: api.clone(),
            backend: player.clone() as Arc<dyn PlayerBackend>,
            store,
            state,
            session_sink: RecordingSink::with_api(&api),
            host: FakeHost::new() as Arc<dyn HostControl>,
            lifecycle,
            channel: channel.clone(),
            runner: Arc::new(ThreadTaskRunner),
            home_cache: None,
            restart_policy: Default::default(),
        });
        if resume.is_some() {
            controller.resume_playback_if_configured();
        }
        Self {
            dir,
            channel,
            controller,
            player,
            media,
            vm: ViewModel::default(),
            toasts: Vec::new(),
        }
    }

    fn pump(&mut self) {
        for event in self.channel.drain() {
            if let UiEvent::Toast(toast) = &event {
                self.toasts.push(toast.message.clone());
            }
            self.vm.apply_event(event);
        }
    }

    fn act(&mut self, action: UiAction) {
        self.pump();
        self.controller.perform(&mut self.vm, action);
    }

    fn page(&self) -> Option<&ytm_api::QueuePage> {
        match &self.vm.content {
            ContentState::Queue(LoadState::Ready(page)) => Some(page),
            _ => None,
        }
    }

    fn engine(&self) -> PlayerState {
        self.player.state()
    }

    fn playing(&self) -> String {
        self.engine().track.map(|track| track.id).unwrap_or_default()
    }

    fn rows(&self) -> Vec<String> {
        self.page()
            .map(|page| page.up_next.iter().map(|e| e.track.video_id.clone()).collect())
            .unwrap_or_default()
    }

    fn recommended(&self) -> Vec<String> {
        self.page()
            .map(|page| page.recommendations.iter().map(|t| t.video_id.clone()).collect())
            .unwrap_or_default()
    }

    /// The engine's songs after the current one.
    fn tail(&self) -> Vec<String> {
        let Some(queue) = self.engine().queue else { return Vec::new() };
        queue
            .items
            .iter()
            .chain(&queue.automix_items)
            .skip(queue.selected_item_index + 1)
            .map(|item| item.video_id.clone())
            .collect()
    }

    /// Waits until `current` plays and card, player bar, engine and list agree.
    #[track_caller]
    fn check(&mut self, step: &str, current: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            self.pump();
            let bar = self.vm.player.state.track.as_ref().map(|t| t.id.clone()).unwrap_or_default();
            let card = self
                .page()
                .and_then(|page| page.current.as_ref())
                .map(|track| track.video_id.clone())
                .unwrap_or_default();
            let (engine, rows, tail) = (self.playing(), self.rows(), self.tail());
            let recommended = self.recommended();
            let repeated = recommended.iter().any(|id| rows.contains(id) || *id == engine);
            let unique = recommended.iter().collect::<HashSet<_>>().len() == recommended.len();
            if engine == current
                && bar == engine
                && card == engine
                && rows == tail
                && !repeated
                && unique
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{step}: expected {current}\nengine={engine} bar={bar} card={card}\n\
                 rows={rows:?}\ntail={tail:?}\nrecommended={recommended:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Lets the playing song end.
    fn end_song(&mut self) {
        let id = self.playing();
        // Its media request has to be waiting before it can be let through.
        std::thread::sleep(Duration::from_millis(250));
        self.media.release(&id);
    }

    /// Removes every queued row, also radio pages that arrive late.
    fn empty_queue(&mut self) {
        let mut quiet = Instant::now();
        let deadline = Instant::now() + WAIT;
        while quiet.elapsed() < Duration::from_millis(500) {
            assert!(Instant::now() < deadline, "the queue never emptied: {:?}", self.rows());
            self.pump();
            let count = self.rows().len();
            if count > 0 {
                self.act(UiAction::QueueRemove { index: 0 });
                assert!(wait_until(WAIT, || {
                    self.pump();
                    self.rows().len() != count
                }));
                quiet = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Opens the playlist page, plays it and goes to the queue page.
    fn play_playlist(&mut self) -> String {
        self.act(UiAction::Navigate(Route::Playlist { id: PLAYLIST.to_owned() }));
        assert!(wait_until(WAIT, || {
            self.pump();
            matches!(self.vm.content, ContentState::Playlist { load: LoadState::Ready(_), .. })
        }));
        self.act(UiAction::PlayPlaylist { playlist_id: PLAYLIST.to_owned() });
        assert!(wait_until(WAIT, || self.tail().len() > 3), "no queue: {:?}", self.tail());
        self.act(UiAction::Navigate(Route::Queue));
        let current = self.playing();
        self.check("play from a playlist", &current);
        current
    }

    fn click(&mut self, row: usize) -> String {
        let mut listed = self.rows();
        listed.extend(self.recommended());
        let video_id = listed[row].clone();
        self.act(UiAction::PlayTrack {
            video_id: video_id.clone(),
            playlist_id: None,
            queue_index: Some(row),
            as_video: false,
        });
        video_id
    }

    fn play_next(&mut self, video_id: &str) {
        self.act(UiAction::PlayNext { video_id: video_id.to_owned(), queue_index: None });
        let wanted = video_id.to_owned();
        assert!(wait_until(WAIT, || self.tail().first() == Some(&wanted)), "not next");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = block_on(self.player.shutdown());
    }
}

async fn recommended_songs(api: &TestApi) -> Vec<ytm_api::Track> {
    use ytm_api::MusicApi as _;
    let cancel = ytm_api::Cancellation::new();
    let page = api.inner.playlist("PLdemo_roadtrip", None, &cancel).await.expect("playlist");
    let own = api.inner.playlist(PLAYLIST, None, &cancel).await.expect("playlist");
    let queue = api.inner.queue(None, Some(PLAYLIST), None, &cancel).await.expect("queue");
    let mut taken: HashSet<String> = own.tracks.iter().map(|t| t.video_id.clone()).collect();
    taken.extend(queue.up_next.iter().map(|e| e.track.video_id.clone()));
    taken.extend(queue.current.iter().map(|t| t.video_id.clone()));
    let picked: Vec<_> = page
        .tracks
        .into_iter()
        .filter(|track| {
            !taken.contains(&track.video_id)
                && !["demo_track_20", "demo_track_24", "demo_track_30", UNPLAYABLE]
                    .contains(&track.video_id.as_str())
        })
        .take(3)
        .collect();
    assert_eq!(picked.len(), 3, "demo data for recommendations");
    picked
}

#[test]
fn the_owners_steps() {
    let mut rig = Rig::new("queue-replay", None);
    rig.play_playlist();
    let playing = rig.playing();

    rig.act(UiAction::ClearQueue);
    assert!(wait_until(WAIT, || rig.tail().is_empty()));
    rig.check("clear queue", &playing);

    // Play next from a song menu, from a Home card and from an album.
    for id in ["demo_track_20", "demo_track_24", "demo_track_30"] {
        rig.play_next(id);
        rig.check("play next", &playing);
    }
    assert_eq!(rig.rows(), ["demo_track_30", "demo_track_24", "demo_track_20"]);

    rig.end_song();
    rig.check("the song ended", "demo_track_30");
    rig.act(UiAction::Next);
    rig.check("next", "demo_track_24");
    let clicked = rig.click(0);
    rig.check("click a row", &clicked);
    assert!(rig.rows().is_empty());
}

#[test]
fn rows_and_recommendations_play_in_the_order_shown() {
    let mut rig = Rig::new("queue-order", None);
    rig.play_playlist();
    let recommended = rig.recommended();
    assert_eq!(recommended.len(), 3);
    let rows = rig.rows();

    let clicked = rig.click(2);
    rig.check("click the third row", &clicked);
    // The radio's next page may arrive and go behind them.
    assert!(rig.rows().starts_with(&rows[3..]), "{:?}", rig.rows());

    let row = rig.rows().len();
    let clicked = rig.click(row);
    assert_eq!(clicked, recommended[0]);
    rig.check("click a recommendation", &recommended[0]);
    let passed = &rows[3..];
    assert!(
        rig.rows().iter().all(|id| !passed.contains(id)),
        "the songs before it are passed over"
    );

    // With nothing queued the first recommendation shown comes next.
    rig.empty_queue();
    let shown = rig.recommended();
    rig.act(UiAction::Next);
    rig.check("next at the end of the queue", &shown[0]);
    rig.empty_queue();
    let shown = rig.recommended();
    rig.end_song();
    rig.check("the end of the queue", &shown[0]);
}

#[test]
fn shuffle_repeat_remove_and_drag() {
    let mut rig = Rig::new("queue-modes", None);
    let first = rig.play_playlist();

    rig.act(UiAction::ToggleShuffle);
    assert!(wait_until(WAIT, || rig.engine().queue.is_some_and(|q| q.shuffle_enabled)));
    rig.check("shuffle", &first);
    let rows = rig.rows();
    rig.act(UiAction::Next);
    rig.check("next while shuffled", &rows[0]);

    let rows = rig.rows();
    rig.act(UiAction::QueueRemove { index: 0 });
    assert!(wait_until(WAIT, || rig.tail().len() == rows.len() - 1));
    rig.check("remove a row", &rig.playing());
    assert_eq!(rig.rows(), rows[1..]);

    let mut rows = rig.rows();
    rig.act(UiAction::QueueMove { from_index: 3, to_index: 0 });
    let moved = rows.remove(3);
    rows.insert(0, moved);
    assert!(wait_until(WAIT, || rig.tail() == rows));
    rig.check("drag a row", &rig.playing());
    rig.end_song();
    rig.check("the dragged song is next", &rows[0]);

    // Repeat all, then one.
    rig.act(UiAction::CycleRepeatMode);
    assert!(wait_until(WAIT, || {
        rig.engine().queue.is_some_and(|q| q.repeat_mode == RepeatMode::All)
    }));
    let rows = rig.rows();
    rig.end_song();
    rig.check("repeat all", &rows[0]);
    rig.act(UiAction::CycleRepeatMode);
    assert!(wait_until(WAIT, || {
        rig.engine().queue.is_some_and(|q| q.repeat_mode == RepeatMode::One)
    }));
    let same = rig.playing();
    rig.end_song();
    std::thread::sleep(Duration::from_millis(1500));
    rig.check("repeat one", &same);
    let rows = rig.rows();
    rig.act(UiAction::Next);
    rig.check("next under repeat one", &rows[0]);
}

#[test]
fn a_restored_queue() {
    let resume = {
        let mut rig = Rig::new("queue-before-restart", None);
        rig.play_playlist();
        rig.act(UiAction::Pause);
        let path = rig.dir.path().join("resume.json");
        let wanted = rig.tail();
        let mut saved = Vec::new();
        assert!(wait_until(WAIT, || {
            saved = std::fs::read(&path).unwrap_or_default();
            let text = String::from_utf8_lossy(&saved);
            wanted.iter().all(|id| text.contains(id.as_str()))
        }));
        saved
    };
    let mut rig = Rig::new("queue-after-restart", Some(&resume));
    rig.act(UiAction::Navigate(Route::Queue));
    assert!(wait_until(WAIT, || {
        rig.pump();
        rig.rows().len() > 3
    }));
    let rows = rig.rows();
    let clicked = rig.click(1);
    rig.check("click a restored row", &clicked);
    assert_eq!(rig.rows(), rows[2..]);
    rig.act(UiAction::Next);
    rig.check("next after restart", &rows[2]);
}

#[test]
fn a_row_that_cannot_play_is_said_and_passed_over() {
    let mut rig = Rig::new("queue-unplayable", None);
    let first = rig.play_playlist();
    rig.act(UiAction::ClearQueue);
    assert!(wait_until(WAIT, || rig.tail().is_empty()));
    rig.check("clear", &first);
    rig.play_next("demo_track_20");
    rig.play_next(UNPLAYABLE);
    rig.toasts.clear();
    rig.act(UiAction::Next);
    rig.check("past the unplayable row", "demo_track_20");
    assert!(!rig.toasts.is_empty(), "the failure was not said");
}
