//! The playback engine: worker thread, queue, resolution, streaming, decoding,
//! output and fallback. Implements the behaviour behind
//! [`crate::backend::NativeAudioBackend`] (`ytm_core::PlayerBackend`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ytm_api::testing::block_on;
use ytm_api::{Cancellation, MusicApi, Session};
use ytm_core::bus::EventBus;
use ytm_core::command::Command;
use ytm_core::event::{Event, PlaybackSignal};
use ytm_core::models::{
    Album, LikeStatus, PlayerState, Queue, QueueItem, RepeatMode, Thumbnail, Track, VideoState,
};
use ytm_core::speed::{DEFAULT_PLAYBACK_SPEED, clamp_playback_speed};
use ytm_core::volume::volume_gain;

use crate::config::{AccountMode, NativeAudioConfig, OutputConfig, PolitenessConfig};
use crate::decode::StreamDecoder;
use crate::error::{NativeAudioError, ResolutionError};
use crate::fallback::FallbackController;
use crate::hls::HlsSource;
use crate::http::{Http, with_cancel_token};
use crate::metrics::{MetricsSnapshot, PlaybackMetrics};
use crate::player::{self, Advance, NextSlot, PreparedPlayback};
use crate::quality::QualityPreference;
use crate::resolver::as_click;
use crate::resolver::{
    AudioCodec, InnerTubeResolver, ResolveRequest, ResolvedStream, StreamResolver,
    validate_media_url,
};
use crate::sink::Gain;
use crate::source::{RangedSource, take_stream_failure};
use crate::transition::{Mode, TransitionSetting};
use crate::upgrade::Candidate;
use ytm_api::model::PageToken;

/// Seeks closer together than this are a burst: only the last one is made.
const SEEK_SETTLE: Duration = Duration::from_millis(250);
/// How long after a burst nothing is prepared ahead.
const SEEK_HOLD: Duration = Duration::from_secs(2);
/// A longer wait than this is not sat out: the song pauses instead.
pub(crate) const LONGEST_WAIT: Duration = Duration::from_secs(30);
const SEEK_NONE: u64 = u64::MAX;
/// The next page is fetched when this few songs follow the current one.
const EXTEND_WHEN_LEFT: usize = 5;
/// The preload timer looks again at least this often.
const TIMER_LONGEST: Duration = Duration::from_secs(30);
/// Where an endless radio stops growing.
const MAX_QUEUE: usize = 1000;
struct AccountRuntime {
    mode: AccountMode,
    session: Option<Session>,
}

/// Shared state visible to the backend and the playback thread.
pub struct Shared {
    resolver: Arc<dyn StreamResolver>,
    http: Http,
    account: RwLock<AccountRuntime>,
    pub(crate) output: OutputConfig,
    politeness: PolitenessConfig,
    allow_loopback: bool,
    state: Mutex<PlayerState>,
    /// Videos known to be podcast episodes, with the show's name.
    episodes: Mutex<HashMap<String, String>>,
    events: EventBus<Event>,
    metrics: Arc<PlaybackMetrics>,
    control: Mutex<Option<Arc<PlaybackControl>>>,
    notice: Mutex<Option<String>>,
    last_error: Mutex<Option<NativeAudioError>>,
    fallback: Mutex<FallbackController>,
    preloaded: Mutex<Option<String>>,
    next: Mutex<NextSlot>,
    /// A better stream ready for the song playing.
    upgrade: Mutex<Option<Candidate>>,
    transition: RwLock<TransitionSetting>,
    /// Rate of the output device last opened, for decoding ahead.
    output_rate: AtomicU32,
    /// Playback speed as f32 bits (clamped to 0.5–2.0 when read).
    speed: AtomicU32,
    api: Option<Arc<dyn MusicApi>>,
    prefer_album_versions: AtomicBool,
    quality: RwLock<QualityPreference>,
    now_playing: Mutex<Option<NowPlayingAudio>>,
    gapless_switches: AtomicU64,
    /// The song should play but the position stands still.
    stalled: AtomicBool,
    /// Commands taken so far, which start the wait for a stall over.
    commands: AtomicU64,
    started: AtomicBool,
    generation: AtomicU64,
    /// The song being prepared ahead of a click, and its answer.
    hint: Mutex<Option<Hint>>,
    hint_done: std::sync::Condvar,
}

/// A song asked for before it was clicked.
struct Hint {
    /// From the same counter as [`ResolveJob`]s: a late answer of an earlier
    /// preparation is not this one's.
    id: u64,
    video_id: String,
    /// `None` while asking; `Some(None)` when that gave nothing.
    answer: Option<Option<ResolvedStream>>,
}

/// A press prepares at most this often, a resting pointer at most every
/// [`HOVER_SPACING`].
const HINT_SPACING: Duration = Duration::from_secs(2);
const HOVER_SPACING: Duration = Duration::from_secs(5);
/// After this many songs prepared for a resting pointer with no click between,
/// resting asks nothing until the next click.
const HOVER_UNUSED_LIMIT: u32 = 3;

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("account_mode", &self.account_mode())
            .field("started", &self.started.load(Ordering::Relaxed))
            .finish()
    }
}

impl Shared {
    fn hint(&self) -> std::sync::MutexGuard<'_, Option<Hint>> {
        self.hint.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The answer of a preparation of `video_id`, waiting while it is asked.
    fn await_hint(&self, video_id: &str, cancel: &AtomicBool) -> Option<ResolvedStream> {
        let mut hint = self.hint();
        loop {
            let slot = hint.as_ref().filter(|slot| slot.video_id == video_id)?;
            if let Some(answer) = &slot.answer {
                // As for a song played lately: nothing old, of another
                // quality, or asked without the account that is there now.
                return answer.clone().filter(|stream| {
                    stream.audio.preference == self.quality()
                        && stream.obtained_at.elapsed() < self.politeness.preload_ttl
                        && !self.resolver.lacks_account(stream)
                });
            }
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            hint = self
                .hint_done
                .wait_timeout(hint, Duration::from_millis(20))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    fn account_mode(&self) -> AccountMode {
        self.account.read().unwrap_or_else(|p| p.into_inner()).mode
    }

    fn resolve_request(&self, video_id: &str) -> ResolveRequest {
        let runtime = self.account.read().unwrap_or_else(|p| p.into_inner());
        ResolveRequest {
            video_id: video_id.to_owned(),
            mode: runtime.mode,
            session: if runtime.mode == AccountMode::Session {
                runtime.session.clone()
            } else {
                None
            },
            cancel: None,
            quality: self.quality(),
        }
    }

    fn quality(&self) -> QualityPreference {
        *self.quality.read().unwrap_or_else(|p| p.into_inner())
    }

    fn set_now_playing(&self, stream: Option<&ResolvedStream>) {
        *self.now_playing.lock().unwrap_or_else(|p| p.into_inner()) =
            stream.map(NowPlayingAudio::from_stream);
    }

    pub(crate) fn metrics(&self) -> &PlaybackMetrics {
        &self.metrics
    }

    pub(crate) fn next_slot(&self) -> std::sync::MutexGuard<'_, NextSlot> {
        self.next.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn preload_delay(&self) -> Duration {
        self.politeness.preload_delay
    }

    pub(crate) fn allow_loopback(&self) -> bool {
        self.allow_loopback
    }

    pub(crate) fn output_rate(&self) -> u32 {
        self.output_rate.load(Ordering::Relaxed)
    }

    pub(crate) fn speed(&self) -> f32 {
        clamp_playback_speed(f32::from_bits(self.speed.load(Ordering::Relaxed)))
    }

    pub(crate) fn set_speed(&self, speed: f32) {
        self.speed.store(clamp_playback_speed(speed).to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn upgrade_stream(
        &self,
        video_id: &str,
        cancel: &Arc<AtomicBool>,
    ) -> Option<ResolvedStream> {
        self.resolver.upgrade(video_id, cancel)
    }

    /// As for a prepared next song: an address the media server refuses is told.
    pub(crate) fn upgrade_failed(&self, video_id: &str, error: &NativeAudioError) {
        if matches!(error, NativeAudioError::StreamRejected { status: 403 | 410, .. }) {
            self.resolver.media_refused(video_id);
        }
    }

    pub(crate) fn upgrade_slot(&self) -> std::sync::MutexGuard<'_, Option<Candidate>> {
        self.upgrade.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn offer_upgrade(&self, candidate: Candidate) {
        let mut slot = self.upgrade_slot();
        if !candidate.cancel.load(Ordering::Relaxed) {
            *slot = Some(candidate);
        }
    }

    /// Says on the "Now playing" line that the better stream is on its way.
    pub(crate) fn set_preparing(&self, playing: &ResolvedStream, on: bool, cancel: &AtomicBool) {
        {
            let mut now = self.now_playing.lock().unwrap_or_else(|p| p.into_inner());
            // The worker cancels before it writes the next song's line.
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let mut line = NowPlayingAudio::from_stream(playing);
            if on {
                line.note = Some("Preparing Premium…".to_owned());
            }
            *now = Some(line);
        }
        self.publish_state();
    }

    pub(crate) fn transition(&self) -> TransitionSetting {
        *self.transition.read().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn set_output_rate(&self, rate: u32) {
        self.output_rate.store(rate, Ordering::Relaxed);
    }

    /// Remembers that `video_id` is an episode. A known show name is kept.
    fn note_episode(&self, video_id: &str, show: &str) {
        let mut episodes = self.episodes.lock().unwrap_or_else(|p| p.into_inner());
        if episodes.len() >= KNOWN_EPISODES && !episodes.contains_key(video_id) {
            episodes.clear();
        }
        let known = episodes.entry(video_id.to_owned()).or_default();
        if !show.is_empty() {
            show.clone_into(known);
        }
        self.resolver.episode(video_id);
    }

    /// Flags the episodes in `state`; their artist line is the show's name.
    fn mark_episodes(&self, state: &mut PlayerState) {
        let episodes = self.episodes.lock().unwrap_or_else(|p| p.into_inner());
        if episodes.is_empty() {
            return;
        }
        let mark = |id: &str, author: &mut String, podcast: &mut Option<String>| {
            if let Some(show) = episodes.get(id) {
                if !show.is_empty() {
                    author.clone_from(show);
                }
                *podcast = Some(show.clone());
            }
        };
        if let Some(track) = state.track.as_mut() {
            mark(&track.id, &mut track.author, &mut track.podcast);
        }
        if let Some(queue) = state.queue.as_mut() {
            for item in queue.items.iter_mut().chain(queue.automix_items.iter_mut()) {
                mark(&item.video_id, &mut item.author, &mut item.podcast);
            }
        }
    }

    pub(crate) fn publish_state(&self) {
        let mut snapshot = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.mark_episodes(&mut state);
            state.clone()
        };
        if snapshot.track.is_some() {
            snapshot.video_progress = self.metrics.position_ms() as f64 / 1000.0;
        }
        crate::stall::present(&mut snapshot, self.stalled.load(Ordering::SeqCst));
        self.events.publish(&Event::PlayerState(Box::new(snapshot)));
    }

    /// Tells the app the queue ran out, so discovery can add recommendations.
    fn publish_end_of_queue(&self) {
        self.events.publish(&Event::PlaybackSignal(PlaybackSignal::EndOfQueue));
    }

    fn set_notice(&self, notice: Option<String>) {
        *self.notice.lock().unwrap_or_else(|p| p.into_inner()) = notice;
    }

    fn set_last_error(&self, error: Option<NativeAudioError>) {
        *self.last_error.lock().unwrap_or_else(|p| p.into_inner()) = error;
    }
}

/// What is really being played.
#[derive(Debug, Clone, PartialEq)]
pub struct NowPlayingAudio {
    /// Codec of the stream.
    pub codec: AudioCodec,
    /// Average bitrate in kbps, if given.
    pub kbps: Option<u32>,
    /// Sample rate of the stream in Hz.
    pub sample_rate: u32,
    /// The preference in force when the stream was chosen.
    pub preference: QualityPreference,
    /// Why the wish could not be met, in one line.
    pub note: Option<String>,
}

impl NowPlayingAudio {
    fn from_stream(stream: &ResolvedStream) -> Self {
        let default_rate = match stream.codec {
            AudioCodec::Opus => 48_000,
            AudioCodec::Aac => 44_100,
        };
        Self {
            codec: stream.codec,
            kbps: stream.bitrate_bps.map(|bps| (bps.saturating_add(500) / 1000) as u32),
            sample_rate: stream.audio.sample_rate.unwrap_or(default_rate),
            preference: stream.audio.preference,
            note: stream.audio.note.clone(),
        }
    }

    /// For example `Opus · 141 kbps · 48 kHz`.
    pub fn summary(&self) -> String {
        let codec = match self.codec {
            AudioCodec::Opus => "Opus",
            AudioCodec::Aac => "AAC",
        };
        let bitrate = self.kbps.map(|kbps| format!(" · {kbps} kbps")).unwrap_or_default();
        let khz = f64::from(self.sample_rate) / 1000.0;
        format!("{codec}{bitrate} · {khz} kHz")
    }
}

/// Controls the currently running playback thread.
pub struct PlaybackControl {
    stop: Arc<AtomicBool>,
    paused: AtomicBool,
    volume: AtomicU8,
    muted: AtomicBool,
    /// The two above as one factor, read by the output device.
    gain: Arc<Gain>,
    seek_ms: AtomicU64,
    /// When a seek was last asked for, and whether another had just before.
    last_seek: Mutex<(Option<Instant>, bool)>,
    pause_lock: Mutex<()>,
    pause_cv: Condvar,
    /// The playback thread, woken from its sleep by every control.
    player: Mutex<Option<std::thread::Thread>>,
    /// The preload timer, which sleeps long and is woken likewise.
    timer: Mutex<Option<std::thread::Thread>>,
    /// Media reads of tracks joined onto this one; stopped with it.
    also_stop: Mutex<Vec<Arc<AtomicBool>>>,
    /// The last [`Advance`] the worker has applied.
    acknowledged: AtomicU64,
}

impl PlaybackControl {
    fn new(volume: u8, muted: bool, stop: Arc<AtomicBool>) -> Self {
        Self {
            stop,
            paused: AtomicBool::new(false),
            volume: AtomicU8::new(volume.min(100)),
            muted: AtomicBool::new(muted),
            gain: Arc::new(Gain::new(if muted { 0.0 } else { volume_gain(volume) })),
            seek_ms: AtomicU64::new(SEEK_NONE),
            last_seek: Mutex::default(),

            pause_lock: Mutex::new(()),
            pause_cv: Condvar::new(),
            player: Mutex::default(),
            timer: Mutex::default(),
            also_stop: Mutex::new(Vec::new()),
            acknowledged: AtomicU64::new(0),
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn stop_all(&self) {
        let others = self.also_stop.lock().unwrap_or_else(|p| p.into_inner());
        self.stop.store(true, Ordering::Relaxed);
        for flag in others.iter() {
            flag.store(true, Ordering::Relaxed);
        }
        drop(others);
        self.wake();
    }

    pub(crate) fn also_stop(&self, flag: Arc<AtomicBool>) {
        let mut others = self.also_stop.lock().unwrap_or_else(|p| p.into_inner());
        if self.stopped() {
            flag.store(true, Ordering::Relaxed);
        }
        // The previous track's flag is no longer needed.
        if others.len() > 1 {
            others.remove(0);
        }
        others.push(flag);
    }

    pub(crate) fn gain(&self) -> Arc<Gain> {
        Arc::clone(&self.gain)
    }

    pub(crate) fn volume_gain(&self) -> f32 {
        self.gain.get()
    }

    pub(crate) fn acknowledged(&self) -> u64 {
        self.acknowledged.load(Ordering::Acquire)
    }

    pub(crate) fn wait_while_paused(&self) {
        let guard = self.pause_lock.lock().unwrap_or_else(|p| p.into_inner());
        // Every control notifies under this lock; the timeout covers a burst of
        // seeks settling and, rarely, a flag set from elsewhere.
        let settling = self.seek_pending();
        let _ = self
            .pause_cv
            .wait_timeout_while(
                guard,
                Duration::from_millis(if settling { 20 } else { 5_000 }),
                |()| !self.stopped() && self.is_paused() && (settling || !self.seek_pending()),
            )
            .unwrap_or_else(|p| p.into_inner());
    }

    /// Names the thread that [`Self::wake`] wakes.
    pub(crate) fn set_player(&self) {
        *self.player.lock().unwrap_or_else(|p| p.into_inner()) = Some(std::thread::current());
    }

    /// Names the calling thread as the preload timer; one replaced is woken, to
    /// see that it is no longer wanted.
    fn set_timer(&self) {
        let now = std::thread::current();
        let old = self.timer.lock().unwrap_or_else(|p| p.into_inner()).replace(now.clone());
        if let Some(old) = old.filter(|old| old.id() != now.id()) {
            old.unpark();
        }
    }

    pub(crate) fn wake_timer(&self) {
        if let Some(timer) = self.timer.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            timer.unpark();
        }
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        self.wake();
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    fn request_seek(&self, ms: u64) {
        {
            let mut last = self.last_seek.lock().unwrap_or_else(|p| p.into_inner());
            let burst = last.0.is_some_and(|at| at.elapsed() < SEEK_SETTLE);
            *last = (Some(Instant::now()), burst);
        }
        self.seek_ms.store(ms, Ordering::Relaxed);
        self.wake();
    }

    /// A seek waits, possibly for a burst of them to end.
    pub(crate) fn seek_pending(&self) -> bool {
        self.seek_ms.load(Ordering::Relaxed) != SEEK_NONE
    }

    /// A seek is due: one alone at once, of a burst only the last, once no more
    /// have come for [`SEEK_SETTLE`].
    pub(crate) fn has_seek(&self) -> bool {
        let (at, burst) = *self.last_seek.lock().unwrap_or_else(|p| p.into_inner());
        self.seek_pending() && (!burst || at.is_none_or(|at| at.elapsed() >= SEEK_SETTLE))
    }

    pub(crate) fn take_seek(&self) -> Option<u64> {
        if !self.has_seek() {
            return None;
        }
        let value = self.seek_ms.swap(SEEK_NONE, Ordering::Relaxed);
        if value == SEEK_NONE { None } else { Some(value) }
    }

    /// Whether seeks are coming in quick succession.
    pub(crate) fn seeking(&self) -> bool {
        let (at, burst) = *self.last_seek.lock().unwrap_or_else(|p| p.into_inner());
        burst && at.is_some_and(|at| at.elapsed() < SEEK_HOLD)
    }

    fn set_volume(&self, volume: u8) {
        self.volume.store(volume.min(100), Ordering::Relaxed);
        self.update_gain();
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
        self.update_gain();
    }

    fn update_gain(&self) {
        let gain = if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            volume_gain(self.volume.load(Ordering::Relaxed))
        };
        self.gain.set(gain);
    }

    pub(crate) fn wake(&self) {
        {
            let _guard = self.pause_lock.lock().unwrap_or_else(|p| p.into_inner());
            self.pause_cv.notify_all();
        }
        if let Some(player) = self.player.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            player.unpark();
        }
        self.wake_timer();
    }
}

enum Msg {
    Command(Command),
    Resolved {
        job: u64,
        generation: u64,
        video_id: String,
        result: Result<ResolvedStream, NativeAudioError>,
        api_queue: Box<ApiQueue>,
    },
    Preloaded {
        job: u64,
        generation: u64,
        video_id: String,
        result: Result<PreparedPlayback, NativeAudioError>,
    },
    PreloadDue {
        generation: u64,
    },
    Upgraded {
        session: u64,
        stream: Box<ResolvedStream>,
    },
    Advanced {
        session: u64,
        advance: Box<Advance>,
    },
    MoreQueue {
        epoch: u64,
        items: Vec<QueueItem>,
        tracks: Vec<ytm_api::Track>,
        next: Option<PageToken>,
    },
    PlaybackEnded {
        session: u64,
    },
    PlaybackError {
        session: u64,
        error: NativeAudioError,
    },
    Suspend,
    Resume,
    AccountChanged,
    Halt,
    /// A bot check, warning or block met by a request nothing was waiting for.
    BackgroundStop(ResolutionError),
    ClearBlock,
    SessionInvalidated,
    /// The pointer rests or is pressed on a song: ask for it ahead of the click.
    Prepare {
        video_id: String,
        hover: bool,
    },
    Prepared {
        id: u64,
        result: Result<ResolvedStream, NativeAudioError>,
    },
    QualityChanged,
    AccountStream {
        video_id: String,
        result: Result<ResolvedStream, NativeAudioError>,
    },
    ApplyQuality,
    RestoreSession {
        snapshot: Box<PlayerState>,
        ack: Option<Sender<()>>,
    },
    Shutdown,
}

struct CurrentPlayback {
    control: Arc<PlaybackControl>,
    handle: Option<JoinHandle<()>>,
    /// The generation this thread was started in; it keeps it across joins.
    session: u64,
}

/// What the answer of a [`ResolveJob`] is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobPurpose {
    /// The song wanted now.
    Load,
    /// The next song, prepared ahead.
    Preload,
    /// Prepared ahead, and chosen while that was under way: it plays when ready.
    Claimed,
}

/// Whether the system is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sleep {
    Awake,
    /// Suspending or suspended: nothing sounds. `resume`: go on at the wake.
    Asleep {
        resume: bool,
    },
}

struct ResolveJob {
    /// Told apart from every other job, also from a replaced one for the same
    /// song, whose answer may still come.
    id: u64,
    purpose: JobPurpose,
    video_id: String,
    /// Whether this job also fetches the queue of a newly chosen track.
    fetch_queue: bool,
    cancel: Arc<AtomicBool>,
}

struct Worker {
    shared: Arc<Shared>,
    tx: Sender<Msg>,
    queue: Vec<QueueItem>,
    automix_items: Vec<QueueItem>,
    current_index: usize,
    playlist_id: Option<String>,
    repeat_mode: RepeatMode,
    shuffle_enabled: bool,
    queue_autoplay: bool,
    queue_is_generating: bool,
    queue_is_infinite: bool,
    restore_track: Option<Track>,
    generation: u64,
    current: Option<CurrentPlayback>,
    current_stream: Option<ResolvedStream>,
    resolving: Option<ResolveJob>,
    /// Ids handed to [`ResolveJob`]s.
    jobs: u64,
    /// When the last preparation ahead of a click started.
    last_hint: Option<Instant>,
    /// Preparations for a resting pointer since the last click.
    hovers_unused: u32,
    /// A refusal ends preparing ahead until the app restarts.
    hints_off: bool,
    preload_scheduled_for: Option<u64>,
    /// Next presses made while the queue of the song loading is not here yet.
    queued_skips: usize,
    /// Extra wait before the next resolve (the one retry).
    resolve_delay: Duration,
    /// The generation that has had its retry.
    retried: u64,
    /// Addresses of songs played lately, newest last.
    recent: Vec<ResolvedStream>,
    /// Cancels the quality upgrade of the current song.
    upgrading: Arc<AtomicBool>,
    pending_start_ms: u64,
    pending_seek_while_stopped: bool,
    sleep: Sleep,
    /// The song whose media address was last refused, how often, and when.
    refusals: Option<(String, u32, Instant)>,
    /// A song Play must not ask for before the time the server named.
    hold_off: Option<(String, Instant)>,
    last_resolve_at: Option<Instant>,
    fetch_queue_for_next: bool,
    /// Where the current queue goes on, if YouTube has more of it.
    more: Option<PageToken>,
    /// Changes whenever the queue is replaced, so a late page is dropped.
    queue_epoch: u64,
    extending: bool,
    /// The last thing the user opened as a video; it is never swapped.
    chosen_video: Option<String>,
    /// The next playback thread starts paused (a re-resolve while paused).
    start_paused: bool,
    /// The song asked for again after a sign-in, so it is asked only once.
    account_asked: Option<String>,
    /// Its account stream, used from the next resume or seek.
    account_stream: Option<ResolvedStream>,
    /// Unavailable tracks skipped in a row; bounded by `MAX_SKIPS`.
    consecutive_skips: u8,
    /// Metadata the API has given us, by video id.
    known: HashMap<String, ytm_api::Track>,
}

/// The native audio engine (shared, cheap to wrap in an `Arc`).
pub struct NativeAudioEngine {
    premium: Option<Arc<crate::premium::PremiumResolver>>,
    shared: Arc<Shared>,
    tx: Arc<Mutex<Option<Sender<Msg>>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for NativeAudioEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeAudioEngine").field("shared", &self.shared).finish()
    }
}

impl NativeAudioEngine {
    /// Builds an engine with the production InnerTube resolver unless the config
    /// explicitly selects a loopback test origin.
    pub fn new(config: NativeAudioConfig) -> Self {
        let base: Arc<dyn StreamResolver> = if config.allow_insecure_loopback_tests {
            Arc::new(InnerTubeResolver::new(
                config.api_base_url.clone(),
                true,
                config.politeness.clone(),
            ))
        } else {
            Arc::new(crate::resolver::production_resolver(config.politeness.clone()))
        };
        let premium = crate::premium::production(&config, Arc::clone(&base));
        let route = Arc::new(crate::premium::PremiumRoute(Arc::clone(&premium)));
        premium.set_account(config.session.clone().filter(session_is_confirmed), false);
        let mut engine = Self::with_resolver(config, route);
        engine.attach_premium(premium);
        let preference = *engine.shared.quality.read().unwrap_or_else(|p| p.into_inner());
        engine.set_quality(preference);
        engine
    }

    /// Gives the engine its Premium route, which then obeys the engine's stop.
    #[doc(hidden)]
    pub fn attach_premium(&mut self, premium: Arc<crate::premium::PremiumResolver>) {
        let cell = self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).stop_cell();
        let tx = Arc::clone(&self.tx);
        premium.connect_stop(cell, move |error| {
            if let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                let _ = tx.send(Msg::BackgroundStop(error));
            }
        });
        self.premium = Some(premium);
    }

    /// The Premium status shows a stop or a reset at once.
    fn premium_changed(&self) {
        if let Some(premium) = &self.premium {
            premium.changed();
        }
    }

    /// The Premium quality route (switch and status). `None` with a custom
    /// resolver.
    pub fn premium(&self) -> Option<Arc<crate::premium::PremiumResolver>> {
        self.premium.clone()
    }

    /// Builds an engine with a custom resolver (fixtures/tests).
    pub fn with_resolver(config: NativeAudioConfig, resolver: Arc<dyn StreamResolver>) -> Self {
        let http = Http::new(config.politeness.request_timeout, config.politeness.max_body_bytes);
        let fallback = FallbackController::new(
            config.fallback.clone(),
            config.politeness.fallback_duplicate_window,
        );
        let mut state = PlayerState::default();
        state.volume = 100;
        state.muted = false;
        let shared = Arc::new(Shared {
            resolver,
            http,
            account: RwLock::new(AccountRuntime {
                mode: config.account_mode,
                session: config.session.clone().filter(session_is_confirmed),
            }),
            output: config.output,
            politeness: config.politeness,
            allow_loopback: config.allow_insecure_loopback_tests,
            state: Mutex::new(state),
            episodes: Mutex::default(),
            events: EventBus::new(),
            metrics: Arc::new(PlaybackMetrics::new()),
            control: Mutex::new(None),
            notice: Mutex::new(None),
            last_error: Mutex::new(None),
            fallback: Mutex::new(fallback),
            preloaded: Mutex::new(None),
            hint: Mutex::new(None),
            hint_done: std::sync::Condvar::new(),
            next: Mutex::new(NextSlot::default()),
            upgrade: Mutex::new(None),
            transition: RwLock::new(TransitionSetting::default()),
            output_rate: AtomicU32::new(48_000),
            speed: AtomicU32::new(DEFAULT_PLAYBACK_SPEED.to_bits()),
            api: config.api.clone(),
            prefer_album_versions: AtomicBool::new(true),
            quality: RwLock::new(config.quality),
            now_playing: Mutex::new(None),
            gapless_switches: AtomicU64::new(0),
            stalled: AtomicBool::new(false),
            commands: AtomicU64::new(0),
            started: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        });
        Self { premium: None, shared, tx: Arc::default(), worker: Mutex::new(None) }
    }

    /// Starts the worker thread. Idempotent.
    pub fn start(&self) -> Result<(), NativeAudioError> {
        if self.shared.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        let shared = Arc::clone(&self.shared);
        let worker_tx = tx.clone();
        let handle = std::thread::Builder::new()
            .name("ytm-native-audio".to_owned())
            .spawn(move || {
                let mut worker = Worker {
                    shared,
                    tx: worker_tx,
                    queue: Vec::new(),
                    automix_items: Vec::new(),
                    current_index: 0,
                    playlist_id: None,
                    repeat_mode: RepeatMode::None,
                    shuffle_enabled: false,
                    queue_autoplay: false,
                    queue_is_generating: false,
                    queue_is_infinite: false,
                    restore_track: None,
                    generation: 0,
                    current: None,
                    current_stream: None,
                    resolving: None,
                    jobs: 0,
                    last_hint: None,
                    hovers_unused: 0,
                    hints_off: false,
                    preload_scheduled_for: None,
                    upgrading: Arc::default(),
                    queued_skips: 0,
                    resolve_delay: Duration::ZERO,
                    retried: 0,
                    recent: Vec::new(),
                    pending_start_ms: 0,
                    pending_seek_while_stopped: false,
                    sleep: Sleep::Awake,
                    refusals: None,
                    hold_off: None,
                    last_resolve_at: None,
                    fetch_queue_for_next: false,
                    more: None,
                    queue_epoch: 0,
                    extending: false,
                    chosen_video: None,
                    start_paused: false,
                    account_asked: None,
                    account_stream: None,
                    consecutive_skips: 0,
                    known: HashMap::new(),
                };
                worker.run(rx);
            })
            .map_err(|_| NativeAudioError::Unavailable("native audio worker thread"))?;
        let watched = Arc::downgrade(&self.shared);
        // Without it a stall merely goes unreported.
        let _ = std::thread::Builder::new()
            .name("ytm-native-stall".to_owned())
            .spawn(move || watch_for_stalls(&watched));
        *self.tx.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
        *self.worker.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(())
    }

    /// Stops the worker and playback threads. Idempotent.
    pub fn shutdown(&self) -> Result<(), NativeAudioError> {
        if !self.shared.started.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(tx) = self.tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = tx.send(Msg::Shutdown);
        }
        if let Some(handle) = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = handle.join();
        }
        // Drop the in-memory session as soon as the engine is shut down.
        self.shared.account.write().unwrap_or_else(|p| p.into_inner()).session = None;
        Ok(())
    }

    /// Whether the engine is started.
    pub fn is_started(&self) -> bool {
        self.shared.started.load(Ordering::SeqCst)
    }

    /// Cheap live state snapshot (position comes from an atomic).
    pub fn state(&self) -> PlayerState {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if state.track.is_some() {
            state.video_progress = self.shared.metrics.position_ms() as f64 / 1000.0;
        }
        crate::stall::present(&mut state, self.shared.stalled.load(Ordering::SeqCst));
        state
    }

    /// Event bus for `Event::PlayerState`.
    pub fn events(&self) -> EventBus<Event> {
        self.shared.events.clone()
    }

    /// Executes one command (accepted, not necessarily completed).
    pub fn execute(&self, command: Command) -> Result<(), NativeAudioError> {
        if !self.is_started() {
            return Err(NativeAudioError::Unavailable("native audio engine"));
        }
        validate_command(&command)?;
        let tx = self
            .tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or(NativeAudioError::Unavailable("native audio engine"))?;
        tx.send(Msg::Command(command))
            .map_err(|_| NativeAudioError::Unavailable("native audio engine"))
    }

    /// Replaces the engine's queue and playback state from a snapshot without
    /// fetching the API queue (used for engine switch/fallback hand-over).
    pub fn restore_session(&self, snapshot: PlayerState) -> Result<(), NativeAudioError> {
        if !self.is_started() {
            return Err(NativeAudioError::Unavailable("native audio engine"));
        }
        let (ack_tx, ack_rx) = mpsc::channel();
        let tx = self
            .tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or(NativeAudioError::Unavailable("native audio engine"))?;
        tx.send(Msg::RestoreSession { snapshot: Box::new(snapshot), ack: Some(ack_tx) })
            .map_err(|_| NativeAudioError::Unavailable("native audio engine"))?;
        ack_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| NativeAudioError::Unavailable("native audio engine restore"))?;
        Ok(())
    }

    /// Switches between signed-out and signed-in resolution (the setting).
    pub fn set_account_mode(&self, mode: AccountMode) {
        self.shared.account.write().unwrap_or_else(|p| p.into_inner()).mode = mode;
        self.send_msg(Msg::AccountChanged);
    }

    /// Supplies or clears the in-memory session for `AccountMode::Session`.
    ///
    /// Sign-out or a different account stops the current track and any preload
    /// immediately (no further request or audio chunk for the old session); a
    /// same-account cookie rotation keeps playback going.
    pub fn set_session(&self, session: Option<Session>) {
        let checking =
            session.as_ref().is_some_and(|s| s.is_signed_in() && !session_is_confirmed(s));
        let session = session.filter(session_is_confirmed);
        if let Some(premium) = &self.premium {
            premium.set_account(session.clone(), checking);
            premium.prepare();
        }
        let previous = {
            let mut account = self.shared.account.write().unwrap_or_else(|p| p.into_inner());
            std::mem::replace(&mut account.session, session.clone())
        };
        let stop = match (&previous, &session) {
            (None, None) => false,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(old), Some(new)) => {
                let old_id = session_identity(old);
                let new_id = session_identity(new);
                old_id.is_none() || new_id.is_none() || old_id != new_id
            }
        };
        if stop {
            self.send_msg(Msg::SessionInvalidated);
        } else if previous.is_none() && session.is_some() {
            // Signing in changes what to preload; renewed cookies do not.
            self.send_msg(Msg::AccountChanged);
        }
    }

    /// Sets the playback speed, clamped to 0.5x–2.0x. A running track
    /// changes tempo live without restarting.
    pub fn set_speed(&self, speed: f32) {
        self.shared.set_speed(speed);
        if let Some(control) =
            self.shared.control.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
        {
            control.wake();
        }
    }

    /// The playback speed currently set.
    pub fn speed(&self) -> f32 {
        self.shared.speed()
    }

    /// How one track hands over to the next.
    pub fn set_transition(&self, setting: TransitionSetting) {
        let old = std::mem::replace(
            &mut *self.shared.transition.write().unwrap_or_else(|p| p.into_inner()),
            setting,
        );
        if old != setting {
            // What was prepared ahead may not be enough for the new choice.
            self.send_msg(Msg::QualityChanged);
        }
    }

    /// Plays the album version of a song row that is a video, when YouTube
    /// Music offers one. On by default.
    pub fn set_prefer_album_versions(&self, prefer: bool) {
        self.shared.prefer_album_versions.store(prefer, Ordering::Relaxed);
    }

    /// Sets which format to play, from the next track on.
    pub fn set_quality(&self, preference: QualityPreference) {
        // With the switch on, every level plays from the signed-in reply.
        if let Some(premium) = &self.premium {
            premium.set_preference(preference);
            premium.set_enabled(preference.premium);
            // The script is prepared now, so that the first song need not wait for it.
            premium.prepare();
        }
        let previous = std::mem::replace(
            &mut *self.shared.quality.write().unwrap_or_else(|p| p.into_inner()),
            preference,
        );
        if previous != preference {
            self.send_msg(Msg::QualityChanged);
        }
    }

    /// Restarts the current track with the current preference at the same
    /// position, paused if it was paused.
    pub fn apply_quality_now(&self) {
        self.send_msg(Msg::ApplyQuality);
    }

    /// The format of the track that is playing now.
    pub fn now_playing_audio(&self) -> Option<NowPlayingAudio> {
        self.shared.now_playing.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Asks for `video_id` ahead of a likely click. No media is fetched.
    pub fn prepare_song(&self, video_id: &str, hover: bool) {
        self.send_msg(Msg::Prepare { video_id: video_id.to_owned(), hover });
    }

    /// Notifies the engine that the system is suspending (sleep) / resuming.
    pub fn suspend(&self) {
        self.send_msg(Msg::Suspend);
    }

    /// Resumes after [`Self::suspend`] if playback was active.
    pub fn resume_after_suspend(&self) {
        self.send_msg(Msg::Resume);
    }

    /// Number of track switches that used a pre-opened next track.
    pub fn gapless_switches(&self) -> u64 {
        self.shared.gapless_switches.load(Ordering::Relaxed)
    }

    /// Stops the current track and any resolution/preload immediately because the
    /// account session was dropped or changed. No further media request is started
    /// for the old track.
    pub fn invalidate_session(&self) {
        if let Some(premium) = &self.premium {
            premium.set_account(None, false);
        }
        self.send_msg(Msg::SessionInvalidated);
    }

    /// Another part of the app got a bot check, account warning or block: stop
    /// playing and preloading, and request nothing until [`Self::clear_block`].
    pub fn halt(&self, reason: &str) {
        self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).set_stop(reason);
        self.shared.set_notice(Some(reason.to_owned()));
        self.premium_changed();
        self.send_msg(Msg::Halt);
    }

    /// Clears back-off / block stop (explicit user action only).
    pub fn clear_block(&self) {
        self.shared.resolver.clear_backoff();
        self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).clear_stop();
        self.shared.set_notice(None);
        self.shared.set_last_error(None);
        self.premium_changed();
        self.send_msg(Msg::ClearBlock);
    }

    /// Clear stop message when automatic resolution stopped on a block/warning.
    pub fn stop_message(&self) -> Option<String> {
        self.shared.notice.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Last typed error (resolution/stream/decode/output).
    pub fn last_failure(&self) -> Option<NativeAudioError> {
        self.shared.last_error.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Playback metrics snapshot (first sound, peak, frames, position).
    pub fn metrics(&self) -> MetricsSnapshot {
        self.shared.metrics.snapshot()
    }

    /// Video id currently preloaded for the next track, if any.
    pub fn preloaded_video_id(&self) -> Option<String> {
        self.shared.preloaded.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Number of web-player hand-offs issued.
    pub fn fallback_count(&self) -> u32 {
        self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).fallback_count()
    }

    fn send_msg(&self, msg: Msg) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            let _ = tx.send(msg);
        }
    }
}

/// The id that tells one account from another; some carry only a datasync id.
fn stable_id(profile: &ytm_api::AccountProfile) -> Option<&str> {
    [&profile.channel_id, &profile.handle, &profile.datasync_id]
        .into_iter()
        .filter_map(|id| id.as_deref())
        .map(str::trim)
        .find(|id| !id.is_empty())
}

pub(crate) fn session_identity(session: &Session) -> Option<String> {
    if !session.account_context_valid() {
        return None;
    }
    let stable = stable_id(session.account()?)?;
    Some(format!(
        "{stable}|auth_user={}|page={}",
        session.auth_user(),
        session.page_id().map(str::trim).filter(|id| !id.is_empty()).unwrap_or("")
    ))
}

/// A session is usable for signed-in native playback only with a valid page
/// account context and, when a profile is attached, a stable account id.
fn session_is_confirmed(session: &Session) -> bool {
    session.account_context_valid()
        && session.account().is_none_or(|profile| stable_id(profile).is_some())
}

impl Drop for NativeAudioEngine {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn validate_command(command: &Command) -> Result<(), NativeAudioError> {
    match command {
        Command::SetVolume(volume) if *volume > 100 => Err(NativeAudioError::InvalidArgument {
            detail: format!("volume {volume} is outside 0..=100"),
        }),
        Command::SeekTo(seconds) if !seconds.is_finite() || *seconds < 0.0 => {
            Err(NativeAudioError::InvalidArgument {
                detail: "seek position must be a finite number >= 0".to_owned(),
            })
        }
        Command::QueueAdd(request) if request.video_id.trim().is_empty() => {
            Err(NativeAudioError::InvalidArgument {
                detail: "video id must not be empty".to_owned(),
            })
        }
        _ => Ok(()),
    }
}

impl Worker {
    fn total_len(&self) -> usize {
        self.queue.len().saturating_add(self.automix_items.len())
    }

    fn item_at(&self, index: usize) -> Option<&QueueItem> {
        if index < self.queue.len() {
            self.queue.get(index)
        } else {
            self.automix_items.get(index.saturating_sub(self.queue.len()))
        }
    }

    fn current_item_video_id(&self) -> Option<String> {
        let total = self.total_len();
        if total == 0 {
            return None;
        }
        self.item_at(self.current_index.min(total - 1)).map(|item| item.video_id.clone())
    }

    fn run(&mut self, rx: mpsc::Receiver<Msg>) {
        while let Ok(msg) = rx.recv() {
            match msg {
                Msg::Shutdown => break,
                Msg::Command(command) => {
                    self.consecutive_skips = 0;
                    self.handle_command(command);
                    self.revalidate_next();
                }
                Msg::Resolved { job, generation, video_id, result, api_queue } => {
                    self.handle_resolved(job, generation, video_id, result, *api_queue);
                }
                Msg::Preloaded { job, generation, video_id, result } => {
                    self.handle_preloaded(job, generation, video_id, result);
                }
                Msg::MoreQueue { epoch, items, tracks, next } => {
                    self.handle_more_queue(epoch, items, tracks, next);
                }
                Msg::PreloadDue { generation } => {
                    self.handle_preload_due(generation);
                }
                Msg::Advanced { session, advance } => self.handle_advanced(session, *advance),
                Msg::Upgraded { session, stream } => self.handle_upgraded(session, *stream),
                Msg::PlaybackEnded { session } => {
                    if self.is_current_session(session) {
                        self.handle_ended();
                    }
                }
                Msg::PlaybackError { session, error } => {
                    if self.is_current_session(session) {
                        self.handle_playback_error(error);
                    } else if let NativeAudioError::StreamRejected { status, .. } = error {
                        ytm_log::warn!(
                            "media refused: endpoint=media status={status} superseded=true"
                        );
                    } else {
                        // A bot check or block asked for by that thread counts.
                        self.superseded(self.generation, Some(error));
                    }
                }
                Msg::Prepare { video_id, hover } => self.prepare_ahead_of_click(video_id, hover),
                Msg::Prepared { id, result } => self.handle_prepared(id, result),
                Msg::Suspend => self.handle_suspend(),
                Msg::Resume => self.handle_resume_after_suspend(),
                Msg::AccountChanged => {
                    self.recent.clear();
                    *self.shared.hint() = None;
                    // Sign-out and another account come as `SessionInvalidated`;
                    // here a song that was playing goes on.
                    // What comes next is prepared again, with the account.
                    self.handle_quality_changed();
                    self.ask_for_account_stream();
                }
                Msg::ClearBlock => {
                    self.recent.clear();
                    *self.shared.hint() = None;
                    self.discard_preloaded();
                }
                Msg::AccountStream { video_id, result } => {
                    self.handle_account_stream(video_id, result);
                }
                Msg::Halt => self.handle_halt(),
                Msg::BackgroundStop(error) => self.handle_background_stop(error),
                Msg::SessionInvalidated => self.handle_session_invalidated(),
                Msg::QualityChanged => self.handle_quality_changed(),
                Msg::ApplyQuality => self.apply_quality(),
                Msg::RestoreSession { snapshot, ack } => {
                    self.handle_restore_session(*snapshot);
                    if let Some(ack) = ack {
                        let _ = ack.send(());
                    }
                }
            }
        }
        // Shutdown: cancel any in-flight resolution and stop the current
        // playback thread.
        if let Some(job) = self.resolving.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(current) = self.current.take() {
            current.control.stop_all();
            if let Some(handle) = current.handle {
                let _ = handle.join();
            }
        }
    }

    fn handle_command(&mut self, command: Command) {
        if crate::stall::restarts_the_wait(&command) {
            self.shared.commands.fetch_add(1, Ordering::SeqCst);
            self.shared.stalled.store(false, Ordering::SeqCst);
        }
        match command {
            // A Pause during sleep holds after the wake; Play means awake.
            Command::Pause if self.sleep != Sleep::Awake => {
                self.sleep = Sleep::Asleep { resume: false };
            }
            Command::Play | Command::PlayPause => self.sleep = Sleep::Awake,
            _ => {}
        }
        match command {
            Command::PlayPause => {
                let playing = self.shared.state.lock().unwrap().track_state == VideoState::Playing;
                if playing {
                    self.pause();
                } else {
                    self.resume();
                }
            }
            Command::Play => self.resume(),
            Command::Pause => self.pause(),
            Command::Next => self.next_track(true),
            Command::Previous => self.previous_track(),
            Command::VolumeUp => {
                let current = self.shared.state.lock().unwrap().volume;
                self.set_volume(Command::step_volume(current, true));
            }
            Command::VolumeDown => {
                let current = self.shared.state.lock().unwrap().volume;
                self.set_volume(Command::step_volume(current, false));
            }
            Command::SetVolume(volume) => self.set_volume(volume),
            Command::Mute => self.set_muted(true),
            Command::Unmute => self.set_muted(false),
            Command::ToggleMute => {
                let muted = self.shared.state.lock().unwrap().muted;
                self.set_muted(!muted);
            }
            Command::RepeatMode(mode) => {
                self.repeat_mode = mode;
                self.sync_state();
                self.shared.publish_state();
            }
            Command::CycleRepeatMode => {
                self.repeat_mode = self.repeat_mode.cycle();
                self.sync_state();
                self.shared.publish_state();
            }
            Command::SeekTo(seconds) => self.seek_to(seconds),
            Command::Shuffle => {
                self.shuffle_enabled = !self.shuffle_enabled;
                if self.shuffle_enabled {
                    self.shuffle_tail();
                }
                self.sync_state();
                self.shared.publish_state();
            }
            Command::PlayQueueIndex(index) => {
                self.hovers_unused = 0;
                if let Some(video_id) = self.item_at(index).map(|item| item.video_id.clone()) {
                    self.current_index = index;
                    self.play_video(video_id, 0);
                }
            }
            Command::Episodes(episodes) => {
                for (video_id, show) in episodes.iter().take(KNOWN_EPISODES) {
                    self.shared.note_episode(video_id, show);
                }
                self.shared.publish_state();
            }
            Command::Navigate(target) => {
                self.hovers_unused = 0;
                self.queue = vec![QueueItem::new(target.video_id.clone(), "")];
                self.automix_items.clear();
                self.forget_more_queue();
                self.queue_autoplay = false;
                self.queue_is_generating = false;
                self.queue_is_infinite = false;
                self.restore_track = None;
                self.current_index = 0;
                self.playlist_id = target.playlist_id;
                self.discard_preloaded();
                self.fetch_queue_for_next = true;
                self.chosen_video = target.as_video.then(|| target.video_id.clone());
                self.play_video(target.video_id, 0);
            }
            Command::QueueAdd(request) => {
                let item = QueueItem::new(request.video_id, "");
                match request.index {
                    Some(index) if index <= self.queue.len() => {
                        self.queue.insert(index, item);
                        if index <= self.current_index
                            && !self.queue.is_empty()
                            && self.current.is_some()
                        {
                            self.current_index = self.current_index.saturating_add(1);
                        }
                    }
                    Some(_) => {
                        // Out-of-range insertion is ignored rather than panicking;
                        // the original page appended in this case.
                        self.queue.push(item);
                    }
                    None => self.queue.push(item),
                }
                if self.current.is_some() {
                    self.schedule_preload(self.generation);
                }
                self.sync_state();
                self.shared.publish_state();
            }
            Command::QueueRemove(index) => {
                if index < self.queue.len() {
                    let was_current = index == self.current_index && self.current.is_some();
                    self.queue.remove(index);
                    if self.queue.is_empty() {
                        self.stop_playback();
                        self.current_index = 0;
                    } else if was_current {
                        self.current_index = index.min(self.queue.len() - 1);
                        let video_id = self.queue[self.current_index].video_id.clone();
                        self.play_video(video_id, 0);
                    } else if index < self.current_index {
                        self.current_index -= 1;
                    }
                    self.sync_state();
                    self.shared.publish_state();
                }
            }
            Command::QueueMove { from_index, to_index } => {
                if from_index < self.queue.len() && to_index < self.queue.len() {
                    let item = self.queue.remove(from_index);
                    self.queue.insert(to_index, item);
                    if self.current_index == from_index {
                        self.current_index = to_index;
                    } else if from_index < self.current_index && to_index >= self.current_index {
                        self.current_index -= 1;
                    } else if from_index > self.current_index && to_index <= self.current_index {
                        self.current_index += 1;
                    }
                    self.sync_state();
                    self.shared.publish_state();
                }
            }
            Command::ClearQueue => self.clear_queue(),
            Command::QueueRestore { items, index } => self.restore_queue(items, index),
            Command::ToggleLike | Command::ToggleDislike => {
                // Not implemented by the native engine; the app handles likes
                // through MusicApi. The trait allows Unsupported.
            }
        }
    }

    /// Removes everything after the current song. The current playback thread is
    /// untouched; prepared and resolving next tracks are dropped, and a late queue
    /// page (radio / load more) or the initial queue fetch is ignored.
    fn clear_queue(&mut self) {
        let total = self.total_len();
        let has_current = self.current.is_some()
            || self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).track.is_some();
        let keep = if has_current { (self.current_index + 1).min(total) } else { 0 };
        let mut all = std::mem::take(&mut self.queue);
        all.append(&mut self.automix_items);
        all.truncate(keep);
        self.queue = all;
        self.automix_items.clear();
        self.current_index =
            if self.queue.is_empty() { 0 } else { self.current_index.min(self.queue.len() - 1) };
        self.forget_more_queue();
        self.queue_autoplay = false;
        self.queue_is_generating = false;
        self.queue_is_infinite = false;
        self.queued_skips = 0;
        self.discard_preloaded();
        // A restored song that has not loaded yet must not bring its queue back.
        self.fetch_queue_for_next = false;
        if let Some(job) = self.resolving.as_mut().filter(|job| job.fetch_queue) {
            // The current song may still be resolving; its fetched queue page must
            // not refill what the user just cleared.
            job.fetch_queue = false;
        }
        self.sync_state();
        self.shared.publish_state();
    }

    /// Restores saved queue entries with their metadata, after the current queue.
    fn restore_queue(&mut self, items: Vec<QueueItem>, index: Option<usize>) {
        if items.is_empty() {
            return;
        }
        match index {
            Some(index) => {
                let at = index.min(self.queue.len());
                if self.current.is_some() && at <= self.current_index {
                    self.current_index = self.current_index.saturating_add(1);
                }
                for (offset, item) in items.into_iter().enumerate() {
                    self.queue.insert((at + offset).min(self.queue.len()), item);
                }
            }
            None => self.queue.extend(items),
        }
        self.sync_state();
        self.shared.publish_state();
    }

    /// Drops a preload chosen under the old preference and prepares it again.
    fn handle_quality_changed(&mut self) {
        self.discard_preloaded();
        if self.current.is_some() {
            self.schedule_preload(self.generation);
        }
    }

    fn apply_quality(&mut self) {
        let Some(current) = &self.current else {
            return;
        };
        let paused = current.control.is_paused();
        let Some(video_id) = self.current_stream.as_ref().map(|stream| stream.video_id.clone())
        else {
            return;
        };
        let position = self.shared.metrics.position_ms();
        self.discard_preloaded();
        self.refresh_track(video_id, position);
        self.start_paused = paused;
    }

    fn handle_restore_session(&mut self, snapshot: PlayerState) {
        self.stop_playback();
        self.discard_preloaded();
        self.generation += 1;
        let generation = self.generation;
        self.shared.generation.store(generation, Ordering::SeqCst);
        if let Some(job) = self.resolving.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.fetch_queue_for_next = false;
        self.pending_seek_while_stopped = false;
        self.restore_track = None;
        if let Some(queue) = &snapshot.queue {
            self.queue = queue.items.clone();
            self.automix_items = queue.automix_items.clone();
            self.forget_more_queue();
            self.shuffle_enabled = queue.shuffle_enabled;
            self.repeat_mode = queue.repeat_mode;
            self.queue_autoplay = queue.autoplay;
            self.queue_is_generating = queue.is_generating;
            // Nothing pages a restored queue: it is not a running radio.
            self.queue_is_infinite = false;
            let total = self.total_len();
            self.current_index = if total == 0 {
                0
            } else if queue.selected_item_index < total {
                queue.selected_item_index
            } else {
                total - 1
            };
        } else {
            self.queue.clear();
            self.automix_items.clear();
            self.forget_more_queue();
            self.current_index = 0;
            self.shuffle_enabled = false;
            self.repeat_mode = RepeatMode::None;
            self.queue_autoplay = false;
            self.queue_is_generating = false;
            self.queue_is_infinite = false;
        }
        self.playlist_id = snapshot.playlist_id.clone();
        let start_ms = (snapshot.video_progress.max(0.0) * 1000.0).round() as u64;
        self.pending_start_ms = start_ms;
        self.shared.metrics.reset();
        self.shared.metrics.set_position_ms(start_ms);
        let saved_items =
            snapshot.queue.iter().flat_map(|q| q.items.iter().chain(&q.automix_items));
        for (id, show) in saved_items
            .filter_map(|item| Some((&item.video_id, item.podcast.as_ref()?)))
            .chain(snapshot.track.iter().filter_map(|t| Some((&t.id, t.podcast.as_ref()?))))
        {
            self.shared.note_episode(id, show);
        }
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.volume = snapshot.volume.min(100);
            state.muted = snapshot.muted;
            state.playlist_id = snapshot.playlist_id.clone();
            state.track = snapshot.track.clone();
            state.track_state = if snapshot.track_state == VideoState::Playing {
                VideoState::Buffering
            } else {
                VideoState::Paused
            };
            state.video_progress = snapshot.video_progress.max(0.0);
            state.ad_playing = false;
            self.sync_state_locked(&mut state);
        }
        let playing = snapshot.track_state == VideoState::Playing;
        self.fetch_queue_for_next = snapshot.queue.is_none() && snapshot.track.is_some();
        if self.fetch_queue_for_next
            && let Some(track) = &snapshot.track
        {
            self.queue = vec![QueueItem::new(track.id.clone(), track.title.clone())];
        }
        match snapshot.track {
            Some(track) if playing => {
                self.restore_track = Some(track.clone());
                self.play_video(track.id, start_ms);
            }
            Some(track) => {
                self.restore_track = Some(track);
                self.pending_seek_while_stopped = true;
                self.shared.publish_state();
            }
            None => {
                self.shared.publish_state();
            }
        }
    }

    fn handle_session_invalidated(&mut self) {
        self.recent.clear();
        *self.shared.hint() = None;
        if let Some(job) = &self.resolving {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.resolving = None;
        self.discard_preloaded();
        self.stop_playback();
        self.generation += 1;
        self.shared.generation.store(self.generation, Ordering::SeqCst);
        let position_ms = self.shared.metrics.position_ms();
        self.pending_start_ms = position_ms;
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.track_state = VideoState::Paused;
        state.video_progress = position_ms as f64 / 1000.0;
        drop(state);
        self.shared.publish_state();
    }

    /// Publishes the same stop event as after a click, then halts.
    fn handle_background_stop(&mut self, error: ResolutionError) {
        let error = NativeAudioError::Resolution(error);
        let id = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .track
            .as_ref()
            .map(|track| track.id.clone())
            .unwrap_or_default();
        let position = self.shared.metrics.position_ms() as f64 / 1000.0;
        self.shared
            .fallback
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .on_background_stop(&id, position, &error);
        self.shared.set_notice(error.stop_signal());
        self.shared.set_last_error(Some(error));
        self.handle_halt();
    }

    /// Stops the current song, its download and everything being prepared. The
    /// position stays, so that Play works again after a reset.
    fn handle_halt(&mut self) {
        self.discard_preloaded();
        if let Some(job) = self.resolving.take() {
            job.cancel.store(true, Ordering::Relaxed);
            self.fetch_queue_for_next |= job.fetch_queue;
        }
        self.generation += 1;
        self.shared.generation.store(self.generation, Ordering::SeqCst);
        self.stop_playback();
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(state.track_state, VideoState::Playing | VideoState::Buffering) {
                state.track_state = VideoState::Paused;
            }
        }
        self.shared.publish_state();
    }

    fn pause(&mut self) {
        if let Some(current) = &self.current {
            current.control.set_paused(true);
        }
        let buffering = self.current.is_none()
            && self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).track_state
                == VideoState::Buffering;
        if buffering {
            // Pause while resolving cancels the load; a late resolution result
            // must not start playback after the user (or the engine test) paused.
            if let Some(job) = &self.resolving {
                job.cancel.store(true, Ordering::Relaxed);
                // The next Play must still fetch what this load was fetching.
                self.fetch_queue_for_next |= job.fetch_queue;
            }
            self.resolving = None;
            self.generation += 1;
            self.shared.generation.store(self.generation, Ordering::SeqCst);
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.track_state = VideoState::Paused;
            drop(state);
            self.shared.publish_state();
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.track_state == VideoState::Playing {
            state.track_state = VideoState::Paused;
            drop(state);
            self.shared.publish_state();
        }
    }

    fn resume(&mut self) {
        // A stopped engine hands straight to the web player without a request.
        let stopped = self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped();
        if stopped {
            if let Some(track) = self.shared.state.lock().unwrap().track.clone() {
                let position = self.shared.metrics.position_ms() as f64 / 1000.0;
                let request = self
                    .shared
                    .fallback
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .hand_off_stopped(&track.id, position);
                if let Some(request) = request {
                    self.shared.set_notice(Some(request.reason));
                }
                return;
            }
        }
        let paused = self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).track_state
            == VideoState::Paused;
        if paused && let Some(video_id) = self.take_account_stream() {
            let at = self.shared.metrics.position_ms();
            self.play_video(video_id, at);
            return;
        }
        if let Some(current) = &self.current {
            current.control.set_paused(false);
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.track_state == VideoState::Paused {
                state.track_state = VideoState::Playing;
                drop(state);
                self.shared.publish_state();
            }
            return;
        }
        if let Some((id, until)) = &self.hold_off
            && Instant::now() < *until
            && self
                .shared
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .track
                .as_ref()
                .is_some_and(|track| &track.id == id)
        {
            self.shared.set_notice(Some(
                "YouTube asked to wait before the next try. Press play again shortly.".to_owned(),
            ));
            return;
        }
        // No playback thread: either buffering (do nothing) or ended/stopped.
        let (track_state, track, ended) = {
            let state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            (state.track_state, state.track.clone(), self.shared.metrics.ended())
        };
        if track_state == VideoState::Buffering {
            // Play during a reload that was to stay paused.
            self.start_paused = false;
            return;
        }
        if let Some(track) = track {
            let start_ms = if self.pending_seek_while_stopped {
                self.pending_seek_while_stopped = false;
                self.pending_start_ms
            } else if ended {
                0
            } else {
                // Restart the current track if it never started.
                self.shared.metrics.position_ms()
            };
            self.play_video(track.id, start_ms);
        } else if let Some(video_id) = self.current_item_video_id() {
            self.play_video(video_id, 0);
        }
    }

    fn set_volume(&mut self, volume: u8) {
        let volume = volume.min(100);
        if let Some(current) = &self.current {
            current.control.set_volume(volume);
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.volume = volume;
        drop(state);
        self.shared.publish_state();
    }

    fn set_muted(&mut self, muted: bool) {
        if let Some(current) = &self.current {
            current.control.set_muted(muted);
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.muted = muted;
        drop(state);
        self.shared.publish_state();
    }

    fn seek_to(&mut self, seconds: f64) {
        let live = self.current_stream.as_ref().is_some_and(|stream| stream.is_live)
            || self
                .shared
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .track
                .as_ref()
                .is_some_and(|track| track.is_live);
        if live {
            return;
        }
        crate::activity::SEEKS.note();
        let ms = (seconds * 1000.0).round().max(0.0) as u64;
        if let Some(video_id) = self.take_account_stream() {
            let paused = self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).track_state
                == VideoState::Paused;
            self.play_video(video_id, ms);
            self.start_paused = paused;
            return;
        }
        if let Some(current) = &self.current {
            current.control.request_seek(ms);
            self.shared.metrics.set_position_ms(ms);
        } else {
            self.pending_start_ms = ms;
            self.pending_seek_while_stopped = true;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.video_progress = seconds;
        drop(state);
        self.shared.publish_state();
    }

    /// Signed in while a song plays its signed-out stream: asks once for the
    /// account's. The song itself is not touched.
    fn ask_for_account_stream(&mut self) {
        if self.current.is_none() {
            return;
        }
        let Some(playing) = self.current_stream.as_ref() else { return };
        if !self.shared.resolver.lacks_account(playing)
            || self.account_asked.as_deref() == Some(&playing.video_id)
        {
            return;
        }
        let video_id = playing.video_id.clone();
        self.account_asked = Some(video_id.clone());
        self.shared.resolver.started_signed_out(Some(&video_id));
        let shared = Arc::clone(&self.shared);
        let tx = self.tx.clone();
        let _ =
            std::thread::Builder::new().name("ytm-native-account".to_owned()).spawn(move || {
                let result = shared.resolver.resolve(&shared.resolve_request(&video_id));
                let _ = tx.send(Msg::AccountStream { video_id, result });
            });
    }

    fn handle_account_stream(
        &mut self,
        video_id: String,
        result: Result<ResolvedStream, NativeAudioError>,
    ) {
        let stream = match result {
            Ok(stream) => stream,
            // A block or a bot check stops everything, as always.
            Err(error) => return self.superseded(self.generation, Some(error)),
        };
        if self.shared.resolver.lacks_account(&stream) {
            return;
        }
        // A replay finds it here.
        self.remember_stream(&stream);
        if self.current_stream.as_ref().is_none_or(|playing| playing.video_id != video_id) {
            return;
        }
        if crate::premium::is_premium_itag(stream.itag) {
            self.account_stream = Some(stream);
        } else {
            self.shared.resolver.started_signed_out(None);
        }
    }

    /// The song to start again on its account stream, when one is waiting.
    fn take_account_stream(&mut self) -> Option<String> {
        let stream = self.account_stream.take()?;
        let current = self.current.is_some()
            && self.current_stream.as_ref().is_some_and(|s| s.video_id == stream.video_id);
        if !current
            || self.shared.resolver.lacks_account(&stream)
            || stream.obtained_at.elapsed() >= self.shared.politeness.preload_ttl
        {
            return None;
        }
        self.remember_stream(&stream);
        Some(stream.video_id)
    }

    fn cancel_upgrade(&mut self) {
        self.upgrading.store(true, Ordering::Relaxed);
        *self.shared.upgrade_slot() = None;
    }

    /// Raises the current song to the better stream, if there is one to have.
    fn schedule_upgrade(&mut self) {
        self.cancel_upgrade();
        let Some(current) = &self.current else { return };
        let Some(playing) = self.current_stream.clone() else { return };
        if !self.shared.resolver.can_upgrade(&playing) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.upgrading = Arc::clone(&cancel);
        let control = Arc::clone(&current.control);
        let shared = Arc::clone(&self.shared);
        let _ = std::thread::Builder::new()
            .name("ytm-native-upgrade".to_owned())
            .spawn(move || crate::upgrade::prepare(&shared, &control, &playing, &cancel));
    }

    fn handle_upgraded(&mut self, session: u64, stream: ResolvedStream) {
        let same = self.is_current_session(session)
            && self.current_stream.as_ref().is_some_and(|s| s.video_id == stream.video_id);
        if !same {
            return;
        }
        self.shared.resolver.upgraded(&stream);
        self.remember_stream(&stream);
        self.shared.set_now_playing(Some(&stream));
        self.current_stream = Some(stream);
        self.shared.publish_state();
    }

    fn stop_playback(&mut self) {
        self.cancel_upgrade();
        self.shared.set_now_playing(None);
        self.start_paused = false;
        if let Some(current) = self.current.take() {
            current.control.stop_all();
            // Wait for the old playback thread (and its sink) to stop before a
            // new track can start, so two playback threads never sound together
            // and rapid next/previous cannot pile up threads.
            if let Some(handle) = current.handle {
                let _ = handle.join();
            }
        }
        self.current_stream = None;
        *self.shared.control.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn join_finished_playback(&mut self) {
        if let Some(current) = self.current.take()
            && let Some(handle) = current.handle
        {
            let _ = handle.join();
        }
        *self.shared.control.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn discard_preloaded(&mut self) {
        {
            let mut slot = self.shared.next_slot();
            if let Some(prepared) = slot.item.take() {
                prepared.stop.store(true, Ordering::Relaxed);
            }
            slot.taken = None;
            slot.epoch += 1;
        }
        if self.resolving.as_ref().is_some_and(|job| job.purpose == JobPurpose::Preload) {
            if let Some(job) = self.resolving.take() {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
        *self.shared.preloaded.lock().unwrap_or_else(|p| p.into_inner()) = None;
        // Nothing is prepared now, so it may be scheduled again.
        self.preload_scheduled_for = None;
    }

    fn is_current_session(&self, session: u64) -> bool {
        self.current.as_ref().is_some_and(|current| current.session == session)
    }

    /// The track that would follow the current one by itself.
    fn follow_up(&self) -> Option<String> {
        // Without a transition nothing is joined, so nothing is prepared for a
        // repeat.
        if self.shared.transition().mode != Mode::Off {
            let one = self.repeat_mode == RepeatMode::One
                || (self.repeat_mode == RepeatMode::All && self.total_len() == 1);
            if one {
                return self.current_item_video_id();
            }
        }
        self.peek_next_video_id(true)
    }

    /// After a command: what was prepared must still be what comes next.
    fn revalidate_next(&mut self) {
        if self.current.is_none() {
            return;
        }
        let prepared = {
            let slot = self.shared.next_slot();
            slot.item.as_ref().map(|item| item.stream.video_id.clone()).or(slot.taken.clone())
        };
        let prepared = prepared.or_else(|| {
            self.resolving
                .as_ref()
                .filter(|job| job.purpose == JobPurpose::Preload)
                .map(|job| job.video_id.clone())
        });
        let wanted = self.follow_up();
        // Repeating one track keeps a prepared next one for the Next button.
        if prepared.is_some() && prepared != wanted {
            self.discard_preloaded();
        }
        if prepared != wanted {
            self.schedule_preload(self.generation);
        }
    }

    /// The row and metadata of a track about to be shown.
    fn track_for(&mut self, video_id: &str) -> Track {
        let mut track = self
            .restore_track
            .take()
            .filter(|track| track.id == video_id)
            .unwrap_or_else(|| Track::placeholder(video_id.to_owned()));
        if let Some(item) = self
            .queue
            .iter()
            .chain(self.automix_items.iter())
            .find(|item| item.video_id == video_id)
        {
            if track.title.is_empty() {
                track.title = item.title.clone();
            }
            if track.author.is_empty() {
                track.author = item.author.clone();
            }
            if track.thumbnails.is_empty() {
                track.thumbnails = item.thumbnails.clone();
            }
            if track.duration_seconds == 0 {
                track.duration_seconds = item.duration;
            }
        }
        track
    }

    /// The playback thread passed the midpoint into the next track.
    fn handle_advanced(&mut self, session: u64, advance: Advance) {
        let Some(control) = self
            .current
            .as_ref()
            .filter(|current| current.session == session)
            .map(|current| Arc::clone(&current.control))
        else {
            return;
        };
        let video_id = advance.stream.video_id.clone();
        let next = self.current_index + 1;
        if self.current_item_video_id().as_deref() != Some(video_id.as_str())
            || (self.repeat_mode != RepeatMode::One
                && self.item_at(next).is_some_and(|item| item.video_id == video_id))
        {
            if self.item_at(next).is_some_and(|item| item.video_id == video_id) {
                self.current_index = next;
            } else if let Some(index) = (0..self.total_len())
                .find(|&index| self.item_at(index).is_some_and(|item| item.video_id == video_id))
            {
                self.current_index = index;
            }
        }
        self.generation += 1;
        self.shared.generation.store(self.generation, Ordering::SeqCst);
        if let Some(job) = self.resolving.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.consecutive_skips = 0;
        self.pending_start_ms = 0;
        self.shared.next_slot().taken = None;
        *self.shared.preloaded.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.shared.gapless_switches.fetch_add(1, Ordering::Relaxed);
        self.shared.stalled.store(false, Ordering::SeqCst);
        self.shared.metrics.set_position_ms(advance.position_ms);
        let mut track = self.track_for(&video_id);
        track.is_live = advance.stream.is_live;
        if advance.stream.is_live {
            track.duration_seconds = 0;
        } else if let Some(ms) = advance.stream.duration_ms.filter(|ms| *ms >= 1000) {
            track.duration_seconds = (ms / 1000) as u32;
        }
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.track = Some(track);
            self.apply_known(&mut state);
            state.video_progress = advance.position_ms as f64 / 1000.0;
            self.sync_state_locked(&mut state);
        }
        self.cancel_upgrade();
        self.shared.set_now_playing(Some(&advance.stream));
        crate::premium::log_start(&advance.stream);
        self.current_stream = Some(advance.stream);
        self.shared.publish_state();
        control.acknowledged.store(advance.number, Ordering::Release);
        self.extend_queue_if_near_end();
        self.schedule_preload(self.generation);
        self.schedule_upgrade();
    }

    fn play_video(&mut self, video_id: String, start_ms: u64) {
        self.shared.stalled.store(false, Ordering::SeqCst);
        // Stop and detach the previous playback thread.
        self.stop_playback();
        self.generation += 1;
        let generation = self.generation;
        self.shared.generation.store(generation, Ordering::SeqCst);
        self.queued_skips = 0;
        // Work already under way for this very song is kept, not asked again.
        let in_flight = self.resolving.as_ref().is_some_and(|job| {
            job.video_id == video_id
                && !job.cancel.load(Ordering::Relaxed)
                && (job.fetch_queue || !self.fetch_queue_for_next)
        });
        if !in_flight && let Some(job) = self.resolving.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.pending_start_ms = start_ms;
        self.pending_seek_while_stopped = false;
        self.shared.metrics.reset();
        self.shared.metrics.set_position_ms(start_ms);
        self.shared.set_last_error(None);
        let fetch_queue = std::mem::take(&mut self.fetch_queue_for_next);
        let playlist_id = self.playlist_id.clone();

        // Reset state to buffering this video.
        let track = self.track_for(&video_id);
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.track = Some(track);
            self.apply_known(&mut state);
            state.track_state = VideoState::Buffering;
            state.video_progress = start_ms as f64 / 1000.0;
            state.ad_playing = false;
            self.sync_state_locked(&mut state);
            drop(state);
            self.shared.publish_state();
        }

        // If stopped by a block, hand off immediately without network.
        let stopped = self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped();
        if stopped {
            let request = self
                .shared
                .fallback
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .hand_off_stopped(&video_id, start_ms as f64 / 1000.0);
            if let Some(request) = request {
                self.shared.set_notice(Some(request.reason));
            }
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.track_state = VideoState::Paused;
            drop(state);
            self.shared.publish_state();
            return;
        }

        if in_flight && let Some(job) = self.resolving.as_mut() {
            if job.purpose == JobPurpose::Preload {
                job.purpose = JobPurpose::Claimed;
            }
            self.fetch_queue_for_next = false;
            *self.shared.preloaded.lock().unwrap_or_else(|p| p.into_inner()) = None;
            return;
        }

        // Use a fresh pre-opened next track if it matches (gapless switch).
        let prepared = self.shared.next_slot().item.take();
        if let Some(prepared) = prepared {
            let fresh = prepared.stream.video_id == video_id
                && !self.shared.resolver.lacks_account(&prepared.stream)
                && prepared.stream.obtained_at.elapsed() < self.shared.politeness.preload_ttl
                && !prepared.stop.load(Ordering::Relaxed);
            *self.shared.preloaded.lock().unwrap_or_else(|p| p.into_inner()) = None;
            if fresh {
                self.shared.gapless_switches.fetch_add(1, Ordering::Relaxed);
                self.start_playback_prepared(prepared, start_ms, generation);
                return;
            }
            prepared.stop.store(true, Ordering::Relaxed);
        }
        self.discard_preloaded();

        let known = self.reusable(&video_id);
        self.spawn_resolve(video_id, generation, false, fetch_queue, playlist_id, known);
    }

    /// Asks for a song the pointer rests or is pressed on, as a click would.
    /// One at a time, spaced out, and never again after a refusal.
    fn prepare_ahead_of_click(&mut self, video_id: String, hover: bool) {
        let stopped = self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped();
        let busy = self.shared.hint().as_ref().is_some_and(|hint| hint.answer.is_none());
        if self.hints_off
            || stopped
            || busy
            || (hover && self.hovers_unused >= HOVER_UNUSED_LIMIT)
            || self
                .last_hint
                .is_some_and(|at| at.elapsed() < if hover { HOVER_SPACING } else { HINT_SPACING })
            || self.current_stream.as_ref().is_some_and(|stream| stream.video_id == video_id)
            || self.resolving.as_ref().is_some_and(|job| job.video_id == video_id)
            || self.reusable(&video_id).is_some()
        {
            return;
        }
        self.last_hint = Some(Instant::now());
        self.hovers_unused += u32::from(hover);
        self.jobs += 1;
        let id = self.jobs;
        *self.shared.hint() = Some(Hint { id, video_id: video_id.clone(), answer: None });
        let request = self.shared.resolve_request(&video_id);
        let shared = Arc::clone(&self.shared);
        let tx = self.tx.clone();
        ytm_log::info!("playback: preparing a song ahead of a click");
        let spawned =
            std::thread::Builder::new().name("ytm-native-prepare".to_owned()).spawn(move || {
                let result = as_click(|| shared.resolver.resolve(&request));
                if let Some(hint) = shared.hint().as_mut().filter(|hint| hint.id == id) {
                    hint.answer = Some(result.as_ref().ok().cloned());
                }
                shared.hint_done.notify_all();
                let _ = tx.send(Msg::Prepared { id, result });
            });
        if spawned.is_err() {
            *self.shared.hint() = None;
        }
    }

    fn handle_prepared(&mut self, id: u64, result: Result<ResolvedStream, NativeAudioError>) {
        match result {
            Ok(stream) => {
                let wanted = self.shared.hint().as_ref().is_some_and(|hint| hint.id == id);
                if wanted && !self.shared.resolver.lacks_account(&stream) {
                    self.remember_stream(&stream);
                }
            }
            // A bot check, 403 or 429 counts as always, and ends preparing.
            Err(error) if error.stop_signal().is_some() => {
                self.hints_off = true;
                self.superseded(self.generation, Some(error));
            }
            Err(_) => {}
        }
    }

    /// A still-valid address of a song played lately.
    fn reusable(&self, video_id: &str) -> Option<ResolvedStream> {
        if self.shared.resolver.stop_message().is_some() {
            return None;
        }
        let quality = self.shared.quality();
        self.recent
            .iter()
            .find(|stream| {
                stream.video_id == video_id
                    && stream.audio.preference == quality
                    && !self.shared.resolver.lacks_account(stream)
                    && stream.obtained_at.elapsed() < self.shared.politeness.preload_ttl
            })
            .cloned()
    }

    fn remember_stream(&mut self, stream: &ResolvedStream) {
        self.forget_stream(&stream.video_id);
        self.recent.push(stream.clone());
        let excess = self.recent.len().saturating_sub(8);
        self.recent.drain(..excess);
    }

    fn forget_stream(&mut self, video_id: &str) {
        self.recent.retain(|stream| stream.video_id != video_id);
    }

    fn spawn_resolve(
        &mut self,
        video_id: String,
        generation: u64,
        preload: bool,
        fetch_queue: bool,
        playlist_id: Option<String>,
        // The stream already in hand (repeat one), so nothing is asked again.
        reuse: Option<ResolvedStream>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let chosen_video = self.chosen_video.clone();
        let mut request = self.shared.resolve_request(&video_id);
        request.cancel = Some(Arc::clone(&cancel));
        let resolver = Arc::clone(&self.shared.resolver);
        let shared = Arc::clone(&self.shared);
        let tx = self.tx.clone();
        let same_album = preload && self.same_album(&video_id);
        self.jobs += 1;
        let job = self.jobs;
        self.resolving = Some(ResolveJob {
            id: job,
            purpose: if preload { JobPurpose::Preload } else { JobPurpose::Load },
            video_id: video_id.clone(),
            fetch_queue,
            cancel: Arc::clone(&cancel),
        });
        let mut wait = std::mem::take(&mut self.resolve_delay);
        if !preload && wait.is_zero() {
            let debounce = self.shared.politeness.skip_debounce;
            if self.last_resolve_at.is_some_and(|at| at.elapsed() < debounce * 2) {
                wait = debounce;
            }
            self.last_resolve_at = Some(Instant::now());
        }
        let mut spawn_video_id = video_id.clone();
        let _ = std::thread::Builder::new()
            .name(if preload { "ytm-native-preload" } else { "ytm-native-resolve" }.to_owned())
            .spawn(move || {
                with_cancel_token(Some(Arc::clone(&cancel)), || {
                    let due = Instant::now() + wait;
                    while Instant::now() < due && !cancel.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if preload {
                        let resolved = match reuse {
                            Some(stream) => Ok(stream),
                            None => resolver.resolve(&request),
                        };
                        let result = resolved.and_then(|stream| {
                            validate_media_url(&stream.url, shared.allow_loopback)
                                .map_err(NativeAudioError::Resolution)?;
                            let mut prepared =
                                prepare_playback(&shared, &stream, Arc::clone(&cancel), false)?;
                            prepared.same_album = same_album;
                            let setting = shared.transition();
                            if setting.mode != Mode::Off {
                                let rate = shared.output_rate.load(Ordering::Relaxed);
                                let seconds = setting.max_overlap_seconds().max(5) + 1;
                                prepared.fill_head(rate, (seconds * rate) as usize)?;
                            }
                            Ok(prepared)
                        });
                        let _ = tx.send(Msg::Preloaded {
                            job,
                            generation,
                            video_id: spawn_video_id,
                            result,
                        });
                        return;
                    }
                    let api_queue = if fetch_queue {
                        let fetched = fetch_api_queue(
                            &shared,
                            &spawn_video_id,
                            playlist_id.as_deref(),
                            chosen_video.as_deref(),
                            &cancel,
                        );
                        if let Some(album) = &fetched.replaced {
                            spawn_video_id.clone_from(album);
                            request.video_id.clone_from(album);
                        }
                        fetched
                    } else {
                        ApiQueue::default()
                    };
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let reuse = reuse.or_else(|| shared.await_hint(&request.video_id, &cancel));
                    let result = match reuse {
                        Some(stream) if stream.video_id == request.video_id => Ok(stream),
                        _ => as_click(|| resolver.resolve(&request)),
                    };
                    let _ = tx.send(Msg::Resolved {
                        job,
                        generation,
                        video_id: spawn_video_id,
                        result,
                        api_queue: Box::new(api_queue),
                    });
                });
            });
    }

    fn handle_resolved(
        &mut self,
        job: u64,
        generation: u64,
        video_id: String,
        result: Result<ResolvedStream, NativeAudioError>,
        fetched: ApiQueue,
    ) {
        let wanted = self.resolving.as_ref().filter(|wanted| wanted.id == job);
        let Some(fetch_queue) = wanted.map(|job| job.fetch_queue) else {
            self.superseded(generation, result.err());
            return;
        };
        // A job taken over for the same song carries an older number.
        let generation = self.generation;
        self.resolving = None;
        self.remember_tracks(fetched.tracks);
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            // The album version replaced the requested video.
            if let Some(track) = state.track.as_mut()
                && track.id != video_id
            {
                track.id.clone_from(&video_id);
            }
            self.apply_known(&mut state);
        }
        // The queue is applied even when this track fails, so it can be skipped.
        let api_queue = fetched.items;
        if fetch_queue && !api_queue.is_empty() {
            let mut next = Vec::new();
            if api_queue.first().is_some_and(|item| item.video_id == video_id) {
                next.extend(api_queue);
            } else {
                let current_item = self
                    .queue
                    .iter()
                    .find(|item| item.video_id == video_id)
                    .cloned()
                    .unwrap_or_else(|| QueueItem::new(video_id.clone(), ""));
                next.push(current_item);
                next.extend(api_queue);
            }
            self.queue = next;
            self.automix_items.clear();
            self.forget_more_queue();
            self.queue_autoplay = false;
            self.queue_is_generating = false;
            self.queue_is_infinite = false;
            self.current_index = 0;
            self.more = fetched.continuation;
            {
                let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(item) = self.queue.first()
                    && let Some(track) = state.track.as_mut()
                {
                    track.title = item.title.clone();
                    track.author = item.author.clone();
                    track.thumbnails = item.thumbnails.clone();
                    track.duration_seconds = item.duration;
                }
                self.sync_state_locked(&mut state);
            }
            self.shared.publish_state();
        }
        let skips = std::mem::take(&mut self.queued_skips);
        if skips > 0 && self.current_index + 1 < self.total_len() {
            self.current_index = (self.current_index + skips).min(self.total_len() - 1);
            if let Some(video_id) = self.current_item_video_id() {
                self.play_video(video_id, 0);
                return;
            }
        }
        match result {
            Ok(stream) => {
                let start_ms = self.pending_start_ms;
                self.pending_seek_while_stopped = false;
                self.start_playback(stream, start_ms, generation);
            }
            Err(error) => {
                if self.may_retry(&error) {
                    let again = fetch_queue && self.queue.len() <= 1;
                    self.retry(video_id, again);
                    return;
                }
                let at = self.pending_start_ms as f64 / 1000.0;
                self.handle_track_failure("resolve", error, at);
            }
        }
    }

    /// Only a network or server failure, once, and never after a stop.
    fn may_retry(&self, error: &NativeAudioError) -> bool {
        !self.shared.politeness.transient_retry.is_zero()
            && self.retried != self.generation
            && matches!(error, NativeAudioError::Resolution(e) if e.is_server_trouble())
            && !self.shared.resolver.retries_itself()
            && !self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped()
    }

    fn retry(&mut self, video_id: String, fetch_queue: bool) {
        let generation = self.generation;
        ytm_log::debug!("playback: retrying once, generation={generation}");
        self.retried = generation;
        self.resolve_delay = self.shared.politeness.transient_retry;
        let playlist = self.playlist_id.clone();
        self.spawn_resolve(video_id, generation, false, fetch_queue, playlist, None);
    }

    /// The answer for a choice that is no longer wanted: dropped, unless it is
    /// about the account, which stops everything as always.
    fn superseded(&mut self, generation: u64, error: Option<NativeAudioError>) {
        let Some(error) = error else { return };
        ytm_log::debug!(
            "playback: dropped an old result, kind={} generation={generation}",
            crate::fallback::error_label(&error)
        );
        if let NativeAudioError::Resolution(error) = error
            && error.is_stop_signal()
            && !matches!(error, ResolutionError::Stopped { .. })
            && !self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped()
        {
            ytm_log::warn!(
                "playback error stage=resolve kind={} generation={generation} superseded=true",
                error.label()
            );
            self.handle_background_stop(error);
        }
    }

    fn handle_preloaded(
        &mut self,
        job: u64,
        generation: u64,
        video_id: String,
        result: Result<PreparedPlayback, NativeAudioError>,
    ) {
        let expected =
            self.resolving.as_ref().filter(|wanted| wanted.id == job).map(|job| job.purpose);
        if expected.is_some() {
            self.resolving = None;
        }
        // The user chose this song while it was being prepared.
        if expected == Some(JobPurpose::Claimed) {
            match result {
                Ok(prepared) => {
                    self.start_playback_prepared(prepared, self.pending_start_ms, self.generation);
                }
                // As for any load: one retry, or a fresh address after a refusal.
                Err(error) => match self.current_item_video_id() {
                    Some(video_id) if self.may_retry(&error) => {
                        self.retry(video_id, false);
                    }
                    _ => self.handle_playback_error(error),
                },
            }
            return;
        }
        if expected.is_none() || generation != self.generation {
            match result {
                Ok(prepared) => prepared.stop.store(true, Ordering::Relaxed),
                Err(error) => self.superseded(generation, Some(error)),
            }
            return;
        }
        match result {
            Ok(prepared) => {
                *self.shared.preloaded.lock().unwrap_or_else(|p| p.into_inner()) = Some(video_id);
                self.shared.next_slot().item = Some(prepared);
            }
            Err(error) => {
                if matches!(error, NativeAudioError::StreamRejected { status: 403 | 410, .. }) {
                    self.shared.resolver.media_refused(&video_id);
                    self.forget_stream(&video_id);
                }
                if let Some(stop) = error.stop_signal() {
                    // Stop signal found while preloading the next track: stop
                    // the whole session and hand the *current* track over at its
                    // current position, not the untouched next track at 0.
                    let (current_id, position_secs) = {
                        let state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                        let id = state
                            .track
                            .as_ref()
                            .map(|track| track.id.clone())
                            .unwrap_or_else(|| video_id.clone());
                        drop(state);
                        (id, self.shared.metrics.position_ms() as f64 / 1000.0)
                    };
                    // Stop the current track as well: a block/account warning
                    // during preload stops automatic native playback.
                    self.stop_playback();
                    {
                        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                        state.track_state = VideoState::Paused;
                        state.video_progress = position_secs;
                        drop(state);
                    }
                    self.shared.publish_state();
                    let mut fallback =
                        self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner());
                    fallback.on_failure(&current_id, position_secs, &error);
                    self.shared.set_notice(Some(stop));
                    self.shared.set_last_error(Some(error));
                }
            }
        }
    }

    fn refresh_track(&mut self, video_id: String, start_ms: u64) {
        self.stop_playback();
        self.generation += 1;
        let generation = self.generation;
        self.shared.generation.store(generation, Ordering::SeqCst);
        if let Some(job) = &self.resolving {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.resolving = None;
        self.pending_start_ms = start_ms;
        self.pending_seek_while_stopped = false;
        self.shared.metrics.reset();
        self.shared.metrics.set_position_ms(start_ms);
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.track_state = VideoState::Buffering;
            state.video_progress = start_ms as f64 / 1000.0;
            drop(state);
        }
        self.shared.publish_state();
        self.spawn_resolve(video_id, generation, false, false, None, None);
    }

    fn start_playback(&mut self, stream: ResolvedStream, start_ms: u64, generation: u64) {
        self.shared.metrics.mark_resolved();
        let start_ms = if stream.is_live { 0 } else { start_ms };
        if let Err(error) = validate_media_url(&stream.url, self.shared.allow_loopback) {
            self.handle_track_failure(
                "address",
                NativeAudioError::Resolution(error),
                start_ms as f64 / 1000.0,
            );
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let control = self.new_control(Arc::clone(&stop));
        *self.shared.control.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&control));
        let metrics = Arc::clone(&self.shared.metrics);
        let shared = Arc::clone(&self.shared);
        let tx = self.tx.clone();
        let video_id = stream.video_id.clone();
        let duration_seconds = if stream.is_live {
            0
        } else {
            stream.duration_ms.map(|ms| (ms / 1000) as u32).unwrap_or(0)
        };
        let thread_control = Arc::clone(&control);
        let thread_stop = Arc::clone(&stop);
        let http_cancel = Arc::clone(&stop);
        let thread_stream = stream.clone();
        self.remember_stream(&thread_stream);
        let handle =
            std::thread::Builder::new().name("ytm-native-playback".to_owned()).spawn(move || {
                let result = with_cancel_token(Some(http_cancel), || {
                    prepare_playback(&shared, &thread_stream, thread_stop, true).and_then(
                        |prepared| {
                            // Asked again with the account: that is what plays.
                            if prepared.stream.url != thread_stream.url {
                                let _ = tx.send(Msg::Upgraded {
                                    session: generation,
                                    stream: Box::new(prepared.stream.clone()),
                                });
                            }
                            crate::premium::log_start(&prepared.stream);
                            play(&shared, prepared, &thread_control, start_ms, &tx, generation)
                        },
                    )
                });
                report(result, &metrics, &tx, generation);
            });
        self.finish_start(handle, Some(stream), video_id, duration_seconds, start_ms, generation);
    }

    fn start_playback_prepared(
        &mut self,
        prepared: PreparedPlayback,
        start_ms: u64,
        generation: u64,
    ) {
        let start_ms = if prepared.stream.is_live { 0 } else { start_ms };
        let stop = Arc::clone(&prepared.stop);
        let control = self.new_control(Arc::clone(&stop));
        *self.shared.control.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&control));
        let metrics = Arc::clone(&self.shared.metrics);
        let shared = Arc::clone(&self.shared);
        let tx = self.tx.clone();
        let stream = prepared.stream.clone();
        crate::premium::log_start(&stream);
        self.remember_stream(&stream);
        let video_id = stream.video_id.clone();
        let duration_seconds = if stream.is_live {
            0
        } else {
            stream.duration_ms.map(|ms| (ms / 1000) as u32).unwrap_or(0)
        };
        let thread_control = Arc::clone(&control);
        let http_cancel = stop;
        let handle =
            std::thread::Builder::new().name("ytm-native-playback".to_owned()).spawn(move || {
                let result = with_cancel_token(Some(http_cancel), || {
                    play(&shared, prepared, &thread_control, start_ms, &tx, generation)
                });
                report(result, &metrics, &tx, generation);
            });
        self.finish_start(handle, Some(stream), video_id, duration_seconds, start_ms, generation);
    }

    fn new_control(&self, stop: Arc<AtomicBool>) -> Arc<PlaybackControl> {
        let (volume, muted) = {
            let state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            (state.volume, state.muted)
        };
        Arc::new(PlaybackControl::new(volume, muted, stop))
    }

    fn finish_start(
        &mut self,
        handle: Result<JoinHandle<()>, std::io::Error>,
        stream: Option<ResolvedStream>,
        video_id: String,
        duration_seconds: u32,
        start_ms: u64,
        generation: u64,
    ) {
        self.account_asked = None;
        self.account_stream = None;
        self.shared.resolver.started_signed_out(None);
        let control = self
            .shared
            .control
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .unwrap_or_else(|| self.new_control(Arc::new(AtomicBool::new(false))));
        match handle {
            Ok(handle) => {
                self.current =
                    Some(CurrentPlayback { control, handle: Some(handle), session: generation });
                let live = stream.as_ref().is_some_and(|stream| stream.is_live);
                self.current_stream = stream;
                let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(track) = state.track.as_mut()
                    && track.id == video_id
                {
                    track.is_live = live;
                    if live {
                        track.duration_seconds = 0;
                    } else if duration_seconds > 0 {
                        track.duration_seconds = duration_seconds;
                    }
                }
                let mut paused = std::mem::take(&mut self.start_paused);
                if !paused && self.sleep != Sleep::Awake {
                    self.sleep = Sleep::Asleep { resume: true };
                    paused = true;
                }
                if paused {
                    if let Some(current) = &self.current {
                        current.control.set_paused(true);
                    }
                    state.track_state = VideoState::Paused;
                } else {
                    state.track_state = VideoState::Playing;
                }
                drop(state);
                self.shared.set_now_playing(self.current_stream.as_ref());
                self.shared.publish_state();
                self.extend_queue_if_near_end();
                self.schedule_preload(generation);
                self.schedule_upgrade();
            }
            Err(_) => {
                self.handle_track_failure(
                    "start",
                    NativeAudioError::Output {
                        detail: "could not spawn playback thread".to_owned(),
                    },
                    start_ms as f64 / 1000.0,
                );
            }
        }
    }

    fn schedule_preload(&mut self, generation: u64) {
        if self.preload_scheduled_for == Some(generation) {
            return;
        }
        if self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped() {
            return;
        }
        let live = self.current_stream.as_ref().is_some_and(|stream| stream.is_live)
            || self
                .shared
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .track
                .as_ref()
                .is_some_and(|track| track.is_live);
        if live {
            return;
        }
        let Some(next_video_id) = self.follow_up() else { return };
        self.preload_scheduled_for = Some(generation);
        let tx = self.tx.clone();
        let shared = Arc::clone(&self.shared);
        let _ = std::thread::Builder::new().name("ytm-native-preload-timer".to_owned()).spawn(
            move || {
                std::thread::sleep(shared.politeness.preload_delay);
                // Only for a song that was stayed on: skipping asks nothing.
                if shared.generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                shared.resolver.upcoming(&next_video_id);
                // Position moves with pause and seek, so look again until the end
                // is close. An unknown length prepares at once.
                loop {
                    if shared.generation.load(Ordering::SeqCst) != generation
                        || !shared.started.load(Ordering::Relaxed)
                    {
                        return;
                    }
                    let control = shared.control.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    // This track's playback is over.
                    if control.as_ref().is_none_or(|control| control.stopped()) {
                        return;
                    }
                    let control = control.as_deref();
                    if let Some(control) = control {
                        control.set_timer();
                    }
                    if control.is_some_and(PlaybackControl::seeking) {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    let duration = shared
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .track
                        .as_ref()
                        .map_or(0, |track| track.duration_seconds);
                    let end = Duration::from_secs(u64::from(duration));
                    let position = Duration::from_millis(shared.metrics.position_ms());
                    if duration == 0
                        || end.saturating_sub(position) <= shared.politeness.preload_lead
                    {
                        break;
                    }
                    // Until the end can be close: playing is all that moves the
                    // position without a wake.
                    let wait = if control.is_some_and(PlaybackControl::is_paused) {
                        TIMER_LONGEST
                    } else {
                        (end - position - shared.politeness.preload_lead)
                            .div_f32(shared.speed())
                            .clamp(Duration::from_millis(100), TIMER_LONGEST)
                    };
                    std::thread::park_timeout(wait);
                }
                let _ = tx.send(Msg::PreloadDue { generation });
            },
        );
    }

    fn handle_preload_due(&mut self, generation: u64) {
        if generation != self.generation || self.resolving.is_some() {
            return;
        }
        if self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped() {
            return;
        }
        {
            let slot = self.shared.next_slot();
            if slot.item.is_some() || slot.taken.is_some() {
                return;
            }
        }
        let Some(next_video_id) = self.follow_up() else {
            return;
        };
        // Never a third decoder.
        self.cancel_upgrade();
        self.shared.set_now_playing(self.current_stream.as_ref());
        let reuse = self.reusable(&next_video_id).or_else(|| {
            self.current_stream.clone().filter(|stream| {
                stream.video_id == next_video_id
                    && stream.obtained_at.elapsed() < self.shared.politeness.preload_ttl
            })
        });
        self.spawn_resolve(next_video_id, generation, true, false, None, reuse);
    }

    /// Whether `next` follows the current track on the same album, in order.
    fn same_album(&self, next: &str) -> bool {
        if self.shuffle_enabled {
            return false;
        }
        let Some(current) = self.current_item_video_id() else {
            return false;
        };
        if current == next {
            return true;
        }
        // Album playlists (`OLAK5uy_…`) are the album in its order.
        if self.playlist_id.as_deref().is_some_and(|id| id.starts_with("OLAK5uy_")) {
            return true;
        }
        let album = |id: &str| {
            self.known.get(id)?.album.as_ref().map(|album| (album.id.clone(), album.title.clone()))
        };
        album(&current).is_some_and(|found| album(next) == Some(found))
    }

    fn peek_next_video_id(&self, manual: bool) -> Option<String> {
        let total = self.total_len();
        if total == 0 {
            return None;
        }
        if manual && self.repeat_mode == RepeatMode::One {
            return None;
        }
        let next = self.current_index + 1;
        if next < total {
            self.item_at(next).map(|item| item.video_id.clone())
        } else if self.repeat_mode == RepeatMode::All && total > 1 {
            self.item_at(0).map(|item| item.video_id.clone())
        } else {
            None
        }
    }

    fn forget_more_queue(&mut self) {
        self.more = None;
        self.queue_epoch += 1;
        self.extending = false;
    }

    /// Asks for the next page of a radio or long list shortly before it runs
    /// out: one request per page, and none after a block or warning.
    fn extend_queue_if_near_end(&mut self) {
        if self.extending
            || self.total_len() > MAX_QUEUE
            || self.total_len().saturating_sub(self.current_index + 1) > EXTEND_WHEN_LEFT
            || self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped()
        {
            return;
        }
        let Some(page) = self.more.clone() else {
            return;
        };
        self.extending = true;
        let epoch = self.queue_epoch;
        let shared = Arc::clone(&self.shared);
        let tx = self.tx.clone();
        let spawned =
            std::thread::Builder::new().name("ytm-native-queue".to_owned()).spawn(move || {
                let Some(api) = &shared.api else { return };
                let cancel = Cancellation::new();
                let msg = match block_on(api.queue(None, None, Some(page.clone()), &cancel)) {
                    Ok(mut result) => {
                        for id in &result.episodes {
                            shared.note_episode(id, "");
                        }
                        for id in &result.own_uploads {
                            shared.resolver.own_upload(id);
                        }
                        if shared.prefer_album_versions.load(Ordering::Relaxed) {
                            use_album_versions(&mut result, None);
                        }
                        let tracks =
                            result.up_next.iter().map(|entry| entry.track.clone()).collect();
                        let items = result.up_next.into_iter().map(queue_item_from_api).collect();
                        Msg::MoreQueue { epoch, items, tracks, next: result.continuation }
                    }
                    // Try again at the next track, not in a loop.
                    Err(_) => Msg::MoreQueue {
                        epoch,
                        items: Vec::new(),
                        tracks: Vec::new(),
                        next: Some(page),
                    },
                };
                let _ = tx.send(msg);
            });
        if spawned.is_err() {
            self.extending = false;
        }
    }

    fn handle_more_queue(
        &mut self,
        epoch: u64,
        items: Vec<QueueItem>,
        tracks: Vec<ytm_api::Track>,
        next: Option<PageToken>,
    ) {
        if epoch != self.queue_epoch {
            return;
        }
        self.extending = false;
        self.more = next;
        if items.is_empty() {
            // The radio may just have ended.
            self.sync_state();
            self.shared.publish_state();
            return;
        }
        self.remember_tracks(tracks);
        let fresh: Vec<QueueItem> = items
            .into_iter()
            .filter(|item| {
                !self
                    .queue
                    .iter()
                    .chain(self.automix_items.iter())
                    .any(|known| known.video_id == item.video_id)
            })
            .collect();
        self.queue.extend(fresh);
        self.sync_state();
        self.shared.publish_state();
        // There may be a next track now where there was none.
        if self.current.is_some() {
            self.schedule_preload(self.generation);
        }
    }

    fn remember_tracks(&mut self, tracks: Vec<ytm_api::Track>) {
        if self.known.len() + tracks.len() > KNOWN_TRACKS {
            self.known.clear();
        }
        self.known.extend(tracks.into_iter().map(|track| (track.video_id.clone(), track)));
    }

    fn next_track(&mut self, manual: bool) {
        let total = self.total_len();
        if total == 0 {
            if manual {
                self.shared.publish_end_of_queue();
            }
            return;
        }
        if !manual && self.repeat_mode == RepeatMode::One {
            self.replay_current();
            return;
        }
        let next = self.current_index + 1;
        if next < total {
            self.current_index = next;
        } else if self.repeat_mode == RepeatMode::All {
            self.current_index = 0;
        } else {
            // The queue of the song just chosen may still be on its way.
            if manual && self.resolving.as_ref().is_some_and(|job| job.fetch_queue) {
                self.queued_skips += 1;
                return;
            }
            // End of queue: pause at the end and let the app fill it.
            self.stop_playback();
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.track_state = VideoState::Paused;
            drop(state);
            self.shared.publish_state();
            self.shared.publish_end_of_queue();
            return;
        }
        if let Some(video_id) = self.item_at(self.current_index).map(|item| item.video_id.clone()) {
            self.play_video(video_id, 0);
        }
    }

    fn previous_track(&mut self) {
        self.queued_skips = 0;
        let live = self.current_stream.as_ref().is_some_and(|stream| stream.is_live);
        if self.shared.metrics.position_ms() > 3000 && !live {
            self.seek_to(0.0);
            return;
        }
        if self.total_len() == 0 {
            return;
        }
        if self.current_index > 0 {
            self.current_index -= 1;
            if let Some(video_id) =
                self.item_at(self.current_index).map(|item| item.video_id.clone())
            {
                self.play_video(video_id, 0);
            }
        } else {
            self.seek_to(0.0);
        }
    }

    fn replay_current(&mut self) {
        if let Some(video_id) = self.current_item_video_id() {
            self.current_index = self.current_index.min(self.total_len().saturating_sub(1));
            self.play_video(video_id, 0);
        }
    }

    fn apply_known(&self, state: &mut PlayerState) {
        if let Some(track) = state.track.as_mut()
            && let Some(known) = self.known.get(&track.id)
        {
            apply_metadata(track, known);
        }
    }

    fn handle_ended(&mut self) {
        self.consecutive_skips = 0;
        self.join_finished_playback();
        self.next_track(false);
    }

    fn handle_playback_error(&mut self, error: NativeAudioError) {
        let position_ms = self.shared.metrics.position_ms();
        // Read before the failed playback is dropped: a retry must not undo Pause.
        let paused = self.current.as_ref().is_some_and(|current| current.control.is_paused());
        self.join_finished_playback();
        let stream = self.current_stream.clone();
        if let Some(stream) = &stream {
            self.forget_stream(&stream.video_id);
        }
        if let NativeAudioError::StreamRejected { status, retry_after, .. } = &error
            && matches!(status, 403 | 410 | 429)
            && self.try_again(
                stream.as_ref(),
                *status,
                retry_after.map(Duration::from_secs),
                position_ms,
                paused,
            )
        {
            return;
        }
        self.handle_track_failure("playback", error, position_ms as f64 / 1000.0);
    }

    /// A refused media address of the current song: one fresh address at once,
    /// one more after a wait, and then no more (a 429 is only tried after its
    /// wait, and once). `true`: that is under way.
    fn try_again(
        &mut self,
        stream: Option<&ResolvedStream>,
        status: u16,
        retry_after: Option<Duration>,
        position_ms: u64,
        paused: bool,
    ) -> bool {
        let video_id = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .track
            .as_ref()
            .map(|track| track.id.clone())
            .unwrap_or_default();
        if video_id.is_empty()
            || self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner()).is_stopped()
        {
            return false;
        }
        let attempt = match &self.refusals {
            Some((id, count, at)) if id == &video_id && at.elapsed() < Duration::from_secs(60) => {
                count + 1
            }
            _ => 1,
        };
        self.refusals = Some((video_id.clone(), attempt, Instant::now()));
        if let Some(stream) = stream {
            ytm_log::warn!(
                "media refused: endpoint=media status={status} itag={} client={} age_s={} \
                 seeks_10s={} media_requests_10s={} attempt={attempt} superseded=false",
                stream.itag,
                stream.client_label,
                stream.obtained_at.elapsed().as_secs(),
                crate::activity::SEEKS.recent(),
                crate::activity::MEDIA.recent()
            );
        }
        let premium = stream.is_some_and(|s| crate::premium::PREMIUM_ITAGS.contains(&s.itag));
        let allowed = if status == 429 { 1 } else { 2 };
        if attempt <= allowed {
            // The next answer asks for a new address.
            self.shared.resolver.renew(&video_id);
        }
        // A refused Premium address says nothing about the route itself.
        if !premium {
            self.shared.resolver.media_refused(&video_id);
        }
        let wait = retry_after.unwrap_or(if status == 429 || attempt > 1 {
            self.shared.politeness.refused_backoff
        } else {
            Duration::ZERO
        });
        if attempt > allowed || wait > LONGEST_WAIT {
            if let Some(asked) = retry_after {
                self.hold_off = Some((video_id, Instant::now() + asked));
            }
            return false;
        }
        self.resolve_delay = wait;
        self.refresh_track(video_id, position_ms);
        self.start_paused = paused;
        true
    }

    fn handle_suspend(&mut self) {
        if self.sleep != Sleep::Awake {
            return;
        }
        let playing = self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).track_state
            == VideoState::Playing;
        // A song still loading is caught when it is ready (`finish_start`).
        self.sleep = Sleep::Asleep { resume: playing };
        if let Some(current) = &self.current {
            current.control.set_paused(true);
        }
        if playing {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.track_state = VideoState::Paused;
            drop(state);
            self.shared.publish_state();
        }
    }

    fn handle_resume_after_suspend(&mut self) {
        let Sleep::Asleep { resume } = std::mem::replace(&mut self.sleep, Sleep::Awake) else {
            return;
        };
        if !resume {
            return;
        }
        if let Some(current) = &self.current {
            current.control.set_paused(false);
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.track_state = VideoState::Playing;
            drop(state);
            self.shared.publish_state();
        } else {
            // Being loaded again (a retry met during the sleep).
            self.start_paused = false;
        }
    }

    fn handle_track_failure(&mut self, stage: &str, error: NativeAudioError, position_secs: f64) {
        // The one line a report needs: no titles, ids or addresses.
        ytm_log::warn!(
            "playback error stage={stage} kind={} endpoint={} generation={} superseded=false",
            crate::fallback::error_label(&error),
            match &error {
                NativeAudioError::Resolution(_) => "player",
                _ => "media",
            },
            self.generation
        );
        let (video_id, live) = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .track
            .as_ref()
            .map(|track| (track.id.clone(), track.is_live))
            .unwrap_or_default();
        self.shared.set_last_error(Some(error.clone()));
        let stop_reason = error.stop_signal();
        let request = {
            let mut fallback = self.shared.fallback.lock().unwrap_or_else(|p| p.into_inner());
            fallback.set_live(live);
            let request = fallback.on_failure(&video_id, position_secs, &error);
            fallback.set_live(false);
            request
        };
        if let Some(request) = &request {
            self.shared.set_notice(Some(request.reason.clone()));
        } else if let Some(reason) = stop_reason {
            self.shared.set_notice(Some(reason));
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.track_state = VideoState::Paused;
        state.video_progress = position_secs;
        drop(state);
        self.shared.publish_state();
        // Move on only when this one track is not available. Blocks stop
        // everything, and network or device errors stay here for a retry.
        if is_unavailable(&error)
            && self.consecutive_skips < MAX_SKIPS
            && self.peek_next_video_id(true).is_some()
        {
            self.consecutive_skips += 1;
            self.next_track(true);
        }
    }

    fn shuffle_tail(&mut self) {
        let split = self.queue.len();
        let mut all = std::mem::take(&mut self.queue);
        all.append(&mut self.automix_items);
        let len = all.len();
        if len <= self.current_index + 2 {
            self.queue = all[..split.min(len)].to_vec();
            self.automix_items = all[split.min(len)..].to_vec();
            return;
        }
        // Deterministic-enough LCG shuffle of the tail; no external RNG crate.
        let mut state = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e3779b97f4a7c15);
        let start = self.current_index + 1;
        for i in (start..len).rev() {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = start + (state as usize % (i - start + 1));
            all.swap(i, j);
        }
        self.queue = all[..split.min(len)].to_vec();
        self.automix_items = all[split.min(len)..].to_vec();
    }

    fn sync_state(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        self.sync_state_locked(&mut state);
    }

    fn sync_state_locked(&self, state: &mut PlayerState) {
        let selected =
            if self.queue.is_empty() { 0 } else { self.current_index.min(self.queue.len() - 1) };
        state.queue = Some(Queue {
            items: self.queue.clone(),
            automix_items: self.automix_items.clone(),
            selected_item_index: selected,
            autoplay: self.queue_autoplay,
            is_generating: self.queue_is_generating,
            // A pending page is a radio (or long list) that goes on.
            is_infinite: self.queue_is_infinite
                || (self.more.is_some() && self.total_len() <= MAX_QUEUE),
            shuffle_enabled: self.shuffle_enabled,
            repeat_mode: self.repeat_mode,
        });
        state.playlist_id = self.playlist_id.clone();
    }
}

/// Publishes when a playing song stops or starts advancing. Ends with the engine.
fn watch_for_stalls(shared: &std::sync::Weak<Shared>) {
    let mut watch = crate::stall::StallWatch::new(Instant::now());
    while let Some(shared) = shared.upgrade() {
        if !shared.started.load(Ordering::SeqCst) {
            return;
        }
        let playing = shared.state.lock().unwrap_or_else(|p| p.into_inner()).track_state
            == VideoState::Playing;
        let stalled = watch.look(
            playing,
            shared.metrics.position_ms(),
            shared.commands.load(Ordering::SeqCst),
            Instant::now(),
        );
        if shared.stalled.swap(stalled, Ordering::SeqCst) != stalled {
            shared.publish_state();
        }
        drop(shared);
        std::thread::sleep(crate::stall::LOOK_EVERY);
    }
}

/// Skips of unavailable tracks allowed in a row.
const MAX_SKIPS: u8 = 3;
/// Cap on remembered episode ids.
const KNOWN_EPISODES: usize = 4000;
/// Cap on remembered track metadata.
const KNOWN_TRACKS: usize = 1000;

/// Whether the failure is about this one track.
fn is_unavailable(error: &NativeAudioError) -> bool {
    match error {
        NativeAudioError::Resolution(error) => {
            !error.is_stop_signal()
                && (error.is_content_limit()
                    || matches!(
                        error,
                        ResolutionError::DrmProtected { .. }
                            | ResolutionError::NoAudioFormat { .. }
                    ))
        }
        NativeAudioError::Unsupported { .. } => true,
        _ => false,
    }
}

fn apply_metadata(track: &mut Track, known: &ytm_api::Track) {
    let item = queue_item_from_track(known.clone());
    if !item.title.is_empty() {
        track.title = item.title;
    }
    if !item.author.is_empty() {
        track.author = item.author;
    }
    if let Some(id) = known.artists.first().and_then(|artist| artist.id.clone()) {
        track.channel_id = id;
    }
    if let Some(album) = &known.album {
        track.album_id = album.id.clone();
        track.album =
            Some(Album { id: album.id.clone().unwrap_or_default(), text: album.title.clone() });
    }
    if track.thumbnails.is_empty() {
        track.thumbnails = item.thumbnails;
    }
    if item.duration > 0 {
        track.duration_seconds = item.duration;
    }
    track.like_status = match known.like {
        ytm_api::model::LikeState::Liked => LikeStatus::Like,
        ytm_api::model::LikeState::Disliked => LikeStatus::Dislike,
        ytm_api::model::LikeState::Indifferent => LikeStatus::Indifferent,
        ytm_api::model::LikeState::Unknown => LikeStatus::Unknown,
    };
    track.metadata_filled = true;
}

/// Queue rows and the track records behind them, from one API fetch.
#[derive(Default)]
struct ApiQueue {
    items: Vec<QueueItem>,
    tracks: Vec<ytm_api::Track>,
    /// The album version that replaced the requested video.
    replaced: Option<String>,
    continuation: Option<PageToken>,
}

fn fetch_api_queue(
    shared: &Arc<Shared>,
    video_id: &str,
    playlist_id: Option<&str>,
    chosen_video: Option<&str>,
    cancel: &Arc<AtomicBool>,
) -> ApiQueue {
    let Some(api) = &shared.api else { return ApiQueue::default() };
    let prefer_album = shared.prefer_album_versions.load(Ordering::Relaxed);
    let mut replaced = None;
    let cancel_token = Cancellation::new();
    let mut items = Vec::new();
    let mut tracks = Vec::new();
    let mut page = None;
    for attempt in 0..2 {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let video = if attempt == 0 { Some(video_id) } else { None };
        let playlist = if attempt == 0 { playlist_id } else { None };
        let result = block_on(api.queue(video, playlist, page.clone(), &cancel_token));
        let Ok(mut page_result) = result else { break };
        if prefer_album {
            let swapped = use_album_versions(&mut page_result, chosen_video);
            if attempt == 0 && swapped.as_deref() == Some(video_id) {
                replaced = page_result.current.as_ref().map(|track| track.video_id.clone());
            }
        }
        if attempt == 0
            && items.is_empty()
            && let Some(current) = page_result.current.as_ref()
            && current.video_id == replaced.as_deref().unwrap_or(video_id)
        {
            tracks.push(current.clone());
            items.push(queue_item_from_track(current.clone()));
        }
        for id in &page_result.episodes {
            shared.note_episode(id, "");
        }
        for id in &page_result.own_uploads {
            shared.resolver.own_upload(id);
        }
        for entry in page_result.up_next {
            tracks.push(entry.track.clone());
            items.push(queue_item_from_api(entry));
        }
        page = page_result.continuation;
        // Later pages are fetched as the queue runs out.
        if page.is_none() || items.len() > EXTEND_WHEN_LEFT {
            break;
        }
    }
    ApiQueue { items, tracks, replaced, continuation: page }
}

/// Puts the album version in place of every video entry that has one, except
/// the video the user picked as a video. Returns the current entry's old id when
/// it was replaced.
fn use_album_versions(
    page: &mut ytm_api::model::QueuePage,
    chosen_video: Option<&str>,
) -> Option<String> {
    let albums = std::mem::take(&mut page.album_versions);
    let album_of = |id: &str| {
        albums
            .iter()
            .find(|(video, _)| video == id && chosen_video != Some(id))
            .map(|(_, album)| album.clone())
    };
    for entry in &mut page.up_next {
        if let Some(album) = album_of(&entry.track.video_id) {
            entry.track = album;
        }
    }
    let current = page.current.as_mut()?;
    let album = album_of(&current.video_id)?;
    Some(std::mem::replace(current, album).video_id)
}

fn queue_item_from_api(entry: ytm_api::model::QueueEntry) -> QueueItem {
    queue_item_from_track(entry.track)
}

fn queue_item_from_track(track: ytm_api::Track) -> QueueItem {
    let thumbnails = track
        .artwork
        .as_ref()
        .and_then(|art| {
            art.url_str().map(|url| {
                vec![Thumbnail { url: url.to_owned(), width: art.width, height: art.height }]
            })
        })
        .unwrap_or_default();
    let thumbnails = thumbnails.into_iter().take(8).collect();
    QueueItem {
        video_id: track.video_id.chars().take(128).collect(),
        title: track.title.chars().take(300).collect(),
        author: track
            .artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
            .chars()
            .take(300)
            .collect(),
        duration: track.duration_secs.unwrap_or(0),
        selected: false,
        podcast: None,
        thumbnails,
        counterparts: None,
    }
}

/// Opens the right decoder source for `stream`: HLS playlist or ranged media.
pub(crate) fn open_stream_decoder(
    http: &Http,
    stream: &ResolvedStream,
    stop: Arc<AtomicBool>,
    allow_loopback: bool,
) -> Result<StreamDecoder, NativeAudioError> {
    if stream.hls {
        let (source, failure, stats) = HlsSource::new(
            http.clone(),
            stream.url.clone(),
            stream.user_agent.clone(),
            stop,
            allow_loopback,
        );
        StreamDecoder::open_hls(source, failure, stats)
    } else {
        let (source, failure, stats) = RangedSource::new(
            http.clone(),
            stream.url.clone(),
            stream.user_agent.clone(),
            stream.content_length,
            stop,
        );
        StreamDecoder::open(source, failure, stats, Some(&stream.mime_type))
    }
}

pub(crate) fn prepare_playback(
    shared: &Arc<Shared>,
    stream: &ResolvedStream,
    stop: Arc<AtomicBool>,
    at_click: bool,
) -> Result<PreparedPlayback, NativeAudioError> {
    // Only the decoder/container is prepared ahead of time (preload). The output
    // sink is opened when the track actually starts, so preloading the next
    // track never opens a second output device stream while one is playing.
    // The one point every new stream passes on its way to the decoder.
    let asked_again;
    let stream = if shared.resolver.lacks_account(stream) {
        ytm_log::warn!(
            "playback: a stream from the ordinary route was about to play with an account \
             signed in; asking again with the account"
        );
        let mut request = shared.resolve_request(&stream.video_id);
        request.cancel = Some(Arc::clone(&stop));
        asked_again = as_click(|| shared.resolver.resolve(&request))?;
        // Still the ordinary route: not played, and not asked a third time.
        if shared.resolver.lacks_account(&asked_again) {
            ytm_log::warn!("playback: the second answer is not from the account either");
            return Err(ResolutionError::SessionMissing.into());
        }
        validate_media_url(&asked_again.url, shared.allow_loopback)
            .map_err(NativeAudioError::Resolution)?;
        &asked_again
    } else {
        stream
    };
    let opened = std::time::Instant::now();
    let decoder =
        open_stream_decoder(&shared.http, stream, Arc::clone(&stop), shared.allow_loopback)
            .inspect_err(|error| {
                // The engine asks once for a fresh address; this is for the log.
                if matches!(error, NativeAudioError::StreamRejected { status: 403, .. }) {
                    crate::trace::stage(format_args!(
                        "stage=refused age_ms={}",
                        opened.elapsed().as_millis()
                    ));
                    crate::http::trace_address(&stream.url, None);
                }
            })?;
    if at_click {
        shared.metrics.mark_ready();
    }
    Ok(PreparedPlayback::new(stream.clone(), decoder, stop))
}

fn play(
    shared: &Arc<Shared>,
    prepared: PreparedPlayback,
    control: &Arc<PlaybackControl>,
    start_ms: u64,
    tx: &Sender<Msg>,
    session: u64,
) -> Result<(), NativeAudioError> {
    let advance = |advance: Advance| {
        let _ = tx.send(Msg::Advanced { session, advance: Box::new(advance) });
    };
    let upgraded = |stream: ResolvedStream| {
        let _ = tx.send(Msg::Upgraded { session, stream: Box::new(stream) });
    };
    player::run(shared, prepared, control, start_ms, &advance, &upgraded)
}

/// Tells the worker how a playback thread ended.
fn report(
    result: Result<(), NativeAudioError>,
    metrics: &PlaybackMetrics,
    tx: &Sender<Msg>,
    session: u64,
) {
    match result {
        Ok(()) => {
            metrics.set_ended(true);
            let _ = tx.send(Msg::PlaybackEnded { session });
        }
        Err(NativeAudioError::Cancelled) => {}
        Err(error) => {
            let _ = tx.send(Msg::PlaybackError { session, error });
        }
    }
}

/// Helper used by the playback thread to map a decoder/source failure.
#[allow(dead_code)]
fn source_failure_or(
    failure: &Arc<Mutex<Option<NativeAudioError>>>,
    fallback: impl FnOnce() -> String,
) -> NativeAudioError {
    take_stream_failure(failure, fallback)
}

/// Converts a raw `Command` error into the core contract error (used by the backend).
pub fn command_error_to_core(error: NativeAudioError) -> ytm_core::CoreError {
    error.into()
}

/// Re-export for the backend to check resolution errors in tests.
pub fn resolution_stopped(error: &NativeAudioError) -> bool {
    matches!(
        error,
        NativeAudioError::Resolution(ResolutionError::BotCheck { .. })
            | NativeAudioError::Resolution(ResolutionError::Stopped { .. })
    )
}

#[cfg(test)]
mod album_tests {
    use super::*;

    #[test]
    fn a_song_row_takes_the_album_version_and_a_chosen_video_stays() {
        let api = ytm_api::DemoApi::new();
        let page =
            block_on(api.queue(Some("demo_track_01"), None, None, &Cancellation::new())).unwrap();
        let mut page = page;
        let mut album = page.current.clone().unwrap();
        album.video_id = "album".to_owned();
        page.album_versions = vec![("demo_track_01".to_owned(), album)];
        let mut chosen = page.clone();

        assert_eq!(use_album_versions(&mut page, None).as_deref(), Some("demo_track_01"));
        assert_eq!(page.current.unwrap().video_id, "album");
        assert_eq!(use_album_versions(&mut chosen, Some("demo_track_01")), None);
        assert_eq!(chosen.current.unwrap().video_id, "demo_track_01");
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn an_account_with_only_a_datasync_id_is_confirmed() {
        let session = Session::from_cookie_header("SAPISID=synthetic").with_account(
            ytm_api::AccountProfile {
                name: "A".to_owned(),
                handle: None,
                channel_id: None,
                datasync_id: Some("DS_A".to_owned()),
                avatar: None,
                is_premium: false,
                membership_unknown: false,
            },
        );
        assert!(session_is_confirmed(&session));
        assert!(session_identity(&session).is_some_and(|id| id.starts_with("DS_A|")));
    }
}

#[cfg(test)]
mod seek_tests {
    use super::*;

    #[test]
    fn of_a_burst_of_seeks_only_the_last_is_made() {
        let control = PlaybackControl::new(50, false, Arc::default());
        control.request_seek(1);
        assert_eq!(control.take_seek(), Some(1), "one alone is made at once");
        for ms in 2..32 {
            control.request_seek(ms);
            assert_eq!(control.take_seek(), None);
        }
        assert!(control.seeking() && control.seek_pending());
        std::thread::sleep(SEEK_SETTLE + Duration::from_millis(50));
        assert_eq!(control.take_seek(), Some(31));
    }
}
