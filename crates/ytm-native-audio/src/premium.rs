//! "Premium quality": an opt-in route for itag 774/141 over the YouTube Music
//! web client with the user's own session. Off by default.
//!
//! With the switch on and an account signed in, every song is asked for with
//! the account and plays from that reply alone, from the first second: the
//! highest of its formats the quality setting allows. The signed-out route is
//! not asked, not even after a refusal or a failure. A click waits for the
//! answer; a passing network or server failure is tried [`TRIES`] times.
//!
//! An account that is offered no Premium format for [`MISS_LIMIT`] songs in a
//! row, and was offered none before, has the route off until the app restarts
//! and the signed-out route plays. A bot check, account warning or block is
//! returned unchanged and stops the engine. The engine's stop, which the rest
//! of the app also sets, and a stop of either route all count: nothing is sent
//! while stopped. No attestation token is made or sent, and cookies go to the
//! YouTube API host only.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ytm_api::Session;

use crate::config::AccountMode;
use crate::error::{NativeAudioError, ResolutionError};
use crate::fallback::StopCell;
use crate::quality::QualityPreference;
use crate::resolver::{
    InnerTubeResolver, ResolveRequest, ResolvedStream, StreamResolver, with_send_check,
};
use crate::script::{QuickJsRunner, ScriptError, ScriptSolver, script_error_to_resolution};

/// Label of the switch.
pub const SWITCH_LABEL: &str = "Premium quality";
/// Text that must stand next to the switch.
pub const SWITCH_TEXT: &str = "Plays about 256 kbps when your account offers it. This uses your real \
YouTube account through an unofficial client, and YouTube may block accounts that do this.";

const NOT_OFFERED: &str = "the Premium formats were not offered";
/// Songs in a row without a Premium format before the route stops asking.
pub const EPISODES: usize = 4000;
const MISS_LIMIT: u32 = 3;

impl PremiumStatus {
    /// The status line shown in Settings.
    pub fn line(&self) -> String {
        match self {
            Self::Off => "Off.".to_owned(),
            Self::OffForSession(reason) if reason == NOT_OFFERED => {
                format!(
                    "Not offered for the last {MISS_LIMIT} songs, so songs play in normal quality. \
                     Off until you restart."
                )
            }
            Self::OffForSession(reason) => {
                format!("Turned off until you restart: {}.", reason.trim_end_matches('.'))
            }
            Self::Stopped(reason) => {
                format!("Stopped by YouTube: {}.", reason.trim_end_matches('.'))
            }
            Self::NoAccount => "On. Sign in to use it.".to_owned(),
            Self::Preparing => {
                "Preparing, about 15 seconds once per YouTube player update.".to_owned()
            }
            Self::Waiting => "On. It prepares when the next song is queued.".to_owned(),
            Self::Active => "Active.".to_owned(),
            Self::Normal => {
                "This song was not asked for with your account, so it plays in normal quality."
                    .to_owned()
            }
            Self::NotOffered => "YouTube offers no higher quality for this song.".to_owned(),
            Self::StartedSignedOut => {
                "Started before you signed in. Plays in higher quality next time.".to_owned()
            }
            Self::NotOfferedEpisode => {
                "YouTube offers no higher quality for this episode.".to_owned()
            }
            Self::BySetting => {
                "YouTube offers a higher quality for this song, but your Quality or \
                                Format setting leaves it out."
                    .to_owned()
            }
            Self::Unplayable => "YouTube lists a higher quality for this song, but in a form this \
                                 app cannot play."
                .to_owned(),
        }
    }
}

/// Formats only this route asks for.
pub const PREMIUM_ITAGS: [u32; 2] = [774, 141];

/// Tries at a passing network or server failure, and the waits between them.
pub const TRIES: usize = 3;
const WAITS: [Duration; TRIES - 1] = [Duration::from_secs(1), Duration::from_secs(3)];
/// The longest a click waits to learn who is signed in.
const ACCOUNT_WAIT: Duration = Duration::from_secs(10);
/// The longest a click waits for the player script or a request under way.
const PREPARE_WAIT: Duration = Duration::from_secs(30);
/// Songs whose answer is remembered for the status line.
const RECORDS: usize = 64;
/// Addresses kept, so that replaying or going back to a song asks nothing.
const AHEAD_KEPT: usize = 16;

/// The `expire` time (Unix seconds) a media address names, if any.
fn expiry(url: &str) -> Option<u64> {
    url.split_once('?')?.1.split('&').find_map(|pair| pair.strip_prefix("expire=")?.parse().ok())
}

fn expired(at: Option<u64>) -> bool {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    at.is_some_and(|at| now >= at)
}

/// What the settings page can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PremiumStatus {
    /// The switch is off.
    Off,
    /// No verified account.
    NoAccount,
    /// The solver is being prepared; tracks play signed out meanwhile.
    Preparing,
    /// Tracks are asked for with the account.
    Active,
    /// YouTube's answer for the current song lists no Premium format.
    NotOffered,
    /// The same for a podcast episode.
    NotOfferedEpisode,
    /// The song started before the sign-in and keeps its stream for now.
    StartedSignedOut,
    /// A Premium format was there; the quality settings chose another one.
    BySetting,
    /// A Premium format was listed, but in a form this app cannot play.
    Unplayable,
    /// On, but the current song is not a Premium stream.
    Normal,
    /// Turned off until the app restarts.
    OffForSession(String),
    /// On and ready to prepare; that happens when the next song is queued.
    Waiting,
    /// YouTube refused (bot check, account warning or block).
    Stopped(String),
}

pub(crate) fn is_premium_itag(itag: u32) -> bool {
    PREMIUM_ITAGS.contains(&itag)
}

/// A podcast episode or other long recording never has a Premium format, so
/// it says nothing about what the account gets for music.
fn spoken(stream: &ResolvedStream) -> bool {
    stream.audio.episode || stream.duration_ms.is_some_and(|ms| ms >= 20 * 60 * 1000)
}

/// Why `stream` is not in a Premium format; `None` when it is.
fn shortfall(stream: &ResolvedStream) -> Option<PremiumStatus> {
    if PREMIUM_ITAGS.contains(&stream.itag) {
        None
    } else if !stream.signed_in {
        Some(PremiumStatus::Normal)
    } else if stream.audio.premium_usable {
        Some(PremiumStatus::BySetting)
    } else if stream.audio.offered.iter().any(|itag| PREMIUM_ITAGS.contains(itag)) {
        Some(PremiumStatus::Unplayable)
    } else if stream.audio.episode {
        Some(PremiumStatus::NotOfferedEpisode)
    } else {
        Some(PremiumStatus::NotOffered)
    }
}

/// One log line for a song that starts. No titles and no ids.
pub(crate) fn log_start(stream: &ResolvedStream) {
    let reason = match shortfall(stream) {
        None => "premium format",
        Some(PremiumStatus::BySetting) => "quality or format setting",
        Some(PremiumStatus::Unplayable) => "premium format listed but not playable",
        Some(PremiumStatus::NotOffered | PremiumStatus::NotOfferedEpisode) => {
            "no premium format in the reply"
        }
        Some(_) => "not asked with the account",
    };
    ytm_log::info!(
        "playback: start client={} signed_in={} itag={} offered={:?} reason={reason}",
        stream.client_label,
        if stream.signed_in { "yes" } else { "no" },
        stream.itag,
        stream.audio.offered
    );
}

/// A solver that can do its expensive work before it is needed.
pub trait PreparingSolver: ScriptSolver {
    /// Whether a track can be solved now without the expensive preparation.
    fn ready(&self) -> bool;
    /// Does the preparation for the current player version.
    fn prepare(&self) -> Result<(), ScriptError>;
}

impl PreparingSolver for QuickJsRunner {
    fn ready(&self) -> bool {
        self.is_prepared()
    }

    fn prepare(&self) -> Result<(), ScriptError> {
        self.prepare_player()
    }
}

/// Why the route is off, shared by every engine of one app run.
pub type Latch = Arc<Mutex<Option<String>>>;

/// A solved-ahead answer for one queued track.
#[derive(Clone)]
enum Ahead {
    Ready(ResolvedStream),
    Refused(ResolutionError),
}

#[derive(Default)]
struct State {
    enabled: bool,
    /// The quality settings, for addresses solved ahead.
    preference: QualityPreference,
    session: Option<Session>,
    preparing: bool,
    /// Tracks whose current URL came from this route, with its expiry.
    served: Vec<(String, Option<u64>)>,
    /// Addresses (or final answers) solved ahead.
    ahead: Vec<(String, Ahead)>,
    /// Songs in a row without a Premium format.
    misses: u32,
    /// Songs the account's answer gave no Premium stream for, and why.
    missed: Vec<(String, PremiumStatus)>,
    /// The account the records above and below belong to.
    identity: Option<String>,
    /// The track being solved ahead.
    pending: Option<String>,
    /// Changes with the account, so a late answer for another one is dropped.
    account_generation: u64,
    /// The user's own uploads: these need the account.
    uploads: Vec<String>,
    /// Known podcast episodes: like long recordings, they say nothing about
    /// what the account gets for music.
    episodes: HashSet<String>,
    /// The song still playing the stream it got before the sign-in.
    early: Option<String>,
    /// Cancels account requests made ahead; replaced after each cancellation.
    cancel: Arc<AtomicBool>,
    /// An account is signed in and its check has not finished.
    checking: bool,
    /// The account was offered a Premium format at least once.
    offered: bool,
}

/// The resolver that owns the route and passes everything else through.
pub struct PremiumResolver {
    /// Replies without a Premium format where one was to be expected.
    formats_missing: std::sync::atomic::AtomicU64,
    base: Arc<dyn StreamResolver>,
    pub(crate) premium: InnerTubeResolver,
    solver: Arc<dyn PreparingSolver>,
    off: Latch,
    state: Mutex<State>,
    /// Bumped on every change the settings page shows.
    revision: AtomicU64,
    waker: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// The engine's stop, once the engine holds this route.
    engine_stop: OnceLock<StopCell>,
    /// Tells the engine about a stop met in the background.
    on_stop: OnceLock<Box<dyn Fn(ResolutionError) + Send + Sync>>,
}

impl PremiumResolver {
    /// Wraps `base`. `premium` must be a resolver for the premium client only
    /// that uses `solver`.
    pub fn new(
        base: Arc<dyn StreamResolver>,
        premium: InnerTubeResolver,
        solver: Arc<dyn PreparingSolver>,
        off: Latch,
    ) -> Arc<Self> {
        Arc::new(Self {
            formats_missing: std::sync::atomic::AtomicU64::new(0),
            base,
            premium,
            solver,
            off,
            state: Mutex::default(),
            revision: AtomicU64::new(0),
            waker: OnceLock::new(),
            engine_stop: OnceLock::new(),
            on_stop: OnceLock::new(),
        })
    }

    /// Calls `waker` after every state change (the app repaints; nothing polls).
    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        let _ = self.waker.set(Box::new(waker));
    }

    /// The engine's side: the stop to obey, and where to report one met here
    /// with no click waiting for the answer.
    pub(crate) fn connect_stop(
        &self,
        cell: StopCell,
        report: impl Fn(ResolutionError) + Send + Sync + 'static,
    ) {
        let _ = self.engine_stop.set(cell);
        let _ = self.on_stop.set(Box::new(report));
    }

    fn report_stop(&self, error: ResolutionError) {
        if let Some(report) = self.on_stop.get() {
            report(error);
        }
    }

    /// Grows when a reply the account was expected to get a Premium format in
    /// had none: one sign that its cookies are no longer taken in full. Uploads,
    /// live and spoken audio never count, nor do refusals.
    pub fn formats_missing(&self) -> u64 {
        self.formats_missing.load(Ordering::SeqCst)
    }

    /// Changes with every state change.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Records a change. Never call with the state lock held.
    pub fn changed(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        if let Some(waker) = self.waker.get() {
            waker();
        }
    }

    /// The latch of this app run.
    pub fn app_latch() -> Latch {
        static LATCH: OnceLock<Latch> = OnceLock::new();
        Arc::clone(LATCH.get_or_init(Latch::default))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn off_reason(&self) -> Option<String> {
        self.off.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(crate) fn turn_off(&self, reason: &str) {
        crate::trace::stage(format_args!("stage=premium off: {reason}"));
        self.off.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(|| reason.to_owned());
        cancel_ahead(&mut self.state());
        self.changed();
    }

    /// The quality settings; addresses solved under other ones are dropped.
    pub fn set_preference(&self, preference: QualityPreference) {
        let mut state = self.state();
        if state.preference != preference {
            state.preference = preference;
            state.ahead.clear();
        }
    }

    /// The quality settings in force.
    pub(crate) fn preference(&self) -> QualityPreference {
        self.state().preference
    }

    /// The user's switch.
    pub fn set_enabled(self: &Arc<Self>, enabled: bool) {
        let was = {
            let mut state = self.state();
            if !enabled {
                cancel_ahead(&mut state);
            }
            std::mem::replace(&mut state.enabled, enabled)
        };
        if was != enabled {
            self.changed();
        }
    }

    /// Whether the switch is on.
    pub fn enabled(&self) -> bool {
        self.state().enabled
    }

    /// The confirmed session, or `None` after sign-out or while the account
    /// is still being checked. Renewed cookies of the same account keep what
    /// is known about its songs.
    pub(crate) fn set_account(self: &Arc<Self>, session: Option<Session>, checking: bool) {
        {
            let identity = session.as_ref().and_then(crate::engine::session_identity);
            let mut state = self.state();
            let same = match (&session, &identity) {
                (Some(_), Some(id)) => state.identity.as_ref() == Some(id),
                (None, _) => checking && state.identity.is_some(),
                _ => false,
            };
            state.session = session;
            state.checking = checking;
            if !same {
                cancel_ahead(&mut state);
                state.identity = identity;
                state.account_generation += 1;
                state.ahead.clear();
                state.served.clear();
                state.uploads.clear();
                state.offered = false;
                state.misses = 0;
                state.missed.clear();
            }
        }
        self.changed();
    }

    /// Supplies a synthetic session (tests; the app's session comes through the
    /// engine's `set_session`, which only passes confirmed accounts).
    #[doc(hidden)]
    pub fn set_account_for_test(self: &Arc<Self>, session: Session) {
        self.set_account(Some(session), false);
    }

    pub(crate) fn account(&self) -> Option<Session> {
        self.state()
            .session
            .clone()
            .filter(|session| session.is_signed_in() && session.account_context_valid())
    }

    /// Why requests are stopped: by the engine (and so by any part of the app)
    /// or by either route.
    fn stopped(&self) -> Option<String> {
        self.engine_stop
            .get()
            .and_then(StopCell::reason)
            .or_else(|| self.premium.stop_message())
            .or_else(|| self.base.stop_message())
    }

    /// What is happening now.
    pub fn status(&self) -> PremiumStatus {
        if let Some(reason) = self.stopped() {
            PremiumStatus::Stopped(reason)
        } else if !self.enabled() {
            PremiumStatus::Off
        } else if let Some(reason) = self.off_reason() {
            PremiumStatus::OffForSession(reason)
        } else if self.account().is_none() {
            PremiumStatus::NoAccount
        } else if self.solver.ready() {
            PremiumStatus::Active
        } else if self.state().preparing {
            PremiumStatus::Preparing
        } else {
            PremiumStatus::Waiting
        }
    }

    /// [`Self::status`] as it applies to the song now playing: only a stream
    /// this route handed out is called Premium.
    pub fn status_for(&self, video_id: Option<&str>) -> PremiumStatus {
        let status = self.status();
        let Some(id) = video_id else { return status };
        let state = self.state();
        if state.early.as_deref() == Some(id)
            && matches!(
                status,
                PremiumStatus::Active | PremiumStatus::Waiting | PremiumStatus::Preparing
            )
        {
            return PremiumStatus::StartedSignedOut;
        }
        if !matches!(status, PremiumStatus::Active | PremiumStatus::Waiting) {
            return status;
        }
        if let Some((_, why)) = state.missed.iter().find(|(missed, _)| missed == id) {
            match why {
                PremiumStatus::NotOffered if state.episodes.contains(id) => {
                    PremiumStatus::NotOfferedEpisode
                }
                why => why.clone(),
            }
        } else if state.served.iter().any(|(served, _)| served == id) {
            PremiumStatus::Active
        } else {
            PremiumStatus::Normal
        }
    }

    /// Whether a verified account is signed in.
    pub fn signed_in(&self) -> bool {
        self.account().is_some()
    }

    /// Starts preparing the solver in the background. For the owner switching
    /// Premium on; otherwise it happens when the next song is queued.
    pub fn prepare(self: &Arc<Self>) {
        self.prepare_ahead();
    }

    /// Prepares the solver in the background, never on the way to a track.
    fn prepare_ahead(self: &Arc<Self>) {
        if self.stopped().is_some() {
            return;
        }
        {
            let mut state = self.state();
            if !state.enabled
                || state.preparing
                || state.session.is_none()
                || self.off_reason().is_some()
            {
                return;
            }
            state.preparing = true;
        }
        self.changed();
        let this = Arc::clone(self);
        let spawned =
            std::thread::Builder::new().name("ytm-premium-prepare".into()).spawn(move || {
                // Checked again here: the download must not follow a stop, a
                // sign-out or the switch going off.
                if this.allowed()
                    && this.account().is_some()
                    && this.stopped().is_none()
                    && !this.solver.ready()
                    && let Err(error) = this.solver.prepare()
                {
                    let reason = format!("the solver could not be prepared: {error}");
                    // A refused script download is a block.
                    let error = script_error_to_resolution(error, "web_music");
                    if error.is_stop_signal() {
                        this.report_stop(error);
                    }
                    // The route stays on: each song says what is wrong.
                    ytm_log::warn!("premium: {reason}");
                }
                this.warm_visitor();
                this.state().preparing = false;
                this.changed();
            });
        if spawned.is_err() {
            self.state().preparing = false;
        }
    }

    /// The visitor id of the account requests, asked for ahead if the session
    /// brings none.
    fn warm_visitor(self: &Arc<Self>) {
        let generation = self.state().account_generation;
        let Some(session) = self.account() else { return };
        if !self.may_send(generation) {
            return;
        }
        let this = Arc::clone(self);
        let may_send = move || this.may_send(generation);
        if let Err(NativeAudioError::Resolution(error)) =
            with_send_check(may_send, || self.premium.warm_visitor(&session))
            && error.is_stop_signal()
            && !matches!(error, ResolutionError::Stopped { .. })
        {
            self.report_stop(error);
        }
    }

    fn signed_out(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        let mut request = request.clone();
        request.mode = AccountMode::SignedOut;
        request.session = None;
        self.base.resolve(&request)
    }
}

/// Cancels account requests made ahead. Later ones get a fresh flag.
fn cancel_ahead(state: &mut State) {
    std::mem::take(&mut state.cancel).store(true, Ordering::SeqCst);
}

/// An answer about the track itself that stays true: protection or content.
fn is_final(error: &ResolutionError) -> bool {
    error.is_content_limit()
        || matches!(
            error,
            ResolutionError::DrmProtected { .. }
                | ResolutionError::LiveUnsupported { .. }
                | ResolutionError::Unavailable { .. }
        )
}

/// The `Arc` handle the engine holds as its resolver.
pub struct PremiumRoute(pub Arc<PremiumResolver>);

impl PremiumResolver {
    fn allowed(&self) -> bool {
        self.enabled() && self.off_reason().is_none()
    }

    /// Whether the account of `generation` may still be used for Premium.
    fn may_send(&self, generation: u64) -> bool {
        self.allowed()
            && self.stopped().is_none()
            && self.account().is_some()
            && self.state().account_generation == generation
    }

    /// Solves `request` with the account, in whatever format the reply offers.
    fn with_premium(
        self: &Arc<Self>,
        request: &ResolveRequest,
        session: Session,
        generation: u64,
    ) -> Result<ResolvedStream, NativeAudioError> {
        // An upload has no Premium format: it says nothing about the account.
        let upload = self.state().uploads.contains(&request.video_id);
        let mut with_account = request.clone();
        with_account.mode = AccountMode::Session;
        // Only a profile that says "no membership" counts; no profile does not.
        let not_member = session
            .account()
            .is_some_and(|profile| !profile.is_premium && !profile.membership_unknown);
        let member = session.account().is_some_and(|profile| profile.is_premium);
        with_account.session = Some(session);
        // Asked again after the wait between requests, right before sending.
        let this = Arc::clone(self);
        let may_send = move || this.may_send(generation);
        let stream = with_send_check(may_send, || self.premium.resolve(&with_account))?;
        let why = shortfall(&stream);
        let give_up = {
            let mut state = self.state();
            state.missed.retain(|(id, _)| *id != request.video_id);
            match why {
                None => {
                    state.misses = 0;
                    state.offered = true;
                    false
                }
                Some(why) => {
                    // Only a reply without any Premium format counts.
                    let counts = why == PremiumStatus::NotOffered
                        && !upload
                        && !stream.is_live
                        && !spoken(&stream)
                        && !state.episodes.contains(&request.video_id);
                    state.missed.push((request.video_id.clone(), why));
                    let excess = state.missed.len().saturating_sub(RECORDS);
                    state.missed.drain(..excess);
                    if counts {
                        state.misses += 1;
                        // A member, or an account this run was offered one.
                        if member || state.offered {
                            self.formats_missing.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    counts && state.misses >= MISS_LIMIT && !state.offered && not_member
                }
            }
        };
        if give_up {
            self.turn_off(NOT_OFFERED);
        } else {
            self.changed();
        }
        Ok(stream)
    }

    fn serve(&self, stream: ResolvedStream) -> ResolvedStream {
        {
            let mut state = self.state();
            state.served.retain(|(id, _)| *id != stream.video_id);
            state.served.push((stream.video_id.clone(), expiry(&stream.url)));
            let excess = state.served.len().saturating_sub(RECORDS);
            state.served.drain(..excess);
        }
        self.changed();
        stream
    }

    /// Solves the next queued track in the background.
    fn solve_ahead(self: &Arc<Self>, video_id: &str) {
        let Some(session) = self.account() else { return };
        if !self.allowed() || self.stopped().is_some() {
            return;
        }
        if !self.solver.ready() {
            return self.prepare_ahead();
        }
        let (generation, cancel) = {
            let mut state = self.state();
            state.ahead.retain(
                |(_, answer)| !matches!(answer, Ahead::Ready(s) if expired(expiry(&s.url))),
            );
            if state.pending.is_some()
                || state.uploads.iter().any(|id| id == video_id)
                || state.ahead.iter().any(|(id, _)| id == video_id)
            {
                return;
            }
            state.pending = Some(video_id.to_owned());
            (state.account_generation, Arc::clone(&state.cancel))
        };
        let this = Arc::clone(self);
        let video_id = video_id.to_owned();
        let spawned = std::thread::Builder::new()
            .name("ytm-premium-ahead".into())
            .spawn(move || this.solve(video_id, session, generation, cancel));
        if spawned.is_err() {
            self.state().pending = None;
        }
    }

    /// Asks for `video_id`, which is `pending`, and keeps the answer.
    fn solve(
        self: &Arc<Self>,
        video_id: String,
        session: Session,
        generation: u64,
        cancel: Arc<AtomicBool>,
    ) {
        let request = ResolveRequest {
            video_id: video_id.clone(),
            mode: AccountMode::Session,
            session: None,
            cancel: Some(Arc::clone(&cancel)),
            quality: self.preference(),
        };
        // Signed out, switched off or stopped since this was queued.
        let wanted = self.may_send(generation) && !cancel.load(Ordering::SeqCst);
        if !wanted {
            self.state().pending = None;
            return;
        }
        let answer = match self.with_premium(&request, session, generation) {
            Ok(stream) => Some(Ahead::Ready(stream)),
            Err(NativeAudioError::Resolution(error)) if is_final(&error) => {
                Some(Ahead::Refused(error))
            }
            // Nobody is waiting for this answer, so the engine is told.
            Err(NativeAudioError::Resolution(error))
                if error.is_stop_signal() && !matches!(error, ResolutionError::Stopped { .. }) =>
            {
                self.report_stop(error);
                None
            }
            _ => None,
        };
        if self.stopped().is_some() {
            self.changed();
        }
        let mut state = self.state();
        state.pending = None;
        if state.account_generation != generation {
            return;
        }
        if let Some(answer) = answer {
            state.ahead.retain(|(id, _)| *id != video_id);
            state.ahead.push((video_id, answer));
            let excess = state.ahead.len().saturating_sub(AHEAD_KEPT);
            state.ahead.drain(..excess);
        }
    }

    /// Waits until nothing is being solved ahead (tests).
    #[doc(hidden)]
    pub fn wait_ahead(&self) {
        let until = Instant::now() + Duration::from_secs(20);
        while self.state().pending.is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The signed-in stream already in hand for a song whose miss ended the
    /// route. Not after the user switched it off or signed out.
    fn already_answered(&self, video_id: &str) -> Option<ResolvedStream> {
        if !self.enabled() || self.account().is_none() {
            return None;
        }
        let state = self.state();
        state.ahead.iter().find_map(|(id, answer)| match answer {
            Ahead::Ready(stream) if id == video_id && !expired(expiry(&stream.url)) => {
                Some(stream.clone())
            }
            _ => None,
        })
    }

    fn click(
        self: &Arc<Self>,
        request: &ResolveRequest,
    ) -> Result<ResolvedStream, NativeAudioError> {
        let skipped = || request.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst));
        let pause = || std::thread::sleep(Duration::from_millis(10));
        // Who is signed in may not be known yet: found out first.
        let until = Instant::now() + ACCOUNT_WAIT;
        let unknown = || {
            (request.mode == AccountMode::Session || self.state().checking)
                && self.account().is_none()
        };
        while self.allowed() && unknown() && !skipped() && Instant::now() < until {
            pause();
        }
        // Signed in but not checked: never the ordinary route instead, which
        // would stop after its first part.
        if self.allowed() && unknown() && !skipped() {
            return Err(ResolutionError::SessionMissing.into());
        }
        let mut tried = 0;
        loop {
            // Read before the session, so a change in between is noticed.
            let generation = self.state().account_generation;
            let Some(session) = self.account().filter(|_| self.allowed()) else {
                // The answer that turned the route off is still this song's.
                if let Some(stream) = self.already_answered(&request.video_id) {
                    return Ok(self.serve(stream));
                }
                return self.signed_out(request);
            };
            // The player script, and a request made ahead, come first.
            let until = Instant::now() + PREPARE_WAIT;
            while {
                let state = self.state();
                (state.preparing && !self.solver.ready())
                    || state.pending.as_deref() == Some(request.video_id.as_str())
            } && !skipped()
                && Instant::now() < until
            {
                pause();
            }
            if skipped() {
                return Err(NativeAudioError::Cancelled);
            }
            let ready = self
                .state()
                .ahead
                .iter()
                .find(|(id, _)| *id == request.video_id)
                .map(|(_, answer)| answer.clone());
            match ready {
                Some(Ahead::Ready(stream)) if !expired(expiry(&stream.url)) => {
                    return Ok(self.serve(stream));
                }
                Some(Ahead::Refused(error)) => return Err(error.into()),
                _ => {}
            }
            let error = match self.with_premium(request, session, generation) {
                Ok(stream) => return Ok(self.serve(stream)),
                Err(error) => error,
            };
            let passing =
                matches!(&error, NativeAudioError::Resolution(e) if e.is_server_trouble());
            match error {
                // Held back right before sending: stopped, switched off or
                // another account.
                NativeAudioError::Cancelled if !skipped() => {
                    if let Some(reason) = self.stopped() {
                        return Err(ResolutionError::Stopped { reason }.into());
                    }
                }
                error if !passing || tried + 1 >= TRIES => return Err(error),
                _ => {
                    let due = Instant::now() + WAITS[tried];
                    while Instant::now() < due && !skipped() {
                        pause();
                    }
                    tried += 1;
                }
            }
        }
    }
}

impl StreamResolver for PremiumRoute {
    fn lacks_account(&self, stream: &ResolvedStream) -> bool {
        let this = &self.0;
        !stream.signed_in && this.allowed() && (this.account().is_some() || this.state().checking)
    }

    fn retries_itself(&self) -> bool {
        self.0.allowed() && self.0.account().is_some()
    }

    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        let this = &self.0;
        if let Some(message) = this.stopped() {
            return Err(ResolutionError::Stopped { reason: message }.into());
        }
        let upload = this.state().uploads.contains(&request.video_id);
        let by_base = |session: Session| {
            let mut with_account = request.clone();
            with_account.mode = AccountMode::Session;
            with_account.session = Some(session);
            this.base.resolve(&with_account)
        };
        let result = match this.account() {
            Some(session) if upload && !this.allowed() => by_base(session),
            // An upload the music client has nothing for is asked of the other
            // signed-in client too; a stop or a restriction stays final.
            Some(session) if upload => match this.click(request) {
                Err(NativeAudioError::Resolution(
                    ResolutionError::Unavailable { .. } | ResolutionError::NoAudioFormat { .. },
                )) => by_base(session),
                other => other,
            },
            // A live station the music client has no playlist for is asked of
            // the other signed-in client too, like an upload.
            Some(session) => match this.click(request) {
                Err(NativeAudioError::Resolution(ResolutionError::LiveUnsupported { .. })) => {
                    by_base(session)
                }
                other => other,
            },
            None => this.click(request),
        };
        // The status line must show a stop as soon as it happens.
        if result.is_err() && this.stopped().is_some() {
            this.changed();
        }
        result
    }

    fn media_refused(&self, video_id: &str) {
        // Says nothing about the route: only the address is asked for afresh.
        self.renew(video_id);
    }

    fn upcoming(&self, video_id: &str) {
        self.0.solve_ahead(video_id);
    }

    fn renew(&self, video_id: &str) {
        self.0.state().ahead.retain(|(id, _)| id != video_id);
    }

    fn own_upload(&self, video_id: &str) {
        let mut state = self.0.state();
        if !state.uploads.iter().any(|id| id == video_id) {
            state.uploads.push(video_id.to_owned());
            let excess = state.uploads.len().saturating_sub(256);
            state.uploads.drain(..excess);
        }
    }

    fn started_signed_out(&self, video_id: Option<&str>) {
        let changed = {
            let mut state = self.0.state();
            let changed = state.early.as_deref() != video_id;
            state.early = video_id.map(str::to_owned);
            changed
        };
        if changed {
            self.0.changed();
        }
    }

    fn episode(&self, video_id: &str) {
        let mut state = self.0.state();
        if state.episodes.len() >= EPISODES {
            state.episodes.clear();
        }
        state.episodes.insert(video_id.to_owned());
    }

    fn clear_backoff(&self) {
        self.0.base.clear_backoff();
        self.0.premium.clear_backoff();
    }

    fn stop_message(&self) -> Option<String> {
        self.0.stopped()
    }
}

/// The route as the app uses it: the web player, solved in the helper process.
pub(crate) fn production(
    config: &crate::config::NativeAudioConfig,
    base: Arc<dyn StreamResolver>,
) -> Arc<PremiumResolver> {
    let politeness = config.politeness.clone();
    let loopback = config.allow_insecure_loopback_tests;
    let http = crate::http::Http::new(politeness.request_timeout, politeness.max_body_bytes);
    let cache = (!loopback)
        .then(ytm_core::identity::data_dir)
        .flatten()
        .map(|dir| dir.join("player-script"));
    let limits = crate::script::ScriptLimits::default();
    // Loopback test mode (debug builds only) takes the player script from the
    // fake server too: nothing may reach YouTube from a test.
    let runner = if loopback {
        let base = config.api_base_url.trim_end_matches('/').to_owned();
        QuickJsRunner::with_fetch(
            move |url, max| {
                let path = url
                    .strip_prefix("https://www.youtube.com")
                    .or_else(|| url.strip_prefix("https://music.youtube.com"))
                    .ok_or_else(|| crate::http::HttpError::network("not a test address"))?;
                http.get_text_as(&format!("{base}{path}"), max, "ytm-e2e")
            },
            limits,
        )
    } else {
        QuickJsRunner::new(http, limits)
    };
    let runner = Arc::new(runner.with_web_player().with_cache_dir(cache));
    let api =
        if loopback { config.api_base_url.clone() } else { "https://music.youtube.com".to_owned() };
    let premium = InnerTubeResolver::new(api, loopback, politeness)
        .with_script_solver(Some(Arc::clone(&runner) as Arc<dyn ScriptSolver>))
        .with_web_music_only();
    // The version the app's data client runs with, once it has read it.
    let premium = match config.api.clone() {
        Some(api) => premium.with_client_version(move || api.client_version()),
        None => premium,
    };
    PremiumResolver::new(base, premium, runner, PremiumResolver::app_latch())
}
