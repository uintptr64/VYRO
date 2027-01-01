//! The playback engine: the native audio engine behind [`PlayerBackend`], with
//! the app's rules around it — the persistent STOP marker after a block and
//! plain failure messages.
//!
//! Nothing here waits for audio, network or a lock held across either, so the
//! UI thread and the controller may call it freely.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, mpsc};
use std::time::Duration;

use ytm_api::client::InnerTubeClient;
use ytm_api::{MusicApi, PlayStop, Session};
use ytm_core::testing::block_on;
use ytm_core::{
    BoxFuture, Command, CoreError, Event, EventBus, PlayerBackend, PlayerState, Subscription,
};
use ytm_native_audio::{
    AccountMode, FallbackRequest, LoudnessSetting, LoudnessStatus, NativeAudioBackend,
    NativeAudioConfig, OutputConfig, PolitenessConfig, WebPlayerHandoff,
};
use ytm_ui::{Toast, ToastKind};

use crate::channel::UiChannel;
use crate::discover::book::TrackBook;

/// Stop marker file name inside the app's own user-data directory.
pub const NATIVE_STOP_FILE: &str = "native-audio-STOP";

/// Longest a play command waits for the stored sign-in to be read.
const HOLD_LIMIT: Duration = Duration::from_secs(30);

/// Said instead of "try again" once YouTube has rejected the sign-in.
const SIGN_IN_AGAIN: &str = "Your sign-in expired. Sign in again to keep playing.";

/// Longest quitting waits for the engine to stop.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// The audio quality settings as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioSettings {
    /// `playback.audioQuality`.
    pub level: String,
    /// `playback.audioFormat`.
    pub format: String,
    /// `playback.premiumQuality`.
    pub premium: bool,
    /// `playback.preferAlbumVersions`.
    pub prefer_album_versions: bool,
    /// `playback.transition`.
    pub transition: String,
    /// `playback.crossfadeSeconds`.
    pub crossfade_seconds: i64,
    /// `playback.speed`, 0.5x–2.0x (1.0 is normal).
    pub speed: f32,
    /// `playback.loudnessNormalization`, boost-only loudness normalization.
    pub loudness_normalization: bool,
    /// `playback.loudnessTargetLufs`, integrated loudness target (-20..=-10).
    pub loudness_target_lufs: f64,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            level: "best".to_owned(),
            format: "auto".to_owned(),
            premium: true,
            prefer_album_versions: true,
            transition: "smart".to_owned(),
            crossfade_seconds: 6,
            speed: ytm_core::speed::DEFAULT_PLAYBACK_SPEED,
            loudness_normalization: true,
            loudness_target_lufs: f64::from(ytm_native_audio::loudness::DEFAULT_TARGET_LUFS),
        }
    }
}

/// Reads `playback.speed`, clamping a hand-edited out-of-range number and
/// falling back to `default` for a missing or non-numeric value.
fn stored_playback_speed(store: &ytm_store::SettingsStore, default: f32) -> f32 {
    match store.get_f64("playback.speed") {
        Some(value) if value.is_finite() => {
            let low = f64::from(ytm_core::speed::MIN_PLAYBACK_SPEED);
            let high = f64::from(ytm_core::speed::MAX_PLAYBACK_SPEED);
            value.clamp(low, high) as f32
        }
        _ => default,
    }
}

/// Reads `playback.loudnessTargetLufs`, clamping a hand-edited out-of-range
/// value and falling back to `default` for a missing or non-numeric value.
fn stored_loudness_target(store: &ytm_store::SettingsStore, default: f64) -> f64 {
    match store.get_f64("playback.loudnessTargetLufs") {
        Some(value) if value.is_finite() => value.clamp(
            f64::from(ytm_native_audio::loudness::MIN_TARGET_LUFS),
            f64::from(ytm_native_audio::loudness::MAX_TARGET_LUFS),
        ),
        _ => default,
    }
}

impl AudioSettings {
    /// Reads the settings; anything missing or odd is the default.
    pub fn from_store(store: &ytm_store::SettingsStore) -> Self {
        let default = Self::default();
        Self {
            level: store.get_string("playback.audioQuality").unwrap_or(default.level),
            format: store.get_string("playback.audioFormat").unwrap_or(default.format),
            premium: store.get_bool("playback.premiumQuality").unwrap_or(default.premium),
            prefer_album_versions: store.get_bool("playback.preferAlbumVersions").unwrap_or(true),
            transition: store.get_string("playback.transition").unwrap_or(default.transition),
            crossfade_seconds: store
                .get_number("playback.crossfadeSeconds")
                .unwrap_or(default.crossfade_seconds),
            speed: stored_playback_speed(store, default.speed),
            loudness_normalization: store
                .get_bool("playback.loudnessNormalization")
                .unwrap_or(default.loudness_normalization),
            loudness_target_lufs: stored_loudness_target(store, default.loudness_target_lufs),
        }
    }

    /// The loudness setting for the native engine.
    fn loudness(&self) -> LoudnessSetting {
        LoudnessSetting::from_setting(self.loudness_normalization, self.loudness_target_lufs)
    }

    fn preference(&self) -> ytm_native_audio::quality::QualityPreference {
        use ytm_native_audio::quality::{
            FormatPreference, QualityLevel, QualityPreference, premium_streams_available,
        };
        QualityPreference {
            level: QualityLevel::from_id(&self.level),
            format: FormatPreference::from_id(&self.format),
            premium: self.premium && premium_streams_available(),
        }
    }
}

/// What the native engine is playing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NowPlaying {
    /// For example `Opus · 141 kbps · 48 kHz`.
    pub summary: String,
    /// Why the wish could not be met, in one line.
    pub note: Option<String>,
    /// The song was chosen under other settings.
    pub outdated: bool,
    /// The preference in force when the song was chosen.
    pub preference: ytm_native_audio::quality::QualityPreference,
}

/// Whether a route that can be offered Premium formats is built in.
pub fn premium_streams_available() -> bool {
    ytm_native_audio::quality::premium_streams_available()
}

/// What the app needs from the engine beyond [`PlayerBackend`]. Implemented by
/// the native engine and by test fakes. No method may block.
pub trait Engine: PlayerBackend {
    /// Supplies or clears the signed-in session.
    fn set_session(&self, session: Option<Session>);
    /// Allows requests again after the user reset a block.
    fn clear_block(&self);
    /// Stops playing and preloading until [`Self::clear_block`].
    fn halt(&self, _reason: &str) {}
    /// Applies the audio quality settings, from the next track on.
    fn set_audio_settings(&self, _audio: &AudioSettings) {}
    /// Applies a playback speed live to the current track.
    fn set_playback_speed(&self, _speed: f32) {}
    /// Restarts the current song under the current settings.
    fn apply_audio_quality_now(&self) {}
    /// The format really playing.
    fn now_playing(&self) -> Option<NowPlaying> {
        None
    }
    /// Measurement and boost of the current track, for Settings.
    fn loudness_status(&self) -> Option<LoudnessStatus> {
        None
    }
    /// The computer is going to sleep.
    fn suspend(&self) {}
    /// The computer woke up again.
    fn resume_after_suspend(&self) {}
    /// The Premium quality route (status and test), when the engine has one.
    fn premium(&self) -> Option<Arc<ytm_native_audio::premium::PremiumResolver>> {
        None
    }
}

impl Engine for NativeAudioBackend {
    fn set_session(&self, session: Option<Session>) {
        // Public tracks always resolve signed out, without cookies, also while
        // signed in. The engine only needs the session to stop playback when
        // the account signs out or changes.
        NativeAudioBackend::set_session(self, session);
    }

    fn clear_block(&self) {
        NativeAudioBackend::clear_block(self);
    }

    fn halt(&self, reason: &str) {
        NativeAudioBackend::halt(self, reason);
    }

    fn set_audio_settings(&self, audio: &AudioSettings) {
        self.set_quality(audio.preference());
        self.set_prefer_album_versions(audio.prefer_album_versions);
        self.set_transition(ytm_native_audio::transition::TransitionSetting::from_setting(
            &audio.transition,
            audio.crossfade_seconds,
        ));
        self.set_speed(audio.speed);
        self.set_loudness(audio.loudness());
    }

    fn set_playback_speed(&self, speed: f32) {
        NativeAudioBackend::set_speed(self, speed);
    }

    fn apply_audio_quality_now(&self) {
        NativeAudioBackend::apply_quality_now(self);
    }

    fn now_playing(&self) -> Option<NowPlaying> {
        let playing = self.now_playing_audio()?;
        Some(NowPlaying {
            summary: playing.summary(),
            // Filled in by the player, which knows what is wanted now.
            outdated: false,
            preference: playing.preference,
            note: playing.note,
        })
    }

    fn loudness_status(&self) -> Option<LoudnessStatus> {
        Some(NativeAudioBackend::loudness_status(self))
    }

    fn suspend(&self) {
        NativeAudioBackend::suspend(self);
    }

    fn resume_after_suspend(&self) {
        NativeAudioBackend::resume_after_suspend(self);
    }

    fn premium(&self) -> Option<Arc<ytm_native_audio::premium::PremiumResolver>> {
        NativeAudioBackend::premium(self)
    }
}

/// One stop for the player and the API client: an answer to the client stops
/// the app, every stop holds the client, and only the user's reset frees it.
pub fn link_client(player: &Arc<Player>, client: &Arc<InnerTubeClient>) {
    let weak = Arc::downgrade(player);
    client.on_stop(Arc::new(move |kind| {
        if let Some(player) = weak.upgrade() {
            player.stop(kind);
        }
    }));
    let weak = Arc::downgrade(client);
    player.set_stop_hook(move || {
        if let Some(client) = weak.upgrade() {
            client.stop_requests();
        }
    });
    let weak = Arc::downgrade(client);
    player.set_reset_hook(move || {
        if let Some(client) = weak.upgrade() {
            client.resume_requests();
            client.clear_cooldown();
        }
    });
}

/// [`failure_message`] for a live station that was already opening or playing.
fn live_failure_message(label: &str) -> &'static str {
    match label {
        "media_refused" => "YouTube refused this live station's audio. Press play to try again.",
        "stream_rejected" => "This live station stopped sending audio. Press play to try again.",
        "stream_network" => "Lost the connection to this live station. Press play to try again.",
        "decode" | "unsupported" => "This live station's audio format can't be played by this app.",
        other => failure_message(other),
    }
}

/// Plain words for why a track did not play. `label` is the engine's error kind.
pub fn failure_message(label: &str) -> &'static str {
    match label {
        "bot_check" => "YouTube asked for verification, so playback stopped.",
        "attestation_required" => {
            "YouTube requires a verification this app will not do, so playback stopped."
        }
        "account_warning" => "YouTube warned about this account, so playback stopped.",
        "blocked" | "rate_limited" => "YouTube blocked the requests, so playback stopped.",
        "login_required" => {
            "This track is private, like your own uploads, and couldn't be played. Check that you're signed in."
        }
        "stopped" => "Playback is stopped after a YouTube block or warning. Reset it in Settings.",
        "age_restricted" => "This track is age-restricted and can't be played.",
        "region_restricted" => "This track isn't available in your country.",
        "entitlement" => "This track needs Premium or a membership.",
        "drm_protected" => "This track is protected and can't be played.",
        "live_unsupported" => "YouTube didn't offer this live station in a form this app can play.",
        "unavailable" => "This track is unavailable.",
        "no_audio_format" | "unsupported" => "This track can't be played by this app.",
        "stream_network" => "Couldn't reach YouTube. Press play to try again.",
        "output" => "Couldn't use the audio device. Press play to try again.",
        "media_refused" => "The rest of this song couldn't be loaded. Press play to try again.",
        "media_rate_limited" => "YouTube asked to slow down. Wait a moment, then press play.",
        "session_missing" => "Still checking your account. Press play to try again.",
        "script_failed" | "player_script_required" => {
            "YouTube changed its player, so Premium songs can't play until the app is updated."
        }
        "script_fetch" => "Couldn't reach YouTube. Press play to try again.",
        _ => "This track couldn't be played. Press play to try again.",
    }
}

fn read_stop_reason(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|text| text.trim().to_owned()).filter(|t| !t.is_empty())
}

struct Shared {
    channel: Option<UiChannel>,
    stop_marker: Mutex<Option<PathBuf>>,
    stop_reason: Mutex<Option<String>>,
    on_stop: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Ids of songs that did not play.
    failures: EventBus<String>,
    /// YouTube rejected the sign-in and there has been no new one.
    sign_in_expired: AtomicBool,
    /// Play commands wait while this is set.
    held: Mutex<bool>,
    released: Condvar,
}

impl Shared {
    fn run_stop_hook(&self) {
        if let Some(hook) = self.on_stop.get() {
            hook();
        }
    }

    fn toast(&self, kind: ToastKind, message: impl Into<String>) {
        if let Some(channel) = &self.channel {
            channel.push(ytm_ui::UiEvent::Toast(Toast {
                kind,
                message: message.into(),
                ..Toast::default()
            }));
            channel.wake();
        }
    }

    fn on_failure(&self, request: &FallbackRequest) {
        ytm_log::warn!("playback failed: {}", request.error_label);
        self.failures.publish(&request.video_id);
        if request.stopped && request.error_label != "stopped" {
            self.record_stop(&request.reason);
        }
        let expired = self.sign_in_expired.load(Ordering::Relaxed)
            && matches!(request.error_label, "media_refused" | "session_missing");
        let message = if expired {
            SIGN_IN_AGAIN
        } else if request.live {
            live_failure_message(request.error_label)
        } else {
            failure_message(request.error_label)
        };
        self.toast(ToastKind::Error, message);
    }

    /// Waits, off the UI thread, until the stored sign-in has been read.
    fn wait_until_released(&self) {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self.released.wait_timeout_while(held, HOLD_LIMIT, |held| *held);
    }

    /// Persists the same STOP marker/notice for a playback or history-report stop.
    /// Writes the fixed unattended-runner log marker once, with no URL, id or
    /// account detail in the marker text.
    /// True when this is the first stop since the last reset.
    fn record_stop(&self, clean_reason: &str) -> bool {
        // First: nothing else may be sent while the rest is written down.
        self.run_stop_hook();
        let mut reason = self.stop_reason.lock().unwrap_or_else(PoisonError::into_inner);
        if reason.is_none() {
            ytm_log::warn!("vyro-player: bot-check-or-sign-in-required");
            let clean: String = clean_reason.chars().take(200).collect();
            if let Some(path) =
                self.stop_marker.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
            {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(path, &clean);
            }
            *reason = Some(clean);
            return true;
        }
        false
    }
}

struct Handoff(Arc<Shared>);

impl WebPlayerHandoff for Handoff {
    fn hand_off(&self, request: &FallbackRequest) -> Result<(), String> {
        self.0.on_failure(request);
        Ok(())
    }
}

/// The one player backend of the app.
pub struct Player {
    audio: Mutex<AudioSettings>,
    engine: Arc<dyn Engine>,
    shared: Arc<Shared>,
    /// Also run by the user's reset of the stop.
    on_reset: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Titles for songs queued by id, filled into every state reported.
    book: Arc<TrackBook>,
    events: EventBus<Event>,
    _relay: Mutex<Subscription<Event>>,
}

impl std::fmt::Debug for Player {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Player").field("stopped", &self.stop_reason().is_some()).finish()
    }
}

impl Player {
    /// The real engine. Public tracks play signed out, without the user's cookies.
    pub fn native(api: Arc<dyn MusicApi>, channel: Option<UiChannel>) -> Arc<Self> {
        Self::build(channel, |handoff| {
            #[cfg_attr(not(debug_assertions), allow(unused_mut))]
            let mut config = NativeAudioConfig {
                account_mode: AccountMode::SignedOut,
                session: None,
                output: OutputConfig::Default,
                politeness: PolitenessConfig::default(),
                api: Some(api),
                fallback: Some(handoff),
                ..NativeAudioConfig::default()
            };
            // Test builds only: the end-to-end run serves streams from loopback.
            #[cfg(debug_assertions)]
            if let Ok(url) = std::env::var("YTMD_API_BASE_URL")
                && !url.trim().is_empty()
            {
                config.api_base_url = url.trim().to_owned();
                config.allow_insecure_loopback_tests = true;
            }
            Arc::new(NativeAudioBackend::new(config))
        })
    }

    /// Builds the player around `make`'s engine, which reports failures to the
    /// hand-off it is given (tests use fakes).
    pub fn build(
        channel: Option<UiChannel>,
        make: impl FnOnce(Arc<dyn WebPlayerHandoff>) -> Arc<dyn Engine>,
    ) -> Arc<Self> {
        let shared = Arc::new(Shared {
            channel,
            stop_marker: Mutex::new(None),
            stop_reason: Mutex::new(None),
            on_stop: OnceLock::new(),
            failures: EventBus::new(),
            sign_in_expired: AtomicBool::new(false),
            held: Mutex::new(false),
            released: Condvar::new(),
        });
        let engine = make(Arc::new(Handoff(Arc::clone(&shared))));
        if let Some(premium) = engine.premium()
            && let Some(channel) = shared.channel.clone()
        {
            premium.set_waker(move || channel.wake());
        }
        let book = Arc::new(TrackBook::default());
        let events: EventBus<Event> = EventBus::new();
        let relay = {
            let book = Arc::clone(&book);
            let events = events.clone();
            engine.state_events().subscribe(move |event: &Event| match event {
                Event::PlayerState(state) => {
                    let mut state = state.clone();
                    book.fill(&mut state);
                    events.publish(&Event::PlayerState(state));
                }
                other => {
                    events.publish(other);
                }
            })
        };
        Arc::new(Self {
            book,
            events,
            _relay: Mutex::new(relay),
            engine,
            shared,
            audio: Mutex::new(AudioSettings::default()),
            on_reset: OnceLock::new(),
        })
    }

    /// Ids of songs whose playback failed.
    pub fn failures(&self) -> EventBus<String> {
        self.shared.failures.clone()
    }

    /// The titles this player fills in.
    pub fn book(&self) -> Arc<TrackBook> {
        Arc::clone(&self.book)
    }

    /// Supplies or clears the signed-in session. Never blocks.
    ///
    /// A session not yet checked is passed on as such: the engine waits for the
    /// check and never plays it signed out.
    pub fn set_session(&self, session: Option<Session>) {
        if session.as_ref().is_some_and(Session::account_context_valid) {
            self.shared.sign_in_expired.store(false, Ordering::Relaxed);
        }
        self.engine.set_session(session);
    }

    /// Holds play commands until [`Self::release_play`]: the engine does not
    /// know yet whether someone is signed in.
    pub fn hold_play(&self) {
        *self.shared.held.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }

    /// Lets held and later play commands run.
    pub fn release_play(&self) {
        *self.shared.held.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.shared.released.notify_all();
    }

    /// YouTube rejected the sign-in: failures say to sign in again.
    pub fn sign_in_expired(&self) {
        self.shared.sign_in_expired.store(true, Ordering::Relaxed);
    }

    /// Sets the STOP marker path and loads an existing stop.
    pub fn set_stop_marker_path(&self, path: Option<PathBuf>) {
        let reason = path.as_deref().and_then(read_stop_reason);
        *self.shared.stop_marker.lock().unwrap_or_else(PoisonError::into_inner) = path;
        *self.shared.stop_reason.lock().unwrap_or_else(PoisonError::into_inner) = reason.clone();
        if let Some(reason) = reason {
            self.shared.run_stop_hook();
            self.engine.halt(&reason);
        }
    }

    /// Something else to stop with every stop, whoever found it. Runs at once
    /// if the app is already stopped.
    pub fn set_stop_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        let _ = self.shared.on_stop.set(Box::new(hook));
        if self.stop_reason().is_some() {
            self.shared.run_stop_hook();
        }
    }

    /// Something else to clear when the user resets the stop.
    pub fn set_reset_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        let _ = self.on_reset.set(Box::new(hook));
    }

    /// Why playback is stopped after a block or warning, if it is.
    pub fn stop_reason(&self) -> Option<String> {
        self.shared.stop_reason.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The one stop: a bot check, account warning or block found by any part
    /// of the app. Playback, preloading, history and discovery all stop, the
    /// notice shows once, and only [`Self::reset_stop`] lifts it.
    pub fn stop(&self, kind: PlayStop) {
        if self.shared.record_stop(kind.reason()) {
            self.shared.toast(ToastKind::Error, failure_message(kind.label()));
        }
        self.engine.halt(kind.reason());
    }

    /// Deliberate reset of the STOP marker by the user.
    pub fn reset_stop(&self) -> Result<(), CoreError> {
        let path = self.shared.stop_marker.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(path) = path
            && let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(CoreError::Backend(format!("could not clear stop marker: {error}")));
        }
        *self.shared.stop_reason.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.engine.clear_block();
        if let Some(hook) = self.on_reset.get() {
            hook();
        }
        Ok(())
    }

    /// Applies the audio quality settings, from the next track on.
    pub fn set_audio_settings(&self, audio: AudioSettings) {
        self.engine.set_audio_settings(&audio);
        *self.audio.lock().unwrap_or_else(PoisonError::into_inner) = audio;
    }

    /// Applies a playback speed immediately to the current track.
    pub fn set_playback_speed(&self, speed: f32) {
        let speed = ytm_core::speed::clamp_playback_speed(speed);
        self.engine.set_playback_speed(speed);
        self.audio.lock().unwrap_or_else(PoisonError::into_inner).speed = speed;
    }

    /// Restarts the current song under the current settings.
    pub fn apply_audio_quality_now(&self) {
        self.engine.apply_audio_quality_now();
    }

    /// The format the engine is really playing.
    pub fn now_playing(&self) -> Option<NowPlaying> {
        let mut playing = self.engine.now_playing()?;
        let wanted = self.audio.lock().unwrap_or_else(PoisonError::into_inner).preference();
        playing.outdated = playing.preference != wanted;
        Some(playing)
    }

    /// Measurement and boost of the current track, for Settings.
    pub fn loudness_status(&self) -> Option<LoudnessStatus> {
        self.engine.loudness_status()
    }

    /// The Premium quality route (status and test).
    pub fn premium(&self) -> Option<Arc<ytm_native_audio::premium::PremiumResolver>> {
        self.engine.premium()
    }

    /// Starts preparing Premium after the owner changed a setting.
    pub fn prepare_premium(&self) {
        if let Some(premium) = self.premium() {
            premium.prepare();
        }
    }

    /// The id of the current song.
    pub fn current_video_id(&self) -> Option<String> {
        self.engine.state().track.map(|track| track.id)
    }

    /// The computer is going to sleep.
    pub fn suspend(&self) {
        self.engine.suspend();
    }

    /// The computer woke up again.
    pub fn resume_after_suspend(&self) {
        self.engine.resume_after_suspend();
    }
}

/// Whether the command can start sound (and so requests to YouTube).
pub(crate) fn starts_playback(command: &Command) -> bool {
    matches!(
        command,
        Command::Play
            | Command::PlayPause
            | Command::Next
            | Command::Previous
            | Command::Navigate(_)
            | Command::PlayQueueIndex(_)
    )
}

impl PlayerBackend for Player {
    fn start(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        self.engine.start()
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            // Stopping joins the audio threads; a stuck device must not hold up
            // quitting.
            let engine = Arc::clone(&self.engine);
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("ytm-engine-stop".to_owned())
                .spawn(move || {
                    let _ = tx.send(block_on(engine.shutdown()));
                })
                .map_err(CoreError::backend)?;
            rx.recv_timeout(SHUTDOWN_TIMEOUT).map_err(|_| CoreError::Timeout(SHUTDOWN_TIMEOUT))?
        })
    }

    fn is_started(&self) -> bool {
        self.engine.is_started()
    }

    fn state(&self) -> PlayerState {
        let mut state = self.engine.state();
        self.book.fill(&mut state);
        state
    }

    fn execute(&self, command: Command) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            if starts_playback(&command) {
                // Runs on the player's command thread, never the UI thread.
                self.shared.wait_until_released();
            }
            if starts_playback(&command) && self.stop_reason().is_some() {
                self.shared.toast(ToastKind::Error, failure_message("stopped"));
                return Ok(());
            }
            self.engine.execute(command).await
        })
    }

    fn state_events(&self) -> EventBus<Event> {
        self.events.clone()
    }

    fn on_system_resume(&self) {
        self.engine.on_system_resume();
    }

    fn capture_playback_session(&self) -> PlayerState {
        let mut state = self.engine.capture_playback_session();
        self.book.fill(&mut state);
        state
    }

    fn restore_playback_session(
        &self,
        snapshot: &PlayerState,
    ) -> BoxFuture<'_, Result<(), CoreError>> {
        self.shared.wait_until_released();
        self.engine.restore_playback_session(snapshot)
    }
}

#[cfg(test)]
mod failure_message_tests {
    #[test]
    fn a_station_that_fails_says_it_is_the_station() {
        let message = super::live_failure_message;
        assert!(message("media_refused").contains("live station"));
        assert_eq!(message("bot_check"), super::failure_message("bot_check"));
    }

    #[test]
    fn refusals_and_player_changes_say_what_to_do() {
        let message = super::failure_message;
        assert!(message("media_refused").contains("Press play"));
        assert!(message("media_rate_limited").contains("Wait a moment"));
        assert!(message("session_missing").starts_with("Still checking"));
        assert_eq!(message("script_failed"), message("player_script_required"));
        assert!(message("script_fetch").starts_with("Couldn't reach YouTube"));
    }

    #[test]
    fn a_private_upload_gets_a_plain_message() {
        let message = super::failure_message("login_required");
        assert!(message.contains("private") && message.contains("uploads"), "{message}");
    }

    #[test]
    fn loudness_defaults_persists_clamps_and_reads_corrupt_values() {
        use super::{AudioSettings, stored_loudness_target};
        use ytm_store::{SettingsStore, StorePaths};

        let memory = SettingsStore::in_memory("2.1.0");
        let defaults = AudioSettings::default();
        assert!(defaults.loudness_normalization);
        assert_eq!(defaults.loudness_target_lufs, -14.0);
        let read = AudioSettings::from_store(&memory);
        assert!(read.loudness_normalization);
        assert_eq!(read.loudness_target_lufs, -14.0);
        memory.set("playback.loudnessNormalization", serde_json::json!(false)).unwrap();
        memory.set("playback.loudnessTargetLufs", serde_json::json!(-16.0)).unwrap();
        let read = AudioSettings::from_store(&memory);
        assert!(!read.loudness_normalization);
        assert_eq!(read.loudness_target_lufs, -16.0);

        let root = std::env::temp_dir().join(format!("ytm-app-loudness-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("userdata")).unwrap();
        let paths = StorePaths::from_user_data(root.join("userdata"));
        for (stored, wanted) in [
            (serde_json::json!(-40.0), -20.0f64),
            (serde_json::json!(0.0), -10.0),
            (serde_json::json!("loud"), -14.0),
            (serde_json::json!(null), -14.0),
        ] {
            let document = serde_json::json!({"playback": {"loudnessTargetLufs": stored}});
            std::fs::write(paths.config_file(), document.to_string()).unwrap();
            let store = SettingsStore::load_with_version(paths.clone(), "2.1.0").unwrap();
            assert_eq!(stored_loudness_target(&store, -14.0), wanted, "{document}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn playback_speed_defaults_clamps_and_reads_corrupt_values() {
        use super::{AudioSettings, stored_playback_speed};
        use ytm_store::{SettingsStore, StorePaths};

        let memory = SettingsStore::in_memory("2.1.0");
        assert_eq!(AudioSettings::default().speed, 1.0);
        assert_eq!(AudioSettings::from_store(&memory).speed, 1.0);
        memory.set("playback.speed", serde_json::json!(1.25)).unwrap();
        assert_eq!(AudioSettings::from_store(&memory).speed, 1.25);

        let root = std::env::temp_dir().join(format!("ytm-app-speed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("userdata")).unwrap();
        let paths = StorePaths::from_user_data(root.join("userdata"));
        for (stored, wanted) in [
            (serde_json::json!(9.0), 2.0f32),
            (serde_json::json!(0.1), 0.5),
            (serde_json::json!("fast"), 1.0),
            (serde_json::json!(null), 1.0),
        ] {
            let document = serde_json::json!({"playback": {"speed": stored}});
            std::fs::write(paths.config_file(), document.to_string()).unwrap();
            let store = SettingsStore::load_with_version(paths.clone(), "2.1.0").unwrap();
            assert_eq!(stored_playback_speed(&store, 1.0), wanted, "{document}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
