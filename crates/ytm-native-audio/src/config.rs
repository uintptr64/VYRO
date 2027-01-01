//! Configuration and the account-mode setting.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use ytm_api::{MusicApi, Session};

use crate::fallback::WebPlayerHandoff;
use crate::loudness::LoudnessSetting;
use crate::quality::QualityPreference;

/// Which account mode stream resolution uses.
///
/// This is the user-facing setting: signed-out resolution never touches an
/// account, signed-in resolution uses the in-memory [`Session`] supplied by the
/// app and may receive the formats that account is entitled to (e.g. Premium
/// audio when the account has Premium). Switching modes is done by updating the
/// engine configuration (`NativeAudioBackend::set_account_mode` /
/// `set_session`), never by persisting a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AccountMode {
    /// Resolve as a signed-out viewer (no cookies, free-tier formats only).
    #[default]
    SignedOut,
    /// Resolve with the in-memory session supplied by the app.
    Session,
}

impl AccountMode {
    /// Short label used in diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            Self::SignedOut => "signed_out",
            Self::Session => "session",
        }
    }
}

/// Where decoded audio goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputConfig {
    /// Open the default OS output device (WASAPI on Windows). On hosts without
    /// a working sound device this falls back to [`OutputConfig::Null`].
    Default,
    /// Discard audio in real time (used for measurements and on build-host).
    Null,
    /// Test-only sink that paces in real time and keeps what was written, in
    /// memory only.
    TestCapture(crate::sink::Capture),
    /// Test-only sink that returns an output error after `writes` writes (simulates
    /// a device change and exercises sink recreation).
    TestFaultAfterWrites {
        /// Number of successful writes before the simulated failure.
        writes: u32,
    },
}

/// Politeness limits for talking to YouTube.
#[derive(Debug, Clone)]
pub struct PolitenessConfig {
    /// Minimum time between any two InnerTube requests (metadata only).
    pub min_request_interval: Duration,
    /// First back-off after repeated network or server errors.
    pub error_backoff_base: Duration,
    /// Cap for exponential back-off after repeated non-block errors.
    pub error_backoff_max: Duration,
    /// Earliest point after a track starts at which the next one is prepared.
    pub preload_delay: Duration,
    /// The next track is prepared once, this long before the current one ends.
    pub preload_lead: Duration,
    /// A track change that follows another within twice this time waits this
    /// long before asking YouTube, so quick skipping sends one request.
    pub skip_debounce: Duration,
    /// The one retry of the current song after a network or server failure
    /// waits this long; zero switches it off.
    pub transient_retry: Duration,
    /// The wait before the one extra try at a refused media address, when the
    /// server names none.
    pub refused_backoff: Duration,
    /// How long a preloaded stream URL is considered fresh.
    pub preload_ttl: Duration,
    /// Minimum gap between two hand-offs for the same video (avoids storms).
    pub fallback_duplicate_window: Duration,
    /// Maximum response body read from InnerTube (bytes).
    pub max_body_bytes: usize,
    /// Whole-request timeout for InnerTube and media requests.
    pub request_timeout: Duration,
}

impl Default for PolitenessConfig {
    fn default() -> Self {
        Self {
            min_request_interval: Duration::from_secs(2),
            error_backoff_base: Duration::from_secs(30),
            error_backoff_max: Duration::from_secs(300),
            preload_delay: Duration::from_secs(5),
            preload_lead: Duration::from_secs(30),
            // Deliberate fast clicks are 150-300 ms apart; the song landed on
            // waits no longer than this.
            skip_debounce: Duration::from_millis(300),
            transient_retry: Duration::from_secs(1),
            refused_backoff: Duration::from_secs(8),
            preload_ttl: Duration::from_secs(600),
            fallback_duplicate_window: Duration::from_secs(10),
            max_body_bytes: 4 * 1024 * 1024,
            request_timeout: Duration::from_secs(20),
        }
    }
}

impl PolitenessConfig {
    /// Test-only configuration with no waits.
    pub fn for_tests() -> Self {
        Self {
            min_request_interval: Duration::ZERO,
            error_backoff_base: Duration::from_secs(1),
            error_backoff_max: Duration::from_secs(2),
            preload_delay: Duration::from_millis(10),
            preload_lead: Duration::from_secs(3600),
            skip_debounce: Duration::ZERO,
            transient_retry: Duration::ZERO,
            refused_backoff: Duration::from_millis(100),
            preload_ttl: Duration::from_secs(600),
            fallback_duplicate_window: Duration::from_millis(50),
            max_body_bytes: 4 * 1024 * 1024,
            request_timeout: Duration::from_secs(5),
        }
    }
}

/// Engine configuration. Not `Debug`-derived because it can hold a `Session` and a
/// hand-off callback; the manual `Debug` prints only booleans/counts.
#[derive(Clone)]
pub struct NativeAudioConfig {
    /// Signed-out vs signed-in resolution.
    pub account_mode: AccountMode,
    /// In-memory session used when `account_mode == AccountMode::Session`.
    pub session: Option<Session>,
    /// Output sink.
    pub output: OutputConfig,
    /// Politeness / rate limits.
    pub politeness: PolitenessConfig,
    /// InnerTube API origin. Production: `https://www.youtube.com` (or
    /// `https://music.youtube.com` for WEB_REMIX requests, chosen by client).
    pub api_base_url: String,
    /// Test-only: allow an exact `http://127.0.0.1:<port>` / `localhost` origin
    /// for the fake InnerTube and media server. Production is always `false`, so
    /// cookies only ever go to exact HTTPS YouTube hosts.
    pub allow_insecure_loopback_tests: bool,
    /// Which of the offered formats to play.
    pub quality: QualityPreference,
    /// Optional browsing API used to fill the queue with automix/radio entries
    /// (`MusicApi::queue`) when a track is navigated to.
    pub api: Option<Arc<dyn MusicApi>>,
    /// Loudness normalization (boost-only to the target, on by default).
    pub loudness: LoudnessSetting,
    /// Optional hand-off to the web player when native resolution fails.
    pub fallback: Option<Arc<dyn WebPlayerHandoff>>,
}

impl Default for NativeAudioConfig {
    fn default() -> Self {
        Self {
            account_mode: AccountMode::SignedOut,
            session: None,
            output: OutputConfig::Default,
            politeness: PolitenessConfig::default(),
            api_base_url: "https://www.youtube.com".to_owned(),
            allow_insecure_loopback_tests: false,
            quality: QualityPreference::default(),
            api: None,
            loudness: LoudnessSetting::default(),
            fallback: None,
        }
    }
}

impl fmt::Debug for NativeAudioConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeAudioConfig")
            .field("account_mode", &self.account_mode)
            .field("has_session", &self.session.is_some())
            .field("output", &self.output)
            .field("politeness", &self.politeness)
            .field("api_base_url", &self.api_base_url)
            .field("allow_insecure_loopback_tests", &self.allow_insecure_loopback_tests)
            .field("quality", &self.quality)
            .field("loudness", &self.loudness)
            .field("has_api", &self.api.is_some())
            .field("has_fallback", &self.fallback.is_some())
            .finish()
    }
}
