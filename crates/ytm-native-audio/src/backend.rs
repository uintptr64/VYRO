//! `ytm_core::PlayerBackend` implementation for the native audio engine.

use std::sync::Arc;

use ytm_core::backend::{BoxFuture, PlayerBackend};
use ytm_core::bus::EventBus;
use ytm_core::command::Command;
use ytm_core::error::CoreError;
use ytm_core::event::Event;
use ytm_core::models::PlayerState;

use crate::config::{AccountMode, NativeAudioConfig};
use crate::engine::{NativeAudioEngine, NowPlayingAudio};
use crate::error::NativeAudioError;
use crate::fallback::FallbackRequest;
use crate::metrics::MetricsSnapshot;
use crate::quality::QualityPreference;
use crate::resolver::StreamResolver;
use ytm_api::Session;

/// Opt-in native audio backend. Off by default in `ytm-app`; the web player is
/// the default and the fallback.
pub struct NativeAudioBackend {
    engine: Arc<NativeAudioEngine>,
}

impl std::fmt::Debug for NativeAudioBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeAudioBackend").field("engine", &self.engine).finish()
    }
}

impl NativeAudioBackend {
    /// Builds the backend with the production resolver (or loopback test mode).
    pub fn new(config: NativeAudioConfig) -> Self {
        Self { engine: Arc::new(NativeAudioEngine::new(config)) }
    }

    /// Builds the backend with a custom resolver (fixtures/tests).
    pub fn with_resolver(config: NativeAudioConfig, resolver: Arc<dyn StreamResolver>) -> Self {
        Self { engine: Arc::new(NativeAudioEngine::with_resolver(config, resolver)) }
    }

    /// The Premium quality route, for the settings page.
    pub fn premium(&self) -> Option<Arc<crate::premium::PremiumResolver>> {
        self.engine.premium()
    }

    /// The wrapped engine.
    pub fn engine(&self) -> Arc<NativeAudioEngine> {
        Arc::clone(&self.engine)
    }

    /// Switches signed-out vs signed-in resolution (the setting).
    pub fn set_account_mode(&self, mode: AccountMode) {
        self.engine.set_account_mode(mode);
    }

    /// Supplies/clears the in-memory session for `AccountMode::Session`.
    pub fn set_session(&self, session: Option<Session>) {
        self.engine.set_session(session);
    }

    /// Plays album versions of song rows that are videos.
    pub fn set_prefer_album_versions(&self, prefer: bool) {
        self.engine.set_prefer_album_versions(prefer);
    }

    /// Sets which format to play, from the next track on.
    pub fn set_quality(&self, preference: QualityPreference) {
        self.engine.set_quality(preference);
    }

    /// Restarts the current track with the current preference.
    pub fn apply_quality_now(&self) {
        self.engine.apply_quality_now();
    }

    /// How one track hands over to the next.
    pub fn set_transition(&self, setting: crate::transition::TransitionSetting) {
        self.engine.set_transition(setting);
    }

    /// Sets the playback speed (0.5x–2.0x), applied live to the playing track.
    pub fn set_speed(&self, speed: f32) {
        self.engine.set_speed(speed);
    }

    /// The playback speed currently set.
    pub fn speed(&self) -> f32 {
        self.engine.speed()
    }

    /// Sets loudness normalization (boost-only to the target). Applies live.
    pub fn set_loudness(&self, setting: crate::loudness::LoudnessSetting) {
        self.engine.set_loudness(setting);
    }

    /// The loudness normalization setting in force.
    pub fn loudness(&self) -> crate::loudness::LoudnessSetting {
        self.engine.loudness()
    }

    /// Measurement and boost of the current track, for Settings.
    pub fn loudness_status(&self) -> crate::loudness::LoudnessStatus {
        self.engine.loudness_status()
    }

    /// The format of the track that is playing now.
    pub fn now_playing_audio(&self) -> Option<NowPlayingAudio> {
        self.engine.now_playing_audio()
    }

    /// System suspend/resume notifications (sleep and wake).
    pub fn suspend(&self) {
        self.engine.suspend();
    }

    /// Resumes playback after [`Self::suspend`] if it was playing.
    pub fn resume_after_suspend(&self) {
        self.engine.resume_after_suspend();
    }

    /// Number of switches that used a pre-opened next track.
    pub fn gapless_switches(&self) -> u64 {
        self.engine.gapless_switches()
    }

    /// Stops current playback/resolution and clears any preload after session loss.
    pub fn invalidate_session(&self) {
        self.engine.invalidate_session();
    }

    /// Stops playing and preloading after a stop answer elsewhere in the app.
    pub fn halt(&self, reason: &str) {
        self.engine.halt(reason);
    }

    /// Clears back-off/block stop after an explicit user action.
    pub fn clear_block(&self) {
        self.engine.clear_block();
    }

    /// Clear message when automatic resolution stopped after a block/warning.
    pub fn stop_message(&self) -> Option<String> {
        self.engine.stop_message()
    }

    /// Last typed failure.
    pub fn last_failure(&self) -> Option<NativeAudioError> {
        self.engine.last_failure()
    }

    /// Playback metrics (first sound, peak, frames, position).
    pub fn metrics(&self) -> MetricsSnapshot {
        self.engine.metrics()
    }

    /// Video id preloaded for the next track, if any.
    pub fn preloaded_video_id(&self) -> Option<String> {
        self.engine.preloaded_video_id()
    }

    /// Number of web-player hand-offs issued.
    pub fn fallback_count(&self) -> u32 {
        self.engine.fallback_count()
    }

    /// The most recent fallback request, if the engine kept one.
    pub fn fallback_request(&self) -> Option<FallbackRequest> {
        None
    }
}

impl PlayerBackend for NativeAudioBackend {
    fn start(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move { self.engine.start().map_err(CoreError::from) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move { self.engine.shutdown().map_err(CoreError::from) })
    }

    fn is_started(&self) -> bool {
        self.engine.is_started()
    }

    fn state(&self) -> PlayerState {
        self.engine.state()
    }

    fn execute(&self, command: Command) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            if !self.engine.is_started() {
                return Err(CoreError::Unavailable("native audio engine"));
            }
            match &command {
                Command::ToggleLike | Command::ToggleDislike => {
                    return Err(CoreError::Unsupported(
                        "like/dislike is handled by MusicApi, not the native audio backend"
                            .to_owned(),
                    ));
                }
                Command::SetVolume(volume) if *volume > 100 => {
                    return Err(CoreError::InvalidArgument(format!(
                        "volume {volume} is outside 0..=100"
                    )));
                }
                Command::SeekTo(seconds) if !seconds.is_finite() || *seconds < 0.0 => {
                    return Err(CoreError::InvalidArgument(
                        "seek position must be a finite number >= 0".to_owned(),
                    ));
                }
                Command::QueueAdd(request) if request.video_id.trim().is_empty() => {
                    return Err(CoreError::InvalidArgument(
                        "video id must not be empty".to_owned(),
                    ));
                }
                Command::PlayQueueIndex(index) => {
                    let queue = self.engine.state().queue;
                    let len = queue.as_ref().map(|queue| queue.len()).unwrap_or(0);
                    if *index >= len {
                        return Err(CoreError::InvalidArgument(format!(
                            "queue index {index} is out of range (len {len})"
                        )));
                    }
                }
                Command::QueueRemove(index) => {
                    let queue = self.engine.state().queue;
                    let len = queue.as_ref().map(|queue| queue.len()).unwrap_or(0);
                    if *index >= len {
                        return Err(CoreError::InvalidArgument(format!(
                            "queue index {index} is out of range (len {len})"
                        )));
                    }
                }
                Command::QueueMove { from_index, to_index } => {
                    let queue = self.engine.state().queue;
                    let len = queue.as_ref().map(|queue| queue.len()).unwrap_or(0);
                    if *from_index >= len || *to_index >= len {
                        return Err(CoreError::InvalidArgument(format!(
                            "queue move {from_index}->{to_index} is out of range (len {len})"
                        )));
                    }
                }
                Command::QueueRestore { items, .. } if items.is_empty() => {
                    return Ok(());
                }
                _ => {}
            }
            self.engine.execute(command).map_err(CoreError::from)
        })
    }

    fn state_events(&self) -> EventBus<Event> {
        self.engine.events()
    }

    fn capture_playback_session(&self) -> PlayerState {
        self.engine.state()
    }

    fn restore_playback_session(
        &self,
        snapshot: &PlayerState,
    ) -> BoxFuture<'_, Result<(), CoreError>> {
        let snapshot = snapshot.clone();
        Box::pin(async move {
            if !self.engine.is_started() {
                return Err(CoreError::Unavailable("native audio engine"));
            }
            self.engine.restore_session(snapshot).map_err(CoreError::from)
        })
    }
}
