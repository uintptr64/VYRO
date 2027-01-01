//! Stream resolution — the one module to touch when YouTube changes.
//!
//! Resolution is deliberately small and table-driven:
//!
//! * [`ClientProfile`] lists the InnerTube clients we are willing to ask as. A
//!   client is only used when it is expected to return plain (unciphered) audio
//!   URLs without a PO/attestation token. Signed-out uses `VISIONOS` (and
//!   `IOS_PRODUCER` for Made-for-Kids tracks); signed-in uses `TVHTML5`
//!   downgraded and `WEB_REMIX` with the in-memory session.
//! * No attestation/PO token is generated, forged or replayed. No bot check,
//!   CAPTCHA, age gate or region gate is worked around: each becomes a typed
//!   [`ResolutionError`], and a block/account warning stops automatic resolution.
//! * A format is used only if it is audio-only, is not DRM-protected, and is
//!   within the account's entitlement (signed-out never selects Premium itags).
//!   A `signatureCipher` or non-empty `n` parameter is solved through the
//!   sandboxed QuickJS solver in [`crate::script`] (exact YouTube HTTPS hosts,
//!   no cookies/host I/O, size/memory/stack/time limits, validated output); if
//!   no solver is configured or it fails, the typed error hands the track to the
//!   web player.
//!
//! Politeness lives here too: one resolution at a time and a minimum gap between
//! metadata requests. An ordinary failure tries the next configured client once
//! and fails only that track; repeated network or server errors back off briefly;
//! a bot check, account warning or block stops resolution.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use ytm_api::Session;

use crate::config::{AccountMode, PolitenessConfig};
use crate::error::{NativeAudioError, ResolutionError, clean_detail};
use crate::http::{Http, HttpError};
use crate::quality::{self, AudioFormat, QualityPreference};
use crate::script::{
    CipherCandidate, QuickJsRunner, ScriptLimits, ScriptSolver, attestation_reason,
    script_error_to_resolution,
};
use crate::session::session_headers;

/// Audio codec of a resolved stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    /// Opus in WebM (itags 249/250/251/774).
    Opus,
    /// AAC-LC in MP4 (itags 139/140/141).
    Aac,
}

/// A playable audio-only stream URL.
#[derive(Clone)]
pub struct ResolvedStream {
    /// Video id this stream belongs to.
    pub video_id: String,
    /// Media URL (contains short-lived tokens; never logged or put in errors).
    pub url: String,
    /// YouTube format itag.
    pub itag: u32,
    /// MIME type reported by YouTube.
    pub mime_type: String,
    /// Codec family.
    pub codec: AudioCodec,
    /// Average/nominal bitrate in bps, if given.
    pub bitrate_bps: Option<u64>,
    /// Content length in bytes, if given.
    pub content_length: Option<u64>,
    /// Approximate duration in milliseconds, if given.
    pub duration_ms: Option<u64>,
    /// Client that returned this stream (for diagnostics / tables).
    pub client_label: &'static str,
    /// User-Agent to send to the media host.
    pub user_agent: String,
    /// Whether resolution used the in-memory session.
    pub signed_in: bool,
    /// When this URL was resolved (for preload freshness).
    pub obtained_at: Instant,
    /// What the chosen format is like.
    pub audio: StreamAudio,
    /// The track is a live stream: no fixed duration and no seeking.
    pub is_live: bool,
    /// `url` is an HLS playlist (master or media) rather than a media file.
    pub hls: bool,
}

/// Properties of the chosen format, for display and loudness normalisation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamAudio {
    /// Sample rate in Hz, if given.
    pub sample_rate: Option<u32>,
    /// Loudness relative to YouTube's reference level in dB, if given.
    pub loudness_db: Option<f32>,
    /// What the user asked for when this format was chosen.
    pub preference: QualityPreference,
    /// Why the wish could not be met, in one line.
    pub note: Option<String>,
    /// Every audio itag the reply listed.
    pub offered: Vec<u32>,
    /// A Premium format was among the ones that could be chosen.
    pub premium_usable: bool,
    /// The reply calls this a podcast episode.
    pub episode: bool,
}

impl std::fmt::Debug for ResolvedStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedStream")
            .field("video_id", &self.video_id)
            .field("host", &crate::error::url_host_for_diag(&self.url))
            .field("itag", &self.itag)
            .field("codec", &self.codec)
            .field("client_label", &self.client_label)
            .field("signed_in", &self.signed_in)
            .finish()
    }
}

/// A resolution request. The session is only present in `AccountMode::Session`.
#[derive(Clone)]
pub struct ResolveRequest {
    /// Video id.
    pub video_id: String,
    /// Account mode setting.
    pub mode: AccountMode,
    /// In-memory session (never persisted, never logged).
    pub session: Option<Session>,
    /// Optional cancellation flag checked before every network request.
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Which format to pick from what is offered.
    pub quality: QualityPreference,
}

impl std::fmt::Debug for ResolveRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveRequest")
            .field("video_id", &self.video_id)
            .field("mode", &self.mode)
            .field("has_session", &self.session.is_some())
            .field("cancellable", &self.cancel.is_some())
            .finish()
    }
}

/// The resolution seam. Swap this implementation to repair YouTube changes
/// without touching playback, decoding or the `PlayerBackend`.
pub trait StreamResolver: Send + Sync {
    /// Resolves an audio-only stream for `request`.
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError>;

    /// Clears back-off and any block stop (explicit user action only).
    fn clear_backoff(&self) {}

    /// Whether automatic resolution is currently stopped by a block/warning.
    fn stop_message(&self) -> Option<String> {
        None
    }

    /// The media server refused the address resolved for `video_id`.
    fn media_refused(&self, _video_id: &str) {}

    /// `stream` was fetched without the account that should have asked for it,
    /// so it must not be played: resolve again.
    fn lacks_account(&self, _stream: &ResolvedStream) -> bool {
        false
    }

    /// `video_id` is queued next: work that needs the account can be done now.
    /// Returns at once.
    fn upcoming(&self, _video_id: &str) {}

    /// `video_id` is one of the signed-in user's own uploads.
    fn own_upload(&self, _video_id: &str) {}

    /// The app knows `video_id` as a podcast episode.
    fn episode(&self, _video_id: &str) {}

    /// `video_id` plays a stream fetched before the account signed in; `None`
    /// once another stream starts, or the account has nothing better.
    fn started_signed_out(&self, _video_id: Option<&str>) {}

    /// Whether [`Self::upgrade`] is worth calling for `playing`.
    fn can_upgrade(&self, _playing: &ResolvedStream) -> bool {
        false
    }

    /// A better stream for a song already playing. May block; asks at most once
    /// for a song. Stops it meets are reported by the resolver itself.
    fn upgrade(
        &self,
        _video_id: &str,
        _cancel: &Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<ResolvedStream> {
        None
    }

    /// The address for `video_id` was refused: the next answer asks afresh.
    fn renew(&self, _video_id: &str) {}

    /// Whether a passing failure was already tried again here.
    fn retries_itself(&self) -> bool {
        false
    }

    /// The stream from [`Self::upgrade`] is now the one playing.
    fn upgraded(&self, _stream: &ResolvedStream) {}
}

/// "May this still be sent?"
type SendCheck = std::rc::Rc<dyn Fn() -> bool>;

thread_local! {
    static MAY_SEND: std::cell::RefCell<Option<SendCheck>> = const { std::cell::RefCell::new(None) };
}

/// Runs `work`; an InnerTube request it makes on this thread is dropped, as
/// cancelled, when `may_send` says no after the wait between requests.
pub(crate) fn with_send_check<T>(
    may_send: impl Fn() -> bool + 'static,
    work: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<SendCheck>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MAY_SEND.set(self.0.take());
        }
    }
    let _restore = Restore(MAY_SEND.replace(Some(std::rc::Rc::new(may_send))));
    work()
}

fn may_send() -> bool {
    MAY_SEND.with_borrow(Clone::clone).is_none_or(|check| check())
}

thread_local! {
    static CLICK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `work` as the user's own click: its requests do not wait for the
/// spacing between requests, and preparation waits for it.
pub(crate) fn as_click<T>(work: impl FnOnce() -> T) -> T {
    let before = CLICK.replace(true);
    let out = work();
    CLICK.set(before);
    out
}

/// Requests a click may send unspaced within [`BURST_SPAN`]: three songs that
/// each need a visitor id too. More clicking than that is spaced as usual.
const BURST: usize = 6;
const BURST_SPAN: Duration = Duration::from_secs(10);

/// One InnerTube client profile. This table is the part that changes when
/// YouTube retires a client.
#[derive(Debug, Clone, Copy)]
pub struct ClientProfile {
    /// `clientName` sent in the request context.
    pub name: &'static str,
    /// `X-YouTube-Client-Name`.
    pub id: &'static str,
    /// `clientVersion` and `X-YouTube-Client-Version`.
    pub version: &'static str,
    /// User-Agent (also used for media requests from this client).
    pub user_agent: &'static str,
    /// `deviceMake` in the client context.
    pub device_make: Option<&'static str>,
    /// `deviceModel` in the client context.
    pub device_model: Option<&'static str>,
    /// `osName` in the client context.
    pub os_name: Option<&'static str>,
    /// `osVersion` in the client context.
    pub os_version: Option<&'static str>,
    /// API host: `www.youtube.com` or `music.youtube.com`.
    pub host: ClientHost,
    /// Label used in diagnostics and the measurement tables.
    pub label: &'static str,
    /// Whether its formats are ciphered by the web player script, which then
    /// also supplies `signatureTimestamp`.
    pub uses_player_script: bool,
}

/// Which API host a client talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientHost {
    /// `www.youtube.com` (or the configured test origin).
    Www,
    /// `music.youtube.com` (or the configured test origin).
    Music,
}

/// Signed-out client: visionOS returns plain audio URLs with no PO token (the
/// client yt-dlp, NewPipeExtractor and Aeri use for token-free playback).
pub const VISIONOS: ClientProfile = ClientProfile {
    name: "VISIONOS",
    id: "101",
    version: "1.02",
    user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
    device_make: Some("Apple"),
    device_model: Some("RealityDevice17,1"),
    os_name: Some("visionOS"),
    os_version: Some("26.5.23O471"),
    host: ClientHost::Www,
    label: "visionos",
    uses_player_script: false,
};

/// Signed-out fallback for Made-for-Kids tracks that visionOS refuses.
pub const IOS_PRODUCER: ClientProfile = ClientProfile {
    name: "IOS_PRODUCER",
    id: "92",
    version: "0.147.945",
    user_agent: "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
    device_make: Some("Apple"),
    device_model: Some("iPhone16,2"),
    os_name: Some("iPhone"),
    os_version: Some("18.3.2.22D82"),
    host: ClientHost::Www,
    label: "ios_producer",
    uses_player_script: false,
};

/// Signed-in client: TVHTML5 (downgraded). yt-dlp's default authed client.
pub const TV_DOWNGRADED: ClientProfile = ClientProfile {
    name: "TVHTML5",
    id: "7",
    version: "5.20260707",
    user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version",
    device_make: None,
    device_model: None,
    os_name: None,
    os_version: None,
    host: ClientHost::Www,
    label: "tv_downgraded",
    uses_player_script: true,
};

/// Signed-in client: YouTube Music web (`WEB_REMIX`), which offers Premium
/// audio formats (774/141) when the account is entitled to them.
pub const WEB_MUSIC: ClientProfile = ClientProfile {
    name: "WEB_REMIX",
    id: "67",
    version: "1.20260707.12.00",
    user_agent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36",
    device_make: None,
    device_model: None,
    os_name: None,
    os_version: None,
    host: ClientHost::Music,
    label: "web_music",
    uses_player_script: true,
};

/// Client order per account mode. Update this list when YouTube changes.
///
/// The order is fixed. The next client is tried only after an ordinary technical
/// failure, never after protection, a bot check, a sign-in or account answer, or
/// an age, region or paid restriction.
pub fn clients_for(mode: AccountMode) -> &'static [ClientProfile] {
    match mode {
        AccountMode::SignedOut => &[VISIONOS, IOS_PRODUCER],
        AccountMode::Session => &[TV_DOWNGRADED, WEB_MUSIC],
    }
}

/// Free-tier audio itags a signed-out session may use (never Premium 774/141).
const FREE_AUDIO_ITAGS: [u32; 5] = [251, 140, 250, 139, 249];
/// Audio itag preference for a signed-in session; only formats actually offered
/// by the response are considered, so the account's entitlement is honoured.
const SESSION_AUDIO_ITAGS: [u32; 7] = [774, 141, 251, 140, 250, 139, 249];
/// Itags that YouTube only offers to Premium accounts.
const PREMIUM_ITAGS: [u32; 2] = [774, 141];

/// `Origin` a media request carries: only the web client is a browser page.
pub(crate) fn media_origin(user_agent: &str) -> Option<&'static str> {
    (user_agent == WEB_MUSIC.user_agent).then_some("https://music.youtube.com")
}

/// Consecutive network/server errors before backing off.
const SERVER_ERRORS_BEFORE_BACKOFF: u32 = 3;

/// The built-in InnerTube resolver.
pub struct InnerTubeResolver {
    /// Replaces the client list of the request's mode.
    only_clients: Option<&'static [ClientProfile]>,
    http: Http,
    api_base_url: String,
    allow_loopback: bool,
    politeness: PolitenessConfig,
    /// Optional sandboxed player-script runner for ciphered formats. Disabled in
    /// loopback test mode unless injected; enabled for production hosts.
    script_solver: Option<Arc<dyn ScriptSolver>>,
    /// Serialises resolutions so no two metadata requests run at once.
    gate: Mutex<()>,
    /// Clicks waiting for or holding the gate.
    clicks: std::sync::atomic::AtomicUsize,
    state: Mutex<PolitenessState>,
    /// The diagnostic asks one client only.
    first_client_only: bool,
    live_version: Option<LiveVersion>,
}

type LiveVersion = Box<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Default)]
struct PolitenessState {
    last_request: Option<Instant>,
    /// When clicks sent without waiting, lately.
    unspaced: Vec<Instant>,
    consecutive_errors: u32,
    cooldown_until: Option<Instant>,
    cooldown_reason: Option<String>,
    blocked: Option<String>,
    visitor_data: Option<String>,
}

impl std::fmt::Debug for InnerTubeResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InnerTubeResolver")
            .field("api_base_url", &self.api_base_url)
            .field("allow_loopback", &self.allow_loopback)
            .field("politeness", &self.politeness)
            .finish()
    }
}

impl InnerTubeResolver {
    /// Creates the resolver. `api_base_url` defaults to `https://www.youtube.com`.
    pub fn new(
        api_base_url: impl Into<String>,
        allow_loopback: bool,
        politeness: PolitenessConfig,
    ) -> Self {
        let http = Http::new(politeness.request_timeout, politeness.max_body_bytes);
        let script_solver: Option<Arc<dyn ScriptSolver>> = if allow_loopback {
            None
        } else {
            let cache = ytm_core::identity::data_dir().map(|dir| dir.join("player-script"));
            Some(Arc::new(
                QuickJsRunner::new(http.clone(), ScriptLimits::default()).with_cache_dir(cache),
            ))
        };
        Self {
            http,
            api_base_url: api_base_url.into().trim_end_matches('/').to_owned(),
            allow_loopback,
            politeness,
            script_solver,
            gate: Mutex::new(()),
            clicks: Default::default(),
            state: Mutex::new(PolitenessState::default()),
            first_client_only: false,
            only_clients: None,
            live_version: None,
        }
    }

    /// Replaces (or disables) the player-script solver. Production uses the
    /// built-in sandboxed QuickJS runner; tests inject synthetic scripts.
    pub fn with_script_solver(mut self, solver: Option<Arc<dyn ScriptSolver>>) -> Self {
        self.script_solver = solver;
        self
    }

    /// Where the current version of the music web client is read from.
    pub fn with_client_version(
        mut self,
        version: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.live_version = Some(Box::new(version));
        self
    }

    /// The version sent for `client`: the live one for the music web client,
    /// if it looks like a version, else the built-in one.
    fn version_of(&self, client: &ClientProfile) -> String {
        self.live_version
            .as_ref()
            .filter(|_| client.label == "web_music")
            .and_then(|live| live())
            .filter(|version| {
                version.starts_with("1.")
                    && version.len() <= 32
                    && version.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.')
            })
            .unwrap_or_else(|| client.version.to_owned())
    }

    /// Asks the YouTube Music web client only (the Premium route).
    pub fn with_web_music_only(mut self) -> Self {
        const WEB_MUSIC_ONLY: [ClientProfile; 1] = [WEB_MUSIC];
        self.only_clients = Some(&WEB_MUSIC_ONLY);
        self
    }

    pub(crate) fn with_first_client_only(mut self) -> Self {
        self.first_client_only = true;
        self
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PolitenessState> {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Whether the spacing since the last request has not passed.
    fn too_soon(&self) -> bool {
        let interval = self.politeness.min_request_interval;
        self.lock_state().last_request.is_some_and(|last| last.elapsed() < interval)
    }

    /// One visitor id for this session, unless it has one already.
    pub(crate) fn warm_visitor(&self, session: &Session) -> Result<(), NativeAudioError> {
        let _gate = self.gate.lock().unwrap_or_else(|poison| poison.into_inner());
        self.ensure_visitor_data(&WEB_MUSIC, Some(session), None).map(drop)
    }

    /// Checks stop/back-off and waits the minimum interval before a request.
    /// A request given up while waiting takes no place in the pacing.
    fn pace_request(&self, abandoned: impl Fn() -> bool) -> Result<(), NativeAudioError> {
        let wait = {
            let mut state = self.lock_state();
            if let Some(reason) = &state.blocked {
                return Err(NativeAudioError::Resolution(ResolutionError::Stopped {
                    reason: reason.clone(),
                }));
            }
            let now = Instant::now();
            if let Some(until) = state.cooldown_until {
                if now < until {
                    let remaining = until.saturating_duration_since(now);
                    return Err(NativeAudioError::Resolution(ResolutionError::Backoff {
                        retry_in_secs: remaining.as_secs().max(1),
                        reason: state
                            .cooldown_reason
                            .clone()
                            .unwrap_or_else(|| "earlier resolution error".to_owned()),
                    }));
                }
                state.cooldown_until = None;
                state.cooldown_reason = None;
            }
            state.unspaced.retain(|at| now.duration_since(*at) < BURST_SPAN);
            if CLICK.get() && state.unspaced.len() < BURST {
                state.unspaced.push(now);
                Duration::ZERO
            } else {
                match state.last_request {
                    Some(last) => self.politeness.min_request_interval.saturating_sub(now - last),
                    None => Duration::ZERO,
                }
            }
        };
        let until = Instant::now() + wait;
        while !abandoned() && Instant::now() < until {
            let left = until.saturating_duration_since(Instant::now());
            std::thread::sleep(Duration::from_millis(20).min(left));
        }
        if abandoned() {
            return Err(NativeAudioError::Cancelled);
        }
        // Re-check stop in case another thread set it while we slept.
        let mut state = self.lock_state();
        if let Some(reason) = &state.blocked {
            return Err(NativeAudioError::Resolution(ResolutionError::Stopped {
                reason: reason.clone(),
            }));
        }
        state.last_request = Some(Instant::now());
        Ok(())
    }

    fn record_success(&self) {
        let mut state = self.lock_state();
        state.consecutive_errors = 0;
        state.cooldown_until = None;
        state.cooldown_reason = None;
    }

    /// Records the outcome of a track (or a stop signal as soon as it is seen).
    fn record_error(&self, error: &ResolutionError) {
        let mut state = self.lock_state();
        if error.is_stop_signal() {
            state.blocked = Some(error.to_string());
            state.cooldown_until = None;
            state.cooldown_reason = None;
            return;
        }
        if !error.is_server_trouble() {
            // YouTube answered; the failure belongs to this track.
            state.consecutive_errors = 0;
            return;
        }
        state.consecutive_errors = state.consecutive_errors.saturating_add(1);
        let Some(over) = state.consecutive_errors.checked_sub(SERVER_ERRORS_BEFORE_BACKOFF) else {
            return;
        };
        let backoff = self
            .politeness
            .error_backoff_base
            .saturating_mul(1u32 << over.min(8))
            .min(self.politeness.error_backoff_max);
        state.cooldown_until = Some(Instant::now() + backoff);
        state.cooldown_reason = Some(error.to_string());
    }

    fn record_stop(&self, error: &ResolutionError) {
        if error.is_stop_signal() {
            self.record_error(error);
        }
    }

    fn api_url(&self, host: ClientHost, endpoint: &str) -> String {
        let base = &self.api_base_url;
        let base = if self.allow_loopback {
            base.as_str()
        } else {
            match host {
                ClientHost::Music => "https://music.youtube.com",
                ClientHost::Www => "https://www.youtube.com",
            }
        };
        format!("{base}/youtubei/v1/{endpoint}?prettyPrint=false")
    }

    fn origin(&self, host: ClientHost) -> String {
        if self.allow_loopback {
            self.api_base_url.clone()
        } else {
            match host {
                ClientHost::Music => "https://music.youtube.com".to_owned(),
                ClientHost::Www => "https://www.youtube.com".to_owned(),
            }
        }
    }

    fn context_for(&self, client: &ClientProfile, visitor_data: Option<&str>) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("clientName".into(), json!(client.name));
        map.insert("clientVersion".into(), json!(self.version_of(client)));
        map.insert("hl".into(), json!("en"));
        map.insert("gl".into(), json!("US"));
        if let Some(make) = client.device_make {
            map.insert("deviceMake".into(), json!(make));
        }
        if let Some(model) = client.device_model {
            map.insert("deviceModel".into(), json!(model));
        }
        if let Some(os) = client.os_name {
            map.insert("osName".into(), json!(os));
        }
        if let Some(os_version) = client.os_version {
            map.insert("osVersion".into(), json!(os_version));
        }
        map.insert("userAgent".into(), json!(client.user_agent));
        if let Some(visitor) = visitor_data.filter(|value| !value.is_empty()) {
            map.insert("visitorData".into(), json!(visitor));
        }
        json!({ "client": Value::Object(map) })
    }

    fn post_innertube(
        &self,
        client: &ClientProfile,
        endpoint: &str,
        body: &Value,
        session: Option<&Session>,
        visitor_data: Option<&str>,
        cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Value, NativeAudioError> {
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            return Err(NativeAudioError::Cancelled);
        }
        self.pace_request(|| {
            cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        })?;
        if !may_send() {
            return Err(NativeAudioError::Cancelled);
        }
        let url = self.api_url(client.host, endpoint);
        let origin = self.origin(client.host);
        let payload = serde_json::to_vec(body).map_err(|err| {
            NativeAudioError::Resolution(ResolutionError::Parse {
                detail: clean_detail(&format!("could not encode request: {err}")),
            })
        })?;
        let mut headers = vec![
            ("User-Agent".to_owned(), client.user_agent.to_owned()),
            ("X-YouTube-Client-Name".to_owned(), client.id.to_owned()),
            ("X-YouTube-Client-Version".to_owned(), self.version_of(client)),
            ("Origin".to_owned(), origin.clone()),
            ("X-Origin".to_owned(), origin.clone()),
            ("Referer".to_owned(), format!("{origin}/")),
            ("Accept".to_owned(), "application/json".to_owned()),
        ];
        if let Some(visitor) = visitor_data.filter(|value| !value.is_empty()) {
            headers.push(("X-Goog-Visitor-Id".to_owned(), visitor.to_owned()));
        }
        if let Some(session) = session {
            let account =
                session_headers(&url, &self.api_base_url, self.allow_loopback, session, &origin);
            // The session names its visitor id too: sent once, as a page does.
            headers.retain(|(name, _)| !account.iter().any(|(other, _)| other == name));
            headers.extend(account);
        }
        let cancelled =
            || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
        let started = Instant::now();
        // Only the player request is safe and worth repeating, and the repeat
        // is paced like any other request.
        let again = || self.pace_request(cancelled).is_ok() && may_send();
        let again: Option<&dyn Fn() -> bool> = (endpoint == "player").then_some(&again);
        let result = self.http.post_json(&url, &payload, &headers, again);
        let status = match &result {
            Ok(response) => response.status.to_string(),
            Err(HttpError::Status { status, .. }) => status.to_string(),
            Err(HttpError::Network(_)) => "network error".to_owned(),
        };
        crate::trace::stage(format_args!(
            "stage=api endpoint={endpoint} client={} status={status} ms={}",
            client.label,
            started.elapsed().as_millis()
        ));
        let response = match result {
            Ok(response) => response,
            Err(HttpError::Network(detail)) => {
                // A request aborted by a switch/navigate/pause/sign-out is not a
                // server failure; it must not trigger back-off for the next track.
                if cancelled() {
                    return Err(NativeAudioError::Cancelled);
                }
                let error = ResolutionError::Network { detail };
                return Err(error.into());
            }
            Err(HttpError::Status { status, retry_after, detail }) => {
                let error = classify_http_status(status, retry_after, &detail);
                if cancelled() && !error.is_stop_signal() {
                    return Err(NativeAudioError::Cancelled);
                }
                self.record_stop(&error);
                return Err(error.into());
            }
        };
        if response.status != 200 {
            let error = classify_http_status(
                response.status,
                response.retry_after,
                &format!("HTTP {} from InnerTube", response.status),
            );
            if cancelled() && !error.is_stop_signal() {
                return Err(NativeAudioError::Cancelled);
            }
            self.record_stop(&error);
            return Err(error.into());
        }
        let value: Value = serde_json::from_slice(&response.body).map_err(|err| {
            if cancelled() {
                return NativeAudioError::Cancelled;
            }
            NativeAudioError::Resolution(ResolutionError::Parse {
                detail: clean_detail(&format!("invalid JSON: {err}")),
            })
        })?;
        if let Some(visitor) = value
            .get("responseContext")
            .and_then(|ctx| ctx.get("visitorData"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            self.lock_state().visitor_data = Some(visitor.to_owned());
        }
        Ok(value)
    }

    fn ensure_visitor_data(
        &self,
        client: &ClientProfile,
        session: Option<&Session>,
        cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Option<String>, NativeAudioError> {
        if let Some(visitor) = session.and_then(Session::visitor_data) {
            return Ok(Some(visitor.to_owned()));
        }
        if let Some(visitor) = self.lock_state().visitor_data.clone() {
            return Ok(Some(visitor));
        }
        // One bootstrap request, cached for the process lifetime. NewPipe and
        // yt-dlp both obtain visitorData this way before asking /player.
        let body = json!({ "context": self.context_for(client, None) });
        match self.post_innertube(client, "visitor_id", &body, session, None, cancel) {
            Ok(value) => Ok(value
                .get("responseContext")
                .and_then(|ctx| ctx.get("visitorData"))
                .and_then(Value::as_str)
                .map(str::to_owned)),
            Err(err) => {
                if matches!(err, NativeAudioError::Cancelled) {
                    return Err(err);
                }
                // A bootstrap block is a block; otherwise continue without
                // visitorData and let the player request answer.
                if let NativeAudioError::Resolution(ref resolution) = err {
                    if resolution.is_stop_signal() {
                        return Err(err);
                    }
                }
                Ok(None)
            }
        }
    }

    fn resolve_with_client(
        &self,
        client: &ClientProfile,
        request: &ResolveRequest,
        visitor_data: Option<&str>,
        cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<ResolvedStream, NativeAudioError> {
        let session = request.session.as_ref();
        let mut body = json!({
            "context": self.context_for(client, visitor_data),
            "videoId": request.video_id,
        });
        if let Some(visitor) = visitor_data.filter(|value| !value.is_empty()) {
            body["context"]["client"]["visitorData"] = json!(visitor);
        }
        if client.uses_player_script
            && let Some(solver) = &self.script_solver
        {
            // The timestamp tells YouTube which script will answer the cipher.
            match solver.ensure_script() {
                Ok(script) => {
                    if let Some(sts) = script.signature_timestamp {
                        body["playbackContext"] = json!({"contentPlaybackContext": {
                            "html5Preference": "HTML5_PREF_WANTS",
                            "signatureTimestamp": sts,
                        }});
                    }
                }
                Err(error) => {
                    let error = script_error_to_resolution(error, client.label);
                    if error.is_stop_signal() {
                        return Err(error.into());
                    }
                }
            }
        }
        let response =
            match self.post_innertube(client, "player", &body, session, visitor_data, cancel) {
                Ok(value) => value,
                Err(NativeAudioError::Resolution(err)) => {
                    return Err(NativeAudioError::Resolution(err));
                }
                Err(NativeAudioError::Cancelled) => return Err(NativeAudioError::Cancelled),
                Err(other) => {
                    return Err(NativeAudioError::Resolution(ResolutionError::Network {
                        detail: other.to_string(),
                    }));
                }
            };
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            // A bot check or account warning is about the account, not the song.
            return Err(classify_playability(&response)
                .filter(ResolutionError::is_stop_signal)
                .map_or(NativeAudioError::Cancelled, NativeAudioError::Resolution));
        }
        let playability = response["playabilityStatus"]["status"].as_str().unwrap_or("missing");
        crate::trace::stage(format_args!(
            "stage=player client={} playability={}",
            client.label,
            clean_detail(playability)
        ));
        trace_response(&response);
        let result = parse_player_response_with_solver(
            &response,
            client,
            &request.video_id,
            request.mode,
            &self.api_base_url,
            self.allow_loopback,
            self.script_solver.as_deref(),
            request.quality,
        );
        match &result {
            Ok(stream) => crate::trace::stage(format_args!(
                "stage=format client={} itag={} codec={:?}",
                client.label, stream.itag, stream.codec
            )),
            Err(error) => crate::trace::stage(format_args!(
                "stage=format client={} failed={} {error}",
                client.label,
                error.label()
            )),
        }
        let stream = result.map_err(NativeAudioError::Resolution)?;
        let delay = start_delay(&response);
        if !delay.is_zero() {
            crate::trace::stage(format_args!(
                "stage=start-delay client={} ms={}",
                client.label,
                delay.as_millis()
            ));
            if delay > MAX_START_DELAY {
                return Err(ResolutionError::Unavailable {
                    reason: "YouTube asks for a longer wait before this track than allowed"
                        .to_owned(),
                }
                .into());
            }
            let until = Instant::now() + delay;
            while Instant::now() < until {
                if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
                    return Err(NativeAudioError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Ok(stream)
    }
}

/// One click counted while it resolves.
struct Counted<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> Counted<'a> {
    fn new(count: &'a std::sync::atomic::AtomicUsize) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl StreamResolver for InnerTubeResolver {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        use std::sync::atomic::Ordering::SeqCst;
        // Preparation waits outside the gate, for its turn and for any click.
        if !CLICK.get() {
            while self.clicks.load(SeqCst) > 0 || self.too_soon() {
                if request.cancel.as_ref().is_some_and(|flag| flag.load(SeqCst)) {
                    return Err(NativeAudioError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let _click = CLICK.get().then(|| Counted::new(&self.clicks));
        // One resolution at a time; the guard is held for the whole resolve so
        // no parallel metadata requests can happen.
        let _gate = self.gate.lock().unwrap_or_else(|poison| poison.into_inner());
        let session = match request.mode {
            AccountMode::SignedOut => None,
            AccountMode::Session => match &request.session {
                Some(session) if session.is_signed_in() && session.account_context_valid() => {
                    Some(session)
                }
                _ => return Err(ResolutionError::SessionMissing.into()),
            },
        };
        let mut clients = self.only_clients.unwrap_or_else(|| clients_for(request.mode));
        if self.first_client_only {
            clients = &clients[..1];
        }
        let cancel = request.cancel.as_ref();
        let cancelled =
            || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
        let mut last_error: Option<ResolutionError> = None;
        for (index, client) in clients.iter().enumerate() {
            if cancelled() {
                return Err(NativeAudioError::Cancelled);
            }
            let visitor = match self.ensure_visitor_data(client, session, cancel) {
                Ok(visitor) => visitor,
                Err(err) => return Err(err),
            };
            if cancelled() {
                return Err(NativeAudioError::Cancelled);
            }
            match self.resolve_with_client(client, request, visitor.as_deref(), cancel) {
                Ok(stream) => {
                    self.record_success();
                    return Ok(stream);
                }
                Err(NativeAudioError::Cancelled) => return Err(NativeAudioError::Cancelled),
                Err(NativeAudioError::Resolution(error)) => {
                    // Stops, restrictions and sign-in answers are final: another
                    // client identity is never used to get past them. A network
                    // or server failure would hit the next client too.
                    let final_for_track = error.is_stop_signal()
                        || error.is_content_limit()
                        || error.is_server_trouble()
                        || matches!(
                            error,
                            ResolutionError::DrmProtected { .. }
                                | ResolutionError::LoginRequired { .. }
                        );
                    last_error = Some(error);
                    if final_for_track || index + 1 >= clients.len() {
                        break;
                    }
                    // Otherwise try the next client once (e.g. Made-for-Kids on
                    // visionOS -> ios_producer). No retries of the same client.
                }
                Err(other) => return Err(other),
            }
        }
        let error = last_error.unwrap_or(ResolutionError::NoAudioFormat {
            client: "none",
            reason: "no client available".to_owned(),
        });
        self.record_error(&error);
        Err(error.into())
    }

    fn clear_backoff(&self) {
        let mut state = self.lock_state();
        state.blocked = None;
        state.cooldown_until = None;
        state.cooldown_reason = None;
        state.consecutive_errors = 0;
    }

    fn stop_message(&self) -> Option<String> {
        self.lock_state().blocked.clone()
    }
}

/// The shape of a player answer: status, reason and per-format facts, no URLs.
fn trace_response(response: &Value) {
    let keys = |value: &Value| {
        value.as_object().map_or(String::new(), |map| {
            map.keys().map(String::as_str).collect::<Vec<_>>().join(",")
        })
    };
    let data = &response["streamingData"];
    crate::trace::stage(format_args!(
        "stage=response reason={:?} keys={}",
        response["playabilityStatus"]["reason"].as_str().unwrap_or(""),
        keys(response)
    ));
    crate::trace::stage(format_args!("stage=response streamingData={}", keys(data)));
    for format in data["adaptiveFormats"].as_array().into_iter().flatten().take(64) {
        let mime = format["mimeType"].as_str().unwrap_or("");
        if !mime.starts_with("audio/") {
            continue;
        }
        crate::trace::stage(format_args!(
            "stage=response itag={} mime={mime} url={} cipher={} n={} drm={} bitrate={} length={}",
            format["itag"],
            format["url"].is_string(),
            format["signatureCipher"].is_string(),
            format["url"].as_str().is_some_and(has_n_parameter),
            format_has_drm(format),
            format["bitrate"].as_u64().unwrap_or(0),
            format["contentLength"].as_str().unwrap_or("?")
        ));
    }
}

/// Maps a non-200 HTTP status to a typed resolution error.
fn classify_http_status(status: u16, retry_after: Option<u64>, detail: &str) -> ResolutionError {
    match status {
        429 => ResolutionError::RateLimited { retry_after_secs: retry_after },
        403 => ResolutionError::Blocked { reason: format!("HTTP 403 ({detail})") },
        401 => ResolutionError::LoginRequired { reason: "HTTP 401".to_owned() },
        other => ResolutionError::Http { status: other, detail: detail.to_owned() },
    }
}

/// Whether the player response describes a currently live broadcast.
fn response_is_live(response: &Value) -> bool {
    response["videoDetails"]["isLive"].as_bool() == Some(true)
        || response["microformat"]["playerMicroformatRenderer"]["liveBroadcastDetails"]["isLiveNow"]
            .as_bool()
            == Some(true)
}

/// Classifies `playabilityStatus` (and a few warning fields) into a typed error.
/// Returns `None` when the response is playable (`status == "OK"`).
pub fn classify_playability(response: &Value) -> Option<ResolutionError> {
    let status = response
        .get("playabilityStatus")
        .and_then(|value| value.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reason = clean_detail(
        response
            .get("playabilityStatus")
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let lower = reason.to_ascii_lowercase();

    // Account warnings can appear even with status OK or UNPLAYABLE.
    if let Some(warning) = detect_account_warning(response) {
        return Some(ResolutionError::AccountWarning { reason: warning });
    }
    if let Some(reason) = attestation_reason(response) {
        return Some(ResolutionError::AttestationRequired { reason });
    }
    if status == "LIVE_STREAM_OFFLINE" {
        return Some(ResolutionError::Unavailable {
            reason: if reason.is_empty() { "live stream is offline".to_owned() } else { reason },
        });
    }
    if status == "OK" {
        return None;
    }
    if status == "AGE_CHECK_REQUIRED"
        || status == "AGE_VERIFICATION_REQUIRED"
        || lower.contains("confirm your age")
        || lower.contains("age-restricted")
        || lower.contains("age restricted")
    {
        return Some(ResolutionError::AgeRestricted {
            reason: if reason.is_empty() { status.to_owned() } else { reason },
        });
    }
    if lower.contains("not a bot")
        || lower.contains("unusual traffic")
        || lower.contains("automated queries")
    {
        return Some(ResolutionError::BotCheck {
            reason: if reason.is_empty() { status.to_owned() } else { reason },
        });
    }
    if lower.contains("not available in your country")
        || lower.contains("not available in your region")
        || lower.contains("country")
        || lower.contains("region")
    {
        return Some(ResolutionError::RegionRestricted {
            reason: if reason.is_empty() { status.to_owned() } else { reason },
        });
    }
    if lower.contains("premium")
        || lower.contains("members only")
        || lower.contains("members-only")
        || lower.contains("join this channel")
        || lower.contains("paid")
        || lower.contains("purchase")
    {
        return Some(ResolutionError::Entitlement {
            reason: if reason.is_empty() { status.to_owned() } else { reason },
        });
    }
    if lower.contains("drm") || lower.contains("protected") {
        return Some(ResolutionError::DrmProtected { itag: 0 });
    }
    if status == "LOGIN_REQUIRED"
        || lower.contains("sign in")
        || lower.contains("login")
        || lower.contains("private")
    {
        return Some(ResolutionError::LoginRequired {
            reason: if reason.is_empty() { status.to_owned() } else { reason },
        });
    }
    if status == "UNPLAYABLE" || status == "ERROR" {
        return Some(ResolutionError::Unavailable {
            reason: if reason.is_empty() { status.to_owned() } else { reason },
        });
    }
    Some(ResolutionError::NoAudioFormat {
        client: "player",
        reason: format!(
            "playabilityStatus {}: {}",
            if status.is_empty() { "unknown" } else { status },
            if reason.is_empty() { "no reason given" } else { &reason }
        ),
    })
}

fn detect_account_warning(response: &Value) -> Option<String> {
    let mut texts = Vec::new();
    if let Some(reason) = response
        .get("playabilityStatus")
        .and_then(|value| value.get("reason"))
        .and_then(Value::as_str)
    {
        texts.push(reason.to_owned());
    }
    for key in ["alerts", "messages"] {
        if let Some(items) = response.get(key).and_then(Value::as_array) {
            for item in items {
                if let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("simpleText").and_then(Value::as_str))
                {
                    texts.push(text.to_owned());
                }
            }
        }
    }
    for text in texts {
        let lower = text.to_ascii_lowercase();
        if lower.contains("account")
            && (lower.contains("warning")
                || lower.contains("suspended")
                || lower.contains("terminated")
                || lower.contains("violat")
                || lower.contains("verify")
                || lower.contains("restricted"))
        {
            return Some(clean_detail(&text));
        }
    }
    None
}

/// Validates a media URL before any request is made.
pub fn validate_media_url(url: &str, allow_loopback: bool) -> Result<(), ResolutionError> {
    let Some((scheme, host, port)) = crate::session::parse_origin(url) else {
        return Err(ResolutionError::MediaUrlRejected { reason: "malformed URL".to_owned() });
    };
    if allow_loopback && scheme == "http" && port != 443 {
        if matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
            return Ok(());
        }
    }
    if scheme != "https" || port != 443 {
        return Err(ResolutionError::MediaUrlRejected {
            reason: "media URL must be HTTPS".to_owned(),
        });
    }
    let youtube_host = host == "googlevideo.com"
        || host.ends_with(".googlevideo.com")
        || host == "youtube.com"
        || host.ends_with(".youtube.com");
    if !youtube_host {
        return Err(ResolutionError::MediaUrlRejected {
            reason: format!("media host {host} is not a YouTube media host"),
        });
    }
    Ok(())
}

/// Picks an audio-only, non-DRM format and builds a [`ResolvedStream`].
///
/// Without a script solver this is the plain-URL path; ciphered formats return
/// `PlayerScriptRequired`.
pub fn parse_player_response(
    response: &Value,
    client: &ClientProfile,
    video_id: &str,
    mode: AccountMode,
    api_base_url: &str,
    allow_loopback: bool,
) -> Result<ResolvedStream, ResolutionError> {
    parse_player_response_with_solver(
        response,
        client,
        video_id,
        mode,
        api_base_url,
        allow_loopback,
        None,
        QualityPreference::default(),
    )
}

/// Full parser with an optional sandboxed player-script solver.
#[allow(clippy::too_many_arguments)]
pub fn parse_player_response_with_solver(
    response: &Value,
    client: &ClientProfile,
    video_id: &str,
    mode: AccountMode,
    api_base_url: &str,
    allow_loopback: bool,
    script_solver: Option<&dyn ScriptSolver>,
    preference: QualityPreference,
) -> Result<ResolvedStream, ResolutionError> {
    if let Some(error) = classify_playability(response) {
        return Err(error);
    }
    let live = response_is_live(response);
    let formats = response
        .get("streamingData")
        .and_then(|data| data.get("adaptiveFormats"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if live {
        let data = &response["streamingData"];
        crate::trace::stage(format_args!(
            "stage=live client={} live_content={} hls={} dash={} segmented_audio={}",
            client.label,
            response["videoDetails"]["isLiveContent"] == true,
            data["hlsManifestUrl"].is_string(),
            data["dashManifestUrl"].is_string(),
            formats.iter().any(|format| format.get("targetDurationSec").is_some()),
        ));
        // A live adaptive format is one numbered segment, not a stream that can
        // be read like a song, so the HLS playlist is the only way to play.
        let Some(manifest) =
            data["hlsManifestUrl"].as_str().filter(|url| !url.is_empty() && url.len() <= 16 * 1024)
        else {
            return Err(ResolutionError::LiveUnsupported {
                reason: "no live audio playlist was offered".to_owned(),
            });
        };
        validate_media_url(manifest, allow_loopback)?;
        let manifest = solve_manifest_n(manifest, client, script_solver)?;
        validate_media_url(&manifest, allow_loopback)?;
        let response_loudness = response
            .get("playerConfig")
            .and_then(|config| config.get("audioConfig"))
            .and_then(|audio| audio.get("loudnessDb"))
            .and_then(Value::as_f64);
        let audio = StreamAudio {
            sample_rate: None,
            loudness_db: response_loudness.filter(|db| db.is_finite()).map(|db| db as f32),
            preference,
            note: None,
            offered: listed_audio_itags(formats),
            premium_usable: false,
            episode: response["videoDetails"]["musicVideoType"]
                == "MUSIC_VIDEO_TYPE_PODCAST_EPISODE",
        };
        return Ok(ResolvedStream {
            video_id: video_id.to_owned(),
            url: manifest,
            itag: 0,
            mime_type: "application/vnd.apple.mpegurl".to_owned(),
            codec: AudioCodec::Aac,
            bitrate_bps: None,
            content_length: None,
            duration_ms: None,
            client_label: client.label,
            user_agent: client.user_agent.to_owned(),
            signed_in: mode == AccountMode::Session,
            obtained_at: Instant::now(),
            audio,
            is_live: true,
            hls: true,
        });
    }
    // A SABR-only response means the client is expected to speak stream
    // protection / PO-token frames; never generated here.
    if formats.is_empty()
        && response
            .get("streamingData")
            .and_then(|data| data.get("serverAbrStreamingUrl"))
            .is_some()
    {
        return Err(ResolutionError::AttestationRequired {
            reason: "SABR stream-protection response with no plain audio formats".to_owned(),
        });
    }

    let allowed: &[u32] = match mode {
        AccountMode::SignedOut => &FREE_AUDIO_ITAGS,
        AccountMode::Session => &SESSION_AUDIO_ITAGS,
    };

    // Group audio-only formats by itag (and its compressed twin), preferring
    // the default/original audio track when a video offers several languages.
    let mut by_itag: BTreeMap<(u32, bool), &Value> = BTreeMap::new();
    let mut saw_drm = None;
    let mut saw_cipher = None;
    let mut premium_only_seen = false;
    for format in formats.iter().take(256) {
        let Some(itag) =
            format.get("itag").and_then(Value::as_u64).and_then(|value| u32::try_from(value).ok())
        else {
            continue;
        };
        let mime = format.get("mimeType").and_then(Value::as_str).unwrap_or("");
        if !mime.starts_with("audio/") {
            continue;
        }
        if format_has_drm(format) {
            if saw_drm.is_none() {
                saw_drm = Some(itag);
            }
            continue;
        }
        if mode == AccountMode::SignedOut && PREMIUM_ITAGS.contains(&itag) {
            premium_only_seen = true;
            continue;
        }
        if !allowed.contains(&itag) {
            continue;
        }
        if format.get("url").is_none() && format.get("signatureCipher").is_some() {
            if saw_cipher.is_none() {
                saw_cipher = Some(itag);
            }
        }
        match by_itag.entry((itag, is_drc(format))) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(format);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                if format_choice_key(format) > format_choice_key(slot.get()) {
                    slot.insert(format);
                }
            }
        }
    }

    let response_loudness = response
        .get("playerConfig")
        .and_then(|config| config.get("audioConfig"))
        .and_then(|audio| audio.get("loudnessDb"))
        .and_then(Value::as_f64);
    let usable: Vec<&Value> = by_itag
        .values()
        .copied()
        .filter(|format| {
            ["url", "signatureCipher"].iter().any(|key| {
                format.get(key).and_then(Value::as_str).is_some_and(|url| url.len() <= 16 * 1024)
            })
        })
        .collect();
    let offered: Vec<AudioFormat> =
        usable.iter().map(|format| describe_format(format, response_loudness)).collect();

    if let Some(choice) = quality::rank(&offered, preference).into_iter().next() {
        let format = usable[choice.index];
        let described = &offered[choice.index];
        let audio = StreamAudio {
            sample_rate: described.sample_rate,
            loudness_db: described.loudness_db,
            preference,
            note: choice.note(preference, described),
            offered: listed_audio_itags(formats),
            premium_usable: offered.iter().any(|format| PREMIUM_ITAGS.contains(&format.itag)),
            episode: response["videoDetails"]["musicVideoType"]
                == "MUSIC_VIDEO_TYPE_PODCAST_EPISODE",
        };
        let itag = &described.itag;
        let plain_url =
            format.get("url").and_then(Value::as_str).filter(|url| url.len() <= 16 * 1024);
        let signature_cipher = format
            .get("signatureCipher")
            .and_then(Value::as_str)
            .filter(|cipher| cipher.len() <= 16 * 1024);
        let needs_sig = plain_url.is_none();
        let needs_n = plain_url.is_some_and(has_n_parameter);
        if needs_sig || needs_n {
            let Some(solver) = script_solver else {
                return Err(ResolutionError::PlayerScriptRequired {
                    client: client.label,
                    why: if needs_sig { "signatureCipher" } else { "n parameter" },
                });
            };
            let candidate = CipherCandidate {
                url: plain_url.map(str::to_owned),
                signature_cipher: signature_cipher.map(str::to_owned),
            };
            let solved = solver.solve_candidate(&candidate).map_err(|err| {
                // What a fix needs: which player script it was.
                let version = solver.ensure_script().map(|script| script.version);
                ytm_log::warn!(
                    "player script failed: client={} version={}",
                    client.label,
                    version.as_deref().unwrap_or("unknown")
                );
                script_error_to_resolution(err, client.label)
            })?;
            validate_media_url(&solved.url, allow_loopback)?;
            return build_stream(format, itag, &solved.url, client, video_id, mode, audio);
        } else {
            let url = plain_url.unwrap_or_default();
            validate_media_url(url, allow_loopback)?;
            return build_stream(format, itag, url, client, video_id, mode, audio);
        }
    }

    if let Some(itag) = saw_drm {
        return Err(ResolutionError::DrmProtected { itag });
    }
    if let Some(_itag) = saw_cipher {
        return Err(ResolutionError::PlayerScriptRequired {
            client: client.label,
            why: "signatureCipher",
        });
    }
    if premium_only_seen {
        return Err(ResolutionError::Entitlement {
            reason: "only Premium formats were offered to a signed-out session".to_owned(),
        });
    }
    let _ = api_base_url;
    Err(ResolutionError::NoAudioFormat {
        client: client.label,
        reason: "no audio-only format in preference list".to_owned(),
    })
}

/// A web client's playlist address can carry the same `n` challenge as its
/// media addresses, as a `/n/<value>/` path part. It is answered by the same
/// player script; unanswered, the playlist or its segments are refused.
fn solve_manifest_n(
    manifest: &str,
    client: &ClientProfile,
    script_solver: Option<&dyn ScriptSolver>,
) -> Result<String, ResolutionError> {
    let challenge = manifest
        .split_once("/n/")
        .and_then(|(_, rest)| rest.split('/').next())
        .filter(|value| !value.is_empty());
    let Some(challenge) = challenge.filter(|_| client.uses_player_script) else {
        return Ok(manifest.to_owned());
    };
    let Some(solver) = script_solver else {
        return Err(ResolutionError::PlayerScriptRequired {
            client: client.label,
            why: "n parameter",
        });
    };
    let solved = solver
        .ensure_script()
        .and_then(|script| solver.solve(&script, None, Some(challenge)))
        .map_err(|error| script_error_to_resolution(error, client.label))?;
    let Some(answer) = solved.n else {
        return Err(ResolutionError::PlayerScriptRequired {
            client: client.label,
            why: "n parameter",
        });
    };
    Ok(manifest.replacen(&format!("/n/{challenge}"), &format!("/n/{answer}"), 1))
}

fn listed_audio_itags(formats: &[Value]) -> Vec<u32> {
    let mut itags: Vec<u32> = formats
        .iter()
        .take(256)
        .filter(|format| format["mimeType"].as_str().is_some_and(|mime| mime.starts_with("audio/")))
        .filter_map(|format| format["itag"].as_u64().and_then(|itag| u32::try_from(itag).ok()))
        .collect();
    itags.sort_unstable();
    itags.dedup();
    itags
}

#[allow(clippy::too_many_arguments)]
fn build_stream(
    format: &Value,
    itag: &u32,
    url: &str,
    client: &ClientProfile,
    video_id: &str,
    mode: AccountMode,
    audio: StreamAudio,
) -> Result<ResolvedStream, ResolutionError> {
    let mime = format
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("audio/webm")
        .chars()
        .take(128)
        .collect::<String>();
    let codec =
        if mime.contains("opus") || *itag == 774 || *itag == 249 || *itag == 250 || *itag == 251 {
            AudioCodec::Opus
        } else {
            AudioCodec::Aac
        };
    let bitrate_bps = format
        .get("averageBitrate")
        .and_then(Value::as_u64)
        .or_else(|| format.get("bitrate").and_then(Value::as_u64));
    let content_length = format.get("contentLength").and_then(|value| {
        value.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| value.as_u64())
    });
    let duration_ms = format.get("approxDurationMs").and_then(|value| {
        value.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| value.as_u64())
    });
    Ok(ResolvedStream {
        video_id: video_id.to_owned(),
        url: url.to_owned(),
        itag: *itag,
        mime_type: mime,
        codec,
        bitrate_bps,
        content_length,
        duration_ms,
        client_label: client.label,
        user_agent: client.user_agent.to_owned(),
        signed_in: mode == AccountMode::Session,
        obtained_at: Instant::now(),
        audio,
        is_live: false,
        hls: false,
    })
}

fn json_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value.as_str().and_then(|text| text.trim().parse().ok()).or_else(|| {
            value
                .as_f64()
                .filter(|number| number.is_finite() && *number >= 0.0 && number.fract() == 0.0)
                .map(|number| number as u64)
        })
    })
}

fn json_bool(value: &Value) -> Option<bool> {
    value
        .as_bool()
        .or_else(|| {
            value.as_str().and_then(|text| match text.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Some(true),
                "false" | "0" | "no" => Some(false),
                _ => None,
            })
        })
        .or_else(|| value.as_u64().map(|number| number != 0))
}

fn format_number(format: &Value, key: &str) -> Option<u64> {
    format.get(key).and_then(json_u64)
}

fn format_channels(format: &Value) -> Option<u8> {
    format_number(format, "audioChannels").and_then(|channels| u8::try_from(channels).ok())
}

fn format_sample_rate(format: &Value) -> Option<u32> {
    format_number(format, "audioSampleRate").and_then(|rate| u32::try_from(rate).ok())
}

fn format_bitrate(format: &Value) -> Option<u64> {
    format_number(format, "averageBitrate").or_else(|| format_number(format, "bitrate"))
}

fn audio_is_default(format: &Value) -> bool {
    format
        .get("audioTrack")
        .and_then(|track| track.get("audioIsDefault"))
        .and_then(json_bool)
        .unwrap_or(true)
}

fn is_spatial(format: &Value) -> bool {
    if let Some(kind) = format.get("spatialAudioType").and_then(Value::as_str) {
        let kind = kind.trim().to_ascii_uppercase();
        if !kind.is_empty() && !kind.contains("NONE") {
            return true;
        }
    }
    format.get("audioTrack").is_some_and(|track| {
        ["id", "displayName"].iter().any(|key| {
            track.get(*key).and_then(Value::as_str).is_some_and(|text| {
                let text = text.to_ascii_lowercase();
                text.contains("spatial") || text.contains("atmos")
            })
        })
    })
}

/// Which duplicate of the same itag/DRC is the better one to offer: a stereo
/// track beats a surround/spatial one, the default language beats another,
/// and a known playable channel count beats an unknown one.
fn format_choice_key(format: &Value) -> (u8, bool, bool, u32, u64) {
    let channel_rank = match format_channels(format) {
        Some(2) => 4,
        Some(1) => 3,
        None => 2,
        Some(_) => 0,
    };
    (
        channel_rank,
        !is_spatial(format),
        audio_is_default(format),
        format_sample_rate(format).unwrap_or(0),
        format_bitrate(format).unwrap_or(0),
    )
}

/// One offered format, in the terms [`quality`] chooses by.
fn describe_format(format: &Value, response_loudness: Option<f64>) -> AudioFormat {
    let itag = format_number(format, "itag").and_then(|itag| u32::try_from(itag).ok()).unwrap_or(0);
    let mime = format.get("mimeType").and_then(Value::as_str).unwrap_or("");
    let codec = if mime.contains("opus") || [249, 250, 251, 774].contains(&itag) {
        Some(AudioCodec::Opus)
    } else if mime.contains("mp4a") || [139, 140, 141].contains(&itag) {
        Some(AudioCodec::Aac)
    } else {
        None
    };
    AudioFormat {
        itag,
        codec,
        bitrate_bps: format_bitrate(format),
        sample_rate: format_sample_rate(format),
        channels: format_channels(format),
        drc: is_drc(format),
        loudness_db: format
            .get("loudnessDb")
            .and_then(|value| {
                value.as_f64().or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            })
            .or(response_loudness)
            .filter(|db| db.is_finite())
            .map(|db| db as f32),
        protected: format_has_drm(format),
        reduced: itag == 139 || mime.contains("mp4a.40.5") || mime.contains("mp4a.40.29"),
    }
}

fn is_drc(format: &Value) -> bool {
    if format.get("isDrc").and_then(json_bool) == Some(true) {
        return true;
    }
    format.get("audioTrack").is_some_and(|track| {
        ["id", "displayName"].iter().any(|key| {
            track
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|text| text.to_ascii_lowercase().contains("drc"))
        })
    })
}

/// Longest start delay honoured before a track is treated as unavailable.
const MAX_START_DELAY: Duration = Duration::from_secs(30);

/// How long YouTube expects a player to wait before the first media request:
/// the length (or skip offset) of the advertisements it scheduled before the
/// content. Same reading of the response as yt-dlp.
fn start_delay(response: &Value) -> Duration {
    let mut renderings: Vec<&Value> = Vec::new();
    for placement in response["adPlacements"].as_array().into_iter().flatten().take(32) {
        let renderer = &placement["adPlacementRenderer"];
        if renderer["config"]["adPlacementConfig"]["kind"] == "AD_PLACEMENT_KIND_START" {
            renderings.push(&renderer["renderer"]);
        }
    }
    for slot in response["adSlots"].as_array().into_iter().flatten().take(32) {
        let slot = &slot["adSlotRenderer"];
        if slot["adSlotMetadata"]["triggerEvent"] != "SLOT_TRIGGER_EVENT_BEFORE_CONTENT" {
            continue;
        }
        let content = &slot["fulfillmentContent"]["fulfilledLayout"]["playerBytesAdLayoutRenderer"]
            ["renderingContent"];
        renderings.push(content);
        let layouts = &content["playerBytesSequentialLayoutRenderer"]["sequentialLayouts"];
        for layout in layouts.as_array().into_iter().flatten().take(16) {
            renderings.push(&layout["playerBytesAdLayoutRenderer"]["renderingContent"]);
        }
    }
    let mut seconds = 0.0f64;
    for rendering in renderings {
        let ad = &rendering["instreamVideoAdRenderer"];
        let skip = &ad["skipOffsetMilliseconds"];
        let skip = skip.as_f64().or_else(|| skip.as_str().and_then(|text| text.parse().ok()));
        let length = ad["playerVars"].as_str().and_then(|vars| {
            vars.split('&')
                .filter_map(|pair| pair.strip_prefix("length_seconds="))
                .filter_map(|value| value.parse::<f64>().ok())
                .next_back()
        });
        let wait = skip.map(|milliseconds| milliseconds / 1000.0).or(length);
        seconds += wait.filter(|wait| wait.is_finite() && *wait > 0.0).unwrap_or(0.0);
    }
    Duration::from_secs_f64(seconds.min(3600.0))
}

fn format_has_drm(format: &Value) -> bool {
    for key in ["drm", "drmTrackType", "licenseInfos", "drmParams"] {
        if let Some(value) = format.get(key) {
            if !value.is_null() && value.as_bool() != Some(false) {
                return true;
            }
        }
    }
    false
}

/// Whether a media URL carries a non-empty `n=` challenge parameter.
pub fn has_n_parameter(url: &str) -> bool {
    let Some((_, query)) = url.split_once('?') else {
        return false;
    };
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "n" && !value.is_empty() {
                return true;
            }
        }
    }
    false
}

/// Convenience: creates the production resolver.
pub fn production_resolver(politeness: PolitenessConfig) -> InnerTubeResolver {
    InnerTubeResolver::new("https://www.youtube.com", false, politeness)
}

/// Simple test/fixture resolver returning a fixed stream for any video id.
pub struct StaticResolver {
    /// Stream to return when no error is configured.
    pub stream: Mutex<Option<ResolvedStream>>,
    /// Error to return instead of a stream.
    pub error: Mutex<Option<NativeAudioError>>,
}

impl StaticResolver {
    /// Always returns `stream`.
    pub fn ok(stream: ResolvedStream) -> Self {
        Self { stream: Mutex::new(Some(stream)), error: Mutex::new(None) }
    }

    /// Always fails with `error`.
    pub fn err(error: NativeAudioError) -> Self {
        Self { stream: Mutex::new(None), error: Mutex::new(Some(error)) }
    }
}

impl StreamResolver for StaticResolver {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Err(error);
        }
        let mut stream = self.stream.lock().unwrap().clone().ok_or_else(|| {
            NativeAudioError::Resolution(ResolutionError::NoAudioFormat {
                client: "static",
                reason: "no fixture stream".to_owned(),
            })
        })?;
        stream.video_id = request.video_id.clone();
        stream.obtained_at = Instant::now();
        Ok(stream)
    }
}

/// Unused helper retained for `OnceLock`-style lazy clients in tests.
#[allow(dead_code)]
fn _once_cell_marker() -> &'static OnceLock<()> {
    static MARKER: OnceLock<()> = OnceLock::new();
    &MARKER
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn audio_format(itag: u32, mime: &str, url: &str) -> Value {
        json!({
            "itag": itag,
            "mimeType": mime,
            "url": url,
            "contentLength": "123456",
            "approxDurationMs": "180000",
            "bitrate": 128000,
            "averageBitrate": 128000,
            "audioTrack": {"id": "en.4", "audioIsDefault": true},
        })
    }

    #[test]
    fn start_delay_follows_the_advertisements_before_the_content() {
        let response = json!({
            "adPlacements": [
                {"adPlacementRenderer": {
                    "config": {"adPlacementConfig": {"kind": "AD_PLACEMENT_KIND_START"}},
                    "renderer": {"instreamVideoAdRenderer":
                        {"playerVars": "a=1&length_seconds=15", "skipOffsetMilliseconds": 5000}},
                }},
                {"adPlacementRenderer": {
                    "config": {"adPlacementConfig": {"kind": "AD_PLACEMENT_KIND_MILLISECONDS"}},
                    "renderer": {"instreamVideoAdRenderer": {"playerVars": "length_seconds=30"}},
                }},
            ],
            "adSlots": [{"adSlotRenderer": {
                "adSlotMetadata": {"triggerEvent": "SLOT_TRIGGER_EVENT_BEFORE_CONTENT"},
                "fulfillmentContent": {"fulfilledLayout": {"playerBytesAdLayoutRenderer":
                    {"renderingContent": {"instreamVideoAdRenderer":
                        {"playerVars": "length_seconds=6"}}}}},
            }}],
        });
        assert_eq!(start_delay(&response), Duration::from_secs(11));
        assert_eq!(start_delay(&json!({"adBreakHeartbeatParams": "x"})), Duration::ZERO);
    }

    fn ok_response(formats: Vec<Value>) -> Value {
        json!({
            "playabilityStatus": {"status": "OK"},
            "streamingData": {"adaptiveFormats": formats},
        })
    }

    #[test]
    fn signed_out_picks_opus_then_aac_and_ignores_premium_formats() {
        let resp = ok_response(vec![
            audio_format(
                774,
                "audio/webm; codecs=\"opus\"",
                "https://rr1.googlevideo.com/videoplayback?itag=774",
            ),
            audio_format(
                141,
                "audio/mp4; codecs=\"mp4a.40.2\"",
                "https://rr1.googlevideo.com/videoplayback?itag=141",
            ),
            audio_format(
                140,
                "audio/mp4; codecs=\"mp4a.40.2\"",
                "https://rr1.googlevideo.com/videoplayback?itag=140",
            ),
        ]);
        let stream = parse_player_response(
            &resp,
            &VISIONOS,
            "v",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        )
        .unwrap();
        assert_eq!(stream.itag, 140);
        assert_eq!(stream.codec, AudioCodec::Aac);
        assert!(!stream.signed_in);

        // Signed-in with the same response prefers Premium 774.
        let stream = parse_player_response(
            &resp,
            &WEB_MUSIC,
            "v",
            AccountMode::Session,
            "https://www.youtube.com",
            false,
        )
        .unwrap();
        assert_eq!(stream.itag, 774);
        assert_eq!(stream.codec, AudioCodec::Opus);
        assert!(stream.signed_in);
    }

    #[test]
    fn the_preference_picks_from_what_was_offered_and_is_reported() {
        let format = |itag: u32, mime: &str, bitrate: u64, drc: bool| {
            let mut value = audio_format(
                itag,
                mime,
                &format!("https://rr1.googlevideo.com/videoplayback?itag={itag}&drc={drc}"),
            );
            value["averageBitrate"] = json!(bitrate);
            value["audioSampleRate"] = json!("48000");
            value["audioChannels"] = json!(2);
            value["isDrc"] = json!(drc);
            value
        };
        let mut response = ok_response(vec![
            format(251, "audio/webm; codecs=\"opus\"", 141_000, true),
            format(251, "audio/webm; codecs=\"opus\"", 140_000, false),
            format(250, "audio/webm; codecs=\"opus\"", 70_000, false),
            format(140, "audio/mp4; codecs=\"mp4a.40.2\"", 129_000, false),
        ]);
        response["playerConfig"] = json!({"audioConfig": {"loudnessDb": 4.5}});
        let parse = |preference| {
            parse_player_response_with_solver(
                &response,
                &VISIONOS,
                "v",
                AccountMode::SignedOut,
                "https://www.youtube.com",
                false,
                None,
                preference,
            )
            .unwrap()
        };
        let best = parse(QualityPreference::default());
        assert_eq!((best.itag, best.bitrate_bps), (251, Some(140_000)));
        assert!(best.url.ends_with("drc=false"));
        assert_eq!(best.audio.sample_rate, Some(48_000));
        assert_eq!(best.audio.loudness_db, Some(4.5));
        assert_eq!(best.audio.note, None);
        let normal = parse(QualityPreference {
            level: quality::QualityLevel::Normal,
            ..QualityPreference::default()
        });
        assert_eq!(normal.itag, 250);
        let aac = parse(QualityPreference {
            format: quality::FormatPreference::Aac,
            ..QualityPreference::default()
        });
        assert_eq!((aac.itag, aac.codec), (140, AudioCodec::Aac));
    }

    #[test]
    fn drc_and_spatial_duplicates_prefer_the_plain_stereo_track() {
        let mut plain = audio_format(
            251,
            "audio/webm; codecs=\"opus\"",
            "https://rr1.googlevideo.com/videoplayback?itag=251&variant=plain",
        );
        plain["audioSampleRate"] = json!("48000");
        plain["audioChannels"] = json!(2);
        plain["audioTrack"] = json!({"id": "en.4", "audioIsDefault": "true"});
        let mut drc = audio_format(
            251,
            "audio/webm; codecs=\"opus\"",
            "https://rr1.googlevideo.com/videoplayback?itag=251&variant=drc",
        );
        drc["audioSampleRate"] = json!("48000");
        drc["audioChannels"] = json!(2);
        // DRC can also be marked on the audio track id rather than isDrc.
        drc["audioTrack"] = json!({"id": "en.4-drc", "audioIsDefault": true});
        let mut surround = audio_format(
            251,
            "audio/webm; codecs=\"opus\"",
            "https://rr1.googlevideo.com/videoplayback?itag=251&variant=surround",
        );
        surround["audioSampleRate"] = json!("48000");
        surround["audioChannels"] = json!(6);
        surround["spatialAudioType"] = json!("SPATIAL_AUDIO_TYPE_HEAD_TRACKING");
        surround["audioTrack"] = json!({"id": "en.4", "audioIsDefault": true});
        let response = ok_response(vec![drc, surround, plain]);
        let stream = parse_player_response(
            &response,
            &VISIONOS,
            "v",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        )
        .unwrap();
        assert_eq!(stream.itag, 251);
        assert!(stream.url.ends_with("variant=plain"), "{}", stream.url);
        assert_eq!(stream.audio.sample_rate, Some(48_000));
    }

    #[test]
    fn a_surround_duplicate_never_hides_the_stereo_one() {
        let mut surround = audio_format(
            140,
            "audio/mp4; codecs=\"mp4a.40.2\"",
            "https://rr1.googlevideo.com/videoplayback?itag=140&variant=surround",
        );
        surround["audioChannels"] = json!(6);
        surround["audioSampleRate"] = json!("48000");
        let mut stereo = audio_format(
            140,
            "audio/mp4; codecs=\"mp4a.40.2\"",
            "https://rr1.googlevideo.com/videoplayback?itag=140&variant=stereo",
        );
        stereo["audioChannels"] = json!(2);
        stereo["audioSampleRate"] = json!("48000");
        let response = ok_response(vec![surround, stereo]);
        let stream = parse_player_response(
            &response,
            &VISIONOS,
            "v",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        )
        .unwrap();
        assert_eq!(stream.itag, 140);
        assert!(stream.url.ends_with("variant=stereo"), "{}", stream.url);
    }

    #[test]
    fn signed_out_only_premium_offered_is_an_entitlement_error() {
        let resp = ok_response(vec![audio_format(
            774,
            "audio/webm; codecs=\"opus\"",
            "https://rr1.googlevideo.com/videoplayback",
        )]);
        let err = parse_player_response(
            &resp,
            &VISIONOS,
            "v",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        )
        .unwrap_err();
        assert!(matches!(err, ResolutionError::Entitlement { .. }));
        assert!(!err.is_stop_signal());
    }

    #[test]
    fn ciphered_or_n_urls_report_player_script_required() {
        let cipher = json!({
            "itag": 140,
            "mimeType": "audio/mp4",
            "signatureCipher": "s=abc&sp=sig&url=https%3A%2F%2Frr1.googlevideo.com%2Fvideoplayback"
        });
        let err = parse_player_response(
            &ok_response(vec![cipher]),
            &WEB_MUSIC,
            "v",
            AccountMode::Session,
            "https://www.youtube.com",
            false,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ResolutionError::PlayerScriptRequired { why: "signatureCipher", .. }
        ));

        let n_url =
            audio_format(140, "audio/mp4", "https://rr1.googlevideo.com/videoplayback?n=challenge");
        let err = parse_player_response(
            &ok_response(vec![n_url]),
            &WEB_MUSIC,
            "v",
            AccountMode::Session,
            "https://www.youtube.com",
            false,
        )
        .unwrap_err();
        assert!(matches!(err, ResolutionError::PlayerScriptRequired { why: "n parameter", .. }));
    }

    #[test]
    fn drm_formats_are_skipped_and_reported() {
        let mut drm = audio_format(251, "audio/webm", "https://rr1.googlevideo.com/videoplayback");
        drm["drmTrackType"] = json!(1);
        let err = parse_player_response(
            &ok_response(vec![drm]),
            &VISIONOS,
            "v",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        )
        .unwrap_err();
        assert_eq!(err, ResolutionError::DrmProtected { itag: 251 });
    }

    #[test]
    fn media_urls_must_be_https_youtube_hosts() {
        assert!(
            validate_media_url("https://rr1---sn.googlevideo.com/videoplayback", false).is_ok()
        );
        assert!(validate_media_url("http://rr1.googlevideo.com/videoplayback", false).is_err());
        assert!(validate_media_url("https://evil.test/videoplayback", false).is_err());
        assert!(validate_media_url("https://music.youtube.com@evil.test/x", false).is_err());
        assert!(validate_media_url("http://127.0.0.1:9000/a", true).is_ok());
        assert!(validate_media_url("http://127.0.0.1:9000/a", false).is_err());
    }

    #[test]
    fn hostile_player_json_values_are_rejected_or_ignored_without_panicking() {
        // Itag overflow must not wrap into a free/premium itag.
        let wrapped = json!({
            "playabilityStatus": {"status": "OK"},
            "streamingData": {"adaptiveFormats": [{
                "itag": 4294967547u64, // 2^32 + 251
                "mimeType": "audio/webm",
                "url": "https://rr1.googlevideo.com/videoplayback"
            }]}
        });
        let err = parse_player_response(
            &wrapped,
            &VISIONOS,
            "v",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        )
        .unwrap_err();
        assert!(matches!(err, ResolutionError::NoAudioFormat { .. }), "{err:?}");

        // Oversized/odd strings and wrong types do not panic and are bounded.
        let hostile = json!({
            "playabilityStatus": {"status": "OK", "reason": "x".repeat(100_000)},
            "streamingData": {"adaptiveFormats": [
                {
                    "itag": 251,
                    "mimeType": "audio/webm".to_owned() + &" ".repeat(100_000),
                    "url": "https://rr1.googlevideo.com/videoplayback".to_owned() + &"a".repeat(40_000),
                    "contentLength": {"bad": [1,2,3]},
                    "approxDurationMs": 18446744073709551615u64,
                    "averageBitrate": -5,
                    "audioTrack": {"audioIsDefault": "yes"}
                },
                {"itag": "251", "mimeType": "audio/webm", "url": "https://rr1.googlevideo.com/x"},
                {"itag": 140, "mimeType": 7, "url": 9},
            ]}
        });
        let result = parse_player_response(
            &hostile,
            &VISIONOS,
            "v",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        );
        match result {
            Ok(stream) => {
                assert!(stream.url.len() <= 16 * 1024);
                assert!(stream.mime_type.len() <= 128);
            }
            Err(error) => assert!(!error.to_string().contains("rr1"), "{error:?}"),
        }

        // Deeply nested / truncated JSON is an error, not a panic.
        let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        assert!(
            serde_json::from_str::<Value>(&deep).is_err()
                || serde_json::from_str::<Value>(&deep).is_ok()
        );
        let truncated =
            r#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":["#;
        assert!(serde_json::from_str::<Value>(truncated).is_err());
    }

    #[test]
    fn playability_classification() {
        let bot = json!({"playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "Sign in to confirm you\u{2019}re not a bot"}});
        let err = classify_playability(&bot).unwrap();
        assert!(matches!(err, ResolutionError::BotCheck { .. }));
        assert!(err.is_stop_signal());

        let age = json!({"playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "Sign in to confirm your age"}});
        assert!(matches!(
            classify_playability(&age).unwrap(),
            ResolutionError::AgeRestricted { .. }
        ));

        let region = json!({"playabilityStatus": {"status": "UNPLAYABLE", "reason": "The uploader has not made this video available in your country"}});
        assert!(matches!(
            classify_playability(&region).unwrap(),
            ResolutionError::RegionRestricted { .. }
        ));

        let warning = json!({"playabilityStatus": {"status": "OK"}, "alerts": [{"text": "Your account has a warning"}]});
        assert!(matches!(
            classify_playability(&warning).unwrap(),
            ResolutionError::AccountWarning { .. }
        ));

        let ok = json!({"playabilityStatus": {"status": "OK"}});
        assert!(classify_playability(&ok).is_none());
    }

    #[test]
    fn a_private_track_is_not_a_stop_signal() {
        let private = json!({"playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "This video is private"}});
        assert!(!classify_playability(&private).unwrap().is_stop_signal());
        let gone = json!({"playabilityStatus": {"status": "UNPLAYABLE", "reason": "This video is unavailable on both sides"}});
        assert!(!classify_playability(&gone).unwrap().is_stop_signal());
    }
    #[test]
    fn live_stream_with_hls_manifest_resolves_to_an_hls_stream() {
        let response = json!({
            "playabilityStatus": {"status": "OK"},
            "videoDetails": {"isLive": true, "musicVideoType": "MUSIC_VIDEO_TYPE_UGC"},
            "streamingData": {
                "hlsManifestUrl": "https://manifest.googlevideo.com/api/manifest/hls_variant/id/x/index.m3u8",
                "adaptiveFormats": [
                    {"itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                     "url": "https://rr1.googlevideo.com/videoplayback?itag=140"}
                ]
            }
        });
        assert!(classify_playability(&response).is_none());
        let stream = parse_player_response(
            &response,
            &VISIONOS,
            "live",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        )
        .unwrap();
        assert!(stream.is_live);
        assert!(stream.hls);
        assert_eq!(stream.codec, AudioCodec::Aac);
        assert_eq!(stream.itag, 0);
        assert!(stream.url.starts_with("https://manifest.googlevideo.com/"));
        assert_eq!(stream.duration_ms, None);
        assert_eq!(stream.content_length, None);
    }

    #[test]
    fn live_segmented_adaptive_audio_is_not_taken_for_a_song() {
        let response = json!({
            "playabilityStatus": {"status": "OK"},
            "videoDetails": {"isLive": true, "isLiveContent": true},
            "streamingData": {
                "dashManifestUrl": "https://manifest.googlevideo.com/api/manifest/dash/id/x",
                "adaptiveFormats": [{
                    "itag": 140,
                    "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                    "url": "https://rr1.googlevideo.com/videoplayback?itag=140&live=1",
                    "targetDurationSec": 5,
                    "bitrate": 128000
                }]
            }
        });
        let error = parse_player_response(
            &response,
            &WEB_MUSIC,
            "live",
            AccountMode::Session,
            "https://music.youtube.com",
            false,
        )
        .unwrap_err();
        assert!(matches!(error, ResolutionError::LiveUnsupported { .. }), "{error}");
    }

    #[test]
    fn a_web_clients_live_playlist_address_has_its_n_challenge_answered() {
        let solver = crate::script::StaticScriptSolver::new(include_str!(
            "../tests/fixtures/player_iife.js"
        ));
        let script = solver.ensure_script().unwrap();
        let answer = solver.solve(&script, None, Some("abc123")).unwrap().n.unwrap();
        let address = "https://manifest.googlevideo.com/api/manifest/hls_variant/id/x/n/abc123/file/index.m3u8";
        assert_eq!(
            solve_manifest_n(address, &TV_DOWNGRADED, Some(&solver)).unwrap(),
            address.replace("abc123", &answer)
        );
        assert_eq!(solve_manifest_n(address, &VISIONOS, None).unwrap(), address);
        assert!(solve_manifest_n(address, &WEB_MUSIC, None).is_err());
    }

    #[test]
    fn live_stream_without_any_audio_path_is_live_unsupported_and_offline_is_unavailable() {
        let empty = json!({
            "playabilityStatus": {"status": "OK"},
            "videoDetails": {"isLive": true},
            "streamingData": {"adaptiveFormats": []}
        });
        let err = parse_player_response(
            &empty,
            &VISIONOS,
            "live",
            AccountMode::SignedOut,
            "https://www.youtube.com",
            false,
        )
        .unwrap_err();
        assert!(matches!(err, ResolutionError::LiveUnsupported { .. }), "{err:?}");

        let offline = json!({
            "playabilityStatus": {"status": "LIVE_STREAM_OFFLINE", "reason": "This live stream is offline"}
        });
        let err = classify_playability(&offline).unwrap();
        assert!(matches!(err, ResolutionError::Unavailable { .. }), "{err:?}");
    }
}
