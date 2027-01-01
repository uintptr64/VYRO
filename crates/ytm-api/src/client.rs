//! The real YouTube Music InnerTube client.
//!
//! `InnerTubeClient` implements every [`crate::MusicApi`] method by speaking
//! YouTube Music's `WEB_REMIX` InnerTube API over one pooled, compressed HTTPS
//! agent. It never fetches or decodes media streams: playback belongs to the
//! official player in the player host.
//!
//! # What is verified and what is not
//!
//! * Signed-out reads (home, search, artist, album, playlist, queue and the
//!   lyrics link) were exercised against the live service by the ignored live
//!   test and recorded into scrubbed fixtures.
//! * Signed-in reads (account, library, history) and **every write** (like,
//!   add to playlist, create/edit/delete playlist, library add/remove) are
//!   implemented against the documented request shapes and synthetic fixtures
//!   only. They have **not** been run against a real signed-in account; only a
//!   real account can verify them. Playlist deletion in particular has not been
//!   confirmed against the real service.
//!
//! # Session handling
//!
//! The cookie jar lives only in memory in [`crate::Session`]. For every request
//! the client derives `Authorization: SAPISIDHASH …` from the session's
//! `SAPISID`-family cookies and a fresh Unix timestamp, and sends cookies only
//! when the exact request URL is HTTPS on the YouTube host allowlist (or the
//! exact configured loopback test origin). Rotated `Set-Cookie` values are
//! merged into a new `Session` and offered through a [`SessionCallback`] so the
//! app can keep one current session; a rejected session is cleared and offered
//! as [`SessionUpdate::Expired`]. No cookie, token or header value is logged or
//! included in an error.

use std::fmt;
use std::sync::{Arc, RwLock};

use serde_json::{Value, json};

use crate::api::{
    ApiFuture, ConfirmDelete, CreatePlaylistRequest, DeletePlaylistRequest, LibraryTarget,
    LikeTarget, MusicApi, PlaylistEdit, PlaylistPrivacy, PlaylistSummary, RenewStatus, Renewal,
};
use crate::cancel::Cancellation;
use crate::error::ApiError;
use crate::history::{PlayReport, PlayStop};
use crate::model::{
    AccountProfile, AccountState, AlbumPage, ArtistPage, Artwork, CoverFallback, ExplorePage,
    HistoryPage, HomePage, LibraryPage, LibrarySection, LikeState, LyricsLink, MediaItem,
    PageToken, PlaylistPage, QueuePage, SearchFilter, SearchPage, Shelf, Track,
};
use crate::session::Session;

pub(crate) mod auth;
mod config;
mod engine;
mod parse;

pub use config::{
    ClientConfig, DEFAULT_BASE_URL, DEFAULT_USER_AGENT, SessionCallback, SessionUpdate,
};
/// Parses a captured Explore browse response JSON for offline fixtures/previews.
pub fn explore_from_json(json: &str, browse_id: &str) -> Result<ExplorePage, ApiError> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|error| ApiError::Parse(error.to_string()))?;
    Ok(parse::parse_explore(&value, browse_id).value)
}

/// Parses a raw `browse` home response body into a [`HomePage`] without doing
/// any network I/O. Used by the no-display CPU microbenchmark and diagnostics.
#[doc(hidden)]
pub fn parse_home_response_for_bench(bytes: &[u8]) -> Result<HomePage, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    Ok(parse::parse_home(&value).value)
}

use engine::{
    ClientShared, HttpMethod, HttpRequest, RawResponse, json_logged_in, looks_like_bot_check,
    parse_json_response,
};
use parse::BootstrapConfig;

/// Google's cookie renewal, on its own host (the fake's origin in tests).
const ROTATE_URL: &str = "https://accounts.youtube.com/RotateCookies";

struct CheckedShell {
    cookies: Vec<String>,
    auth_user: u32,
    page_id: Option<String>,
    bootstrap: BootstrapConfig,
}

impl CheckedShell {
    fn belongs_to(&self, session: &Session) -> bool {
        self.cookies.iter().any(|cookies| cookies == session.cookie_header())
            && self.auth_user == session.auth_user()
            && self.page_id.as_deref() == session.page_id()
    }
}

/// The real InnerTube-backed [`MusicApi`] implementation.
pub struct InnerTubeClient {
    shared: Arc<ClientShared>,
    bootstrap: RwLock<Option<BootstrapConfig>>,
    /// Cookie header before and after the last account check's reply.
    checked: std::sync::Mutex<Option<(String, String)>>,
    /// The shell page the last passed check read, kept for installing that
    /// same sign-in so that it is not downloaded a second time.
    checked_shell: std::sync::Mutex<Option<CheckedShell>>,
}

impl fmt::Debug for InnerTubeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InnerTubeClient")
            .field("session", &self.shared.session())
            .field("config", &self.shared.config)
            .field("skipped_renderers", &self.shared.skipped_renderers())
            .finish()
    }
}

impl InnerTubeClient {
    /// Creates the client with an optional in-memory session and default config.
    ///
    /// Cheap: no TLS roots, worker threads or network bootstrap happen until the
    /// first request, so this can be constructed without delaying the first frame.
    pub fn new(session: Option<Session>) -> Self {
        Self::with_config(ClientConfig::default(), session, None)
    }

    /// Creates the client with explicit configuration and a session callback.
    pub fn with_config(
        config: ClientConfig,
        session: Option<Session>,
        on_session: Option<SessionCallback>,
    ) -> Self {
        Self {
            checked: Default::default(),
            checked_shell: Default::default(),
            shared: ClientShared::new(config, session, on_session),
            bootstrap: RwLock::new(None),
        }
    }

    /// The session this client currently holds, if any (a clone; secret values
    /// are still never formatted).
    pub fn session(&self) -> Option<Session> {
        self.shared.session()
    }

    /// Whether a non-empty session is attached.
    pub fn has_session(&self) -> bool {
        self.shared.has_session()
    }

    /// Replaces or clears the in-memory session (for example from the webview jar).
    ///
    /// Also drops the cached shell bootstrap so the account's `visitorData` and
    /// other shell values from the previous session are not sent on requests
    /// made for the new (or signed-out) state. The one exception is the
    /// sign-in the last check just passed: it keeps the shell that check read.
    pub fn set_session(&self, session: Option<Session>) {
        let checked =
            self.checked_shell.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        let shell = session.as_ref().zip(checked).and_then(|(session, checked)| {
            checked.belongs_to(session).then_some(checked.bootstrap)
        });
        self.shared.set_session(session);
        *self.bootstrap.write().unwrap_or_else(|p| p.into_inner()) = shell;
    }

    /// Clears the in-memory session (sign-out).
    pub fn clear_session(&self) {
        self.set_session(None);
    }

    /// The configuration this client was built with.
    pub fn config(&self) -> &ClientConfig {
        &self.shared.config
    }

    /// Total unknown structural renderers skipped while parsing responses.
    pub fn skipped_renderer_count(&self) -> u64 {
        self.shared.skipped_renderers()
    }

    /// Calls `listener` whenever any request is answered with a bot check,
    /// account warning or block, so that the app can stop everything. The
    /// first listener stays. It runs on a worker thread and must not block.
    pub fn on_stop(&self, listener: StopListener) {
        let _ = self.shared.stop_listener.set(listener);
    }

    /// The app's stop: nothing is sent (reads, writes, history, setup page,
    /// retries) until [`Self::resume_requests`]. Time and sign-in do not lift it.
    pub fn stop_requests(&self) {
        self.shared.halt_flag().store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Lifts [`Self::stop_requests`], only for the user's deliberate reset.
    pub fn resume_requests(&self) {
        self.shared.halt_flag().store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Forgets the back-off after such an answer (the user's reset).
    pub fn clear_cooldown(&self) {
        self.shared.clear_cooldown();
    }

    async fn bootstrap_config(&self, cancel: &Cancellation) -> Result<BootstrapConfig, ApiError> {
        if let Some(bootstrap) = self.bootstrap.read().unwrap_or_else(|p| p.into_inner()).clone() {
            return Ok(bootstrap);
        }
        cancel.check()?;
        let request = HttpRequest {
            method: HttpMethod::Get,
            url: self.shared.config.endpoint("/"),
            body: None,
            idempotent: !cancel.is_single_attempt(),
            write: false,
            attach_session: true,
            treat_status_as_error: true,
            raw_status: false,
            allow_youtube_subdomains: false,
            extra_headers: vec![
                ("Accept".to_owned(), "text/html,application/xhtml+xml".to_owned()),
                ("Accept-Language".to_owned(), "en-US,en;q=0.9".to_owned()),
            ],
        };
        let raw = self.shared.execute(request, cancel.clone()).await?;
        cancel.check()?;
        let html = String::from_utf8_lossy(&raw.body);
        let bootstrap = parse::parse_bootstrap_html(&html)?;
        *self.bootstrap.write().unwrap_or_else(|p| p.into_inner()) = Some(bootstrap.clone());
        Ok(bootstrap)
    }

    fn context(&self, bootstrap: &BootstrapConfig, visitor: Option<&str>) -> Value {
        let mut client = json!({
            "clientName": "WEB_REMIX",
            "clientVersion": bootstrap.client_version,
            "hl": "en",
            "gl": "US",
        });
        if let Some(visitor) = visitor.filter(|visitor| !visitor.is_empty()) {
            client["visitorData"] = json!(visitor);
        }
        json!({ "client": client })
    }

    fn api_headers(
        &self,
        bootstrap: &BootstrapConfig,
        visitor: Option<&str>,
    ) -> Vec<(String, String)> {
        let origin = self.shared.config.origin().to_owned();
        let mut headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
            ("X-YouTube-Client-Name".to_owned(), "67".to_owned()),
            ("X-YouTube-Client-Version".to_owned(), bootstrap.client_version.clone()),
            ("Origin".to_owned(), origin.clone()),
            ("X-Origin".to_owned(), origin.clone()),
            ("Referer".to_owned(), format!("{origin}/")),
        ];
        if let Some(visitor) = visitor.filter(|visitor| !visitor.is_empty()) {
            headers.push(("X-Goog-Visitor-Id".to_owned(), visitor.to_owned()));
        }
        headers
    }

    async fn send_post(
        &self,
        endpoint: &str,
        body: Value,
        idempotent: bool,
        require_session: bool,
        cancel: &Cancellation,
    ) -> Result<RawResponse, ApiError> {
        self.send_post_request(endpoint, body, idempotent, require_session, false, false, cancel)
            .await
    }

    /// One renewal request with `session`'s cookies, on a probe client so the
    /// installed session is neither read nor changed.
    async fn rotate_cookies(&self, session: &Session, cancel: &Cancellation) -> Renewal {
        if !session.is_signed_in() {
            return Renewal::failed(RenewStatus::Refused);
        }
        let probe =
            InnerTubeClient::with_config(self.shared.config.clone(), Some(session.clone()), None);
        let _ = probe.shared.halted.set(Arc::clone(self.shared.halt_flag()));
        probe.shared.share_connections(&self.shared);
        let url = if self.shared.config.allow_insecure_loopback_tests {
            format!("{}/RotateCookies", self.shared.config.base_url)
        } else {
            ROTATE_URL.to_owned()
        };
        let origin = url.strip_suffix("/RotateCookies").unwrap_or(&url).to_owned();
        let request = HttpRequest {
            method: HttpMethod::Post,
            url,
            body: Some(br#"[000,"-0000000000000000000"]"#.to_vec()),
            idempotent: false,
            write: false,
            attach_session: true,
            treat_status_as_error: false,
            raw_status: true,
            allow_youtube_subdomains: true,
            extra_headers: vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Origin".to_owned(), origin),
            ],
        };
        let raw = match probe.shared.execute(request, cancel.clone()).await {
            Ok(raw) if raw.used_session => raw,
            _ => return Renewal::failed(RenewStatus::Unreachable),
        };
        let status = match raw.status {
            200 => RenewStatus::Renewed,
            401 | 403 => RenewStatus::Refused,
            429 => RenewStatus::RateLimited,
            _ => RenewStatus::Unreachable,
        };
        if status != RenewStatus::Renewed {
            return Renewal::failed(status);
        }
        let host = "accounts.youtube.com";
        let cookies = auth::merge_set_cookies(
            session.cookie_header(),
            &raw.headers_named("set-cookie"),
            host,
        );
        let mut renewed = session.clone();
        if let Some(cookies) = cookies {
            renewed = session.with_cookie_header(cookies);
        }
        Renewal { status, session: Some(renewed), next: rotation_interval(&raw.body) }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_post_request(
        &self,
        endpoint: &str,
        mut body: Value,
        idempotent: bool,
        require_session: bool,
        raw_status: bool,
        allow_youtube_subdomains: bool,
        cancel: &Cancellation,
    ) -> Result<RawResponse, ApiError> {
        cancel.check()?;
        if require_session && !self.shared.has_session() {
            return Err(ApiError::NotSignedIn);
        }
        let bootstrap = self.bootstrap_config(cancel).await?;
        let session = self.shared.session();
        let visitor = session
            .as_ref()
            .and_then(|session| session.visitor_data().map(str::to_owned))
            .or_else(|| {
                if bootstrap.visitor_data.is_empty() {
                    None
                } else {
                    Some(bootstrap.visitor_data.clone())
                }
            });
        let Some(object) = body.as_object_mut() else {
            return Err(ApiError::InvalidArgument("request body must be a JSON object".to_owned()));
        };
        object.insert("context".to_owned(), self.context(&bootstrap, visitor.as_deref()));
        let url = self.shared.config.endpoint(&format!(
            "/youtubei/v1/{endpoint}?key={}&prettyPrint=false",
            bootstrap.api_key
        ));
        let payload = serde_json::to_vec(&body)
            .map_err(|error| ApiError::Parse(format!("could not encode request: {error}")))?;
        let request = HttpRequest {
            method: HttpMethod::Post,
            url,
            body: Some(payload),
            idempotent: idempotent && !cancel.is_single_attempt(),
            write: require_session && !idempotent,
            attach_session: true,
            treat_status_as_error: true,
            raw_status,
            allow_youtube_subdomains,
            extra_headers: self.api_headers(&bootstrap, visitor.as_deref()),
        };
        let raw = self.shared.execute(request, cancel.clone()).await?;
        cancel.check()?;
        Ok(raw)
    }

    async fn post_json(
        &self,
        endpoint: &str,
        body: Value,
        idempotent: bool,
        require_session: bool,
        cancel: &Cancellation,
    ) -> Result<(Value, RawResponse), ApiError> {
        let raw = self.send_post(endpoint, body, idempotent, require_session, cancel).await?;
        let value = parse_json_response(&raw)?;
        if raw.used_session && json_logged_in(&value) == Some(false) {
            return Err(self.expire_from_response(&raw));
        }
        Ok((value, raw))
    }

    async fn post_write(
        &self,
        endpoint: &str,
        body: Value,
        cancel: &Cancellation,
    ) -> Result<Value, ApiError> {
        let raw = self.send_post(endpoint, body, false, true, cancel).await?;
        if raw.body.is_empty() {
            return Ok(Value::Null);
        }
        let value = parse_json_response(&raw)?;
        if raw.used_session && json_logged_in(&value) == Some(false) {
            return Err(self.expire_from_response(&raw));
        }
        Ok(value)
    }

    fn expire_from_response(&self, raw: &RawResponse) -> ApiError {
        if self.shared.expire_session_if(raw.session_epoch) {
            ApiError::SessionExpired
        } else {
            ApiError::Cancelled
        }
    }

    fn record_parse<T>(&self, outcome: parse::ParseOutcome<T>) -> T {
        self.shared.record_skipped_renderers(outcome.stats.total());
        outcome.value
    }

    fn validate_id<'a>(value: &'a str, what: &str) -> Result<&'a str, ApiError> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(ApiError::InvalidArgument(format!("{what} is empty")));
        }
        Ok(trimmed)
    }

    async fn fetch_explore(
        &self,
        browse_id: &str,
        params: Option<&str>,
        cancel: &Cancellation,
    ) -> Result<ExplorePage, ApiError> {
        cancel.check()?;
        let mut body = json!({ "browseId": browse_id });
        if let Some(params) = params.map(str::trim).filter(|value| !value.is_empty()) {
            body["params"] = json!(params);
        }
        let (value, _) = self.post_json("browse", body, true, false, cancel).await?;
        let outcome = parse::parse_explore(&value, browse_id);
        Ok(self.record_parse(outcome))
    }

    async fn resolve_album_playlist_id(
        &self,
        album_id: &str,
        cancel: &Cancellation,
    ) -> Result<String, ApiError> {
        let album_id = Self::validate_id(album_id, "album id")?;
        if !album_id.starts_with("MPRE") {
            return Ok(album_id.to_owned());
        }
        let (value, _) =
            self.post_json("browse", json!({ "browseId": album_id }), true, true, cancel).await?;
        Ok(parse::album_playlist_id(&value).unwrap_or_else(|| album_id.to_owned()))
    }

    async fn browse_playlist(
        &self,
        id: &str,
        cancel: &Cancellation,
    ) -> Result<PlaylistPage, ApiError> {
        let (value, _) = self
            .post_json("browse", json!({ "browseId": format!("VL{id}") }), true, false, cancel)
            .await?;
        let playlist = self.record_parse(parse::parse_playlist(&value, id));
        if playlist.tracks.is_empty() && playlist.title.is_empty() {
            log_unreadable(id, &value, "playlist: no header title and no rows");
            return Err(ApiError::Parse("this playlist or mix has no page to show".to_owned()));
        }
        Ok(playlist)
    }

    async fn browse_podcast(
        &self,
        id: &str,
        cancel: &Cancellation,
    ) -> Result<PlaylistPage, ApiError> {
        let (value, _) =
            self.post_json("browse", json!({ "browseId": id }), true, false, cancel).await?;
        let show = self.record_parse(parse::parse_podcast(&value, id));
        if show.title.is_empty() && show.tracks.is_empty() {
            log_unreadable(id, &value, "podcast: no header title and no episodes");
            return Err(ApiError::Parse("this podcast has no page to show".to_owned()));
        }
        Ok(show)
    }

    async fn mix_page(&self, id: &str, cancel: &Cancellation) -> Result<PlaylistPage, ApiError> {
        let queue = self.queue(None, Some(id), None, cancel).await?;
        let mut tracks: Vec<Track> = queue.current.into_iter().collect();
        for entry in queue.up_next {
            if !tracks.iter().any(|track| track.video_id == entry.track.video_id) {
                tracks.push(entry.track);
            }
        }
        if tracks.is_empty() {
            return Err(ApiError::Parse("this mix has nothing to show".to_owned()));
        }
        Ok(PlaylistPage {
            id: id.to_owned(),
            title: "Mix".to_owned(),
            description: None,
            author: None,
            artwork: Some(Artwork::fallback(CoverFallback::new(id, "Mix"))),
            track_count: tracks.len() as u32,
            duration_secs: tracks.iter().filter_map(|track| track.duration_secs).sum(),
            like: LikeState::Unknown,
            in_library: false,
            editable: false,
            tracks,
            continuation: None,
            podcast: None,
            play_count: None,
            recommendations: Vec::new(),
        })
    }

    async fn next_panel(&self, video_id: &str, cancel: &Cancellation) -> Result<Value, ApiError> {
        let (value, _) = self
            .post_json(
                "next",
                json!({
                    "videoId": video_id,
                    "isAudioOnly": true,
                    "enablePersistentPlaylistPanel": true,
                    "watchEndpointMusicSupportedConfigs": {
                        "watchEndpointMusicConfig": {
                            "hasPersistentPlaylistPanel": true,
                            "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"
                        }
                    }
                }),
                true,
                false,
                cancel,
            )
            .await?;
        Ok(value)
    }
}

fn search_filter_params(filter: SearchFilter) -> Option<&'static str> {
    match filter {
        SearchFilter::All => None,
        SearchFilter::Songs => Some("EgWKAQIIAWoMEA4QChADEAQQCRAF"),
        SearchFilter::Videos => Some("EgWKAQIQAWoMEA4QChADEAQQCRAF"),
        SearchFilter::Albums => Some("EgWKAQIYAWoMEA4QChADEAQQCRAF"),
        SearchFilter::Artists => Some("EgWKAQIgAWoMEA4QChADEAQQCRAF"),
        SearchFilter::Playlists => Some("Eg-KAQwIABAAGAAgACgBMABqChAEEAMQCRAFEAo%3D"),
        SearchFilter::CommunityPlaylists => Some("EgeKAQQoAEABahIQBBADEAUQDhAJEAoQFRAQEBE%3D"),
        SearchFilter::Podcasts => Some("EgWKAQJQAWoMEA4QChADEAQQCRAF"),
        SearchFilter::Episodes => Some("EgWKAQJIAWoMEA4QChADEAQQCRAF"),
    }
}

fn privacy_status(privacy: PlaylistPrivacy) -> &'static str {
    match privacy {
        PlaylistPrivacy::Private => "PRIVATE",
        PlaylistPrivacy::Unlisted => "UNLISTED",
        PlaylistPrivacy::Public => "PUBLIC",
    }
}

fn ensure_playlist_edit_ok(value: &Value) -> Result<(), ApiError> {
    let status = value.get("status").and_then(Value::as_str);
    if status != Some("STATUS_SUCCEEDED") {
        return Err(ApiError::Server {
            status: 400,
            message: "YouTube Music rejected the playlist edit".to_owned(),
        });
    }
    Ok(())
}

fn fresh_cpn() -> Option<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = [0u8; 16];
    SystemRandom::new().fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|&byte| ALPHABET[(byte & 63) as usize] as char).collect())
}

/// Builds the tracking URL with `ver`, `c` and a fresh `cpn`, preserving the
/// other query parameters from YouTube. Returns `None` when the URL is malformed
/// or its host is outside the HTTPS `youtube.com` allow-list.
fn stats_url(base_url: &str, config: &ClientConfig, cpn: &str) -> Option<String> {
    let base_url = base_url.trim();
    if !auth::report_url_allowed(base_url, config) {
        return None;
    }
    let no_fragment = base_url.split('#').next().unwrap_or(base_url);
    let (before, query) = match no_fragment.split_once('?') {
        Some((before, query)) => (before, Some(query)),
        None => (no_fragment, None),
    };
    let mut parts: Vec<(String, String)> = Vec::new();
    if let Some(query) = query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if matches!(key, "ver" | "c" | "cpn") {
                continue;
            }
            parts.push((key.to_owned(), value.to_owned()));
        }
    }
    parts.push(("ver".to_owned(), "2".to_owned()));
    parts.push(("c".to_owned(), "WEB_REMIX".to_owned()));
    parts.push(("cpn".to_owned(), cpn.to_owned()));
    let query = parts
        .into_iter()
        .map(|(key, value)| if value.is_empty() { key } else { format!("{key}={value}") })
        .collect::<Vec<_>>()
        .join("&");
    Some(format!("{before}?{query}"))
}

fn looks_like_account_warning(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("account")
        && ["warning", "suspended", "terminated", "violat", "verify", "restricted"]
            .iter()
            .any(|needle| lower.contains(needle))
}

fn looks_like_block(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["request blocked", "access blocked", "access is blocked", "too many requests", "rate limit"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn json_stop_signal(value: &Value) -> Option<PlayStop> {
    let mut texts: Vec<&str> = Vec::new();
    if let Some(reason) = value.pointer("/playabilityStatus/reason").and_then(Value::as_str) {
        texts.push(reason);
    }
    for key in ["alerts", "messages"] {
        if let Some(items) = value.get(key).and_then(Value::as_array) {
            for item in items {
                if let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("simpleText").and_then(Value::as_str))
                {
                    texts.push(text);
                }
            }
        }
    }
    for key in ["error", "reason", "message"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            texts.push(text);
        }
    }
    if let Some(text) = value.pointer("/error/message").and_then(Value::as_str) {
        texts.push(text);
    }
    for text in texts {
        if looks_like_account_warning(text) {
            return Some(PlayStop::AccountWarning);
        }
        if looks_like_bot_check(text.as_bytes()) {
            return Some(PlayStop::BotCheck);
        }
        if looks_like_block(text) {
            return Some(PlayStop::Block);
        }
    }
    None
}

fn bytes_stop_signal(body: &[u8]) -> Option<PlayStop> {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        return json_stop_signal(&value);
    }
    let text = String::from_utf8_lossy(body);
    if looks_like_account_warning(&text) {
        return Some(PlayStop::AccountWarning);
    }
    if looks_like_bot_check(body) {
        return Some(PlayStop::BotCheck);
    }
    if looks_like_block(&text) {
        return Some(PlayStop::Block);
    }
    None
}

fn player_asks_sign_in(value: &Value) -> bool {
    let status = value.pointer("/playabilityStatus/status").and_then(Value::as_str).unwrap_or("");
    if status == "LOGIN_REQUIRED" {
        return true;
    }
    let reason = value
        .pointer("/playabilityStatus/reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    status != "OK" && (reason.contains("sign in") || reason.contains("login required"))
}

/// What [`InnerTubeClient::on_stop`] calls.
pub type StopListener = Arc<dyn Fn(PlayStop) + Send + Sync>;

impl MusicApi for InnerTubeClient {
    fn client_version(&self) -> Option<String> {
        let bootstrap = self.bootstrap.read().unwrap_or_else(|p| p.into_inner());
        bootstrap.as_ref().map(|bootstrap| bootstrap.client_version.clone())
    }

    fn needs_setup(&self) -> bool {
        self.bootstrap.read().unwrap_or_else(|p| p.into_inner()).is_none()
    }

    fn take_verified_cookies(&self, candidate: &Session) -> Option<Session> {
        let mut checked = self.checked.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (before, after) = checked.take()?;
        (before == candidate.cookie_header()).then(|| candidate.with_cookie_header(after))
    }

    fn renew_session<'a>(
        &'a self,
        session: &'a Session,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Renewal> {
        Box::pin(self.rotate_cookies(session, cancel))
    }

    fn verify_session<'a>(
        &'a self,
        candidate: &'a Session,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AccountState, ApiError>> {
        Box::pin(async move {
            if !candidate.is_signed_in() {
                return Ok(AccountState::SignedOut);
            }
            // A separate short-lived client keeps the candidate's cookies and
            // headers isolated: verification neither reads nor mutates the
            // installed session, and every request it makes uses the candidate.
            // Drop any attached profile metadata so a missing account response
            // cannot fall back to an unverified in-memory profile.
            let mut probe_session = Session::from_cookie_header(candidate.cookie_header())
                .with_auth_user(candidate.auth_user());
            if let Some(page_id) = candidate.page_id() {
                probe_session = probe_session.with_page_id(page_id);
            }
            if let Some(visitor_data) = candidate.visitor_data() {
                probe_session = probe_session.with_visitor_data(visitor_data);
            }
            let probe =
                InnerTubeClient::with_config(self.shared.config.clone(), Some(probe_session), None);
            let _ = probe.shared.halted.set(Arc::clone(self.shared.halt_flag()));
            probe.shared.share_connections(&self.shared);
            if let Some(listener) = self.shared.stop_listener.get() {
                probe.on_stop(Arc::clone(listener));
            }
            let outcome = probe.account(cancel).await;
            if matches!(outcome, Ok(AccountState::SignedIn(_)))
                && let Some(bootstrap) =
                    probe.bootstrap.read().unwrap_or_else(|p| p.into_inner()).clone()
            {
                let after = probe.shared.session();
                let cookies =
                    [Some(candidate.cookie_header()), after.as_ref().map(Session::cookie_header)]
                        .into_iter()
                        .flatten()
                        .map(str::to_owned)
                        .collect();
                *self.checked_shell.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(CheckedShell {
                        cookies,
                        auth_user: candidate.auth_user(),
                        page_id: candidate.page_id().map(str::to_owned),
                        bootstrap,
                    });
            }
            if let Some(after) = probe.shared.session()
                && after.cookie_header() != candidate.cookie_header()
            {
                *self.checked.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((candidate.cookie_header().to_owned(), after.cookie_header().to_owned()));
            }
            match outcome {
                Err(ApiError::Parse(_)) => {
                    // A signed-in response whose account-menu shape we do not
                    // recognize must not sign the user out. Keep the session for
                    // reads/playback but without a stable identifier, so writes stay
                    // blocked until the shape is understood or the user retries.
                    Ok(AccountState::SignedIn(AccountProfile {
                        name: "Signed-in account".to_owned(),
                        handle: None,
                        channel_id: None,
                        datasync_id: None,
                        avatar: None,
                        is_premium: false,
                        membership_unknown: true,
                    }))
                }
                other => other,
            }
        })
    }

    fn account<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AccountState, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Ok(AccountState::SignedOut);
            }
            let raw =
                match self.send_post("account/account_menu", json!({}), true, true, cancel).await {
                    Ok(raw) => raw,
                    Err(ApiError::SessionExpired) => return Ok(AccountState::Expired),
                    Err(error) => return Err(error),
                };
            let value = parse_json_response(&raw)?;
            parse::log_account_menu_fields(&value);
            if raw.used_session && json_logged_in(&value) == Some(false) {
                return match self.expire_from_response(&raw) {
                    ApiError::SessionExpired => Ok(AccountState::Expired),
                    error => Err(error),
                };
            }
            if let Some(profile) = parse::parse_account(&value) {
                return Ok(AccountState::SignedIn(profile));
            }
            if let Some(profile) =
                self.shared.session().and_then(|session| session.account().cloned())
            {
                return Ok(AccountState::SignedIn(profile));
            }
            if json_logged_in(&value) == Some(true) {
                // Signed in, in a shape this app does not know. The caller
                // that holds the stored account may keep it.
                return Ok(AccountState::SignedIn(AccountProfile::menu_unread(
                    parse::account_datasync_id(&value),
                )));
            }
            Err(ApiError::Parse("account menu did not include a profile".to_owned()))
        })
    }

    fn home<'a>(
        &'a self,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<HomePage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let body = match page {
                Some(token) => json!({ "continuation": token.as_str() }),
                None => json!({ "browseId": "FEmusic_home" }),
            };
            let (value, _) = self.post_json("browse", body, true, false, cancel).await?;
            let outcome = parse::parse_home(&value);
            Ok(self.record_parse(outcome))
        })
    }

    fn explore<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ExplorePage, ApiError>> {
        Box::pin(async move { self.fetch_explore("FEmusic_explore", None, cancel).await })
    }

    fn explore_detail<'a>(
        &'a self,
        browse_id: &'a str,
        params: Option<&'a str>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ExplorePage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let id = Self::validate_id(browse_id, "explore browse id")?;
            if !id.starts_with("FEmusic_") {
                return Err(ApiError::InvalidArgument(
                    "explore browse id must be a public FEmusic_ page".to_owned(),
                ));
            }
            self.fetch_explore(id, params, cancel).await
        })
    }

    fn charts<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Vec<Shelf>, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let (value, _) = self
                .post_json("browse", json!({ "browseId": "FEmusic_charts" }), true, false, cancel)
                .await?;
            let outcome = parse::parse_charts(&value);
            Ok(self.record_parse(outcome))
        })
    }

    fn related<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Vec<MediaItem>, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let video_id = Self::validate_id(video_id, "video id")?;
            let panel = self.next_panel(video_id, cancel).await?;
            let Some(browse_id) = parse::related_tab_id(&panel) else {
                return Ok(Vec::new());
            };
            cancel.check()?;
            let (value, _) = self
                .post_json("browse", json!({ "browseId": browse_id }), true, false, cancel)
                .await?;
            let outcome = parse::parse_related(&value, video_id);
            Ok(self.record_parse(outcome))
        })
    }

    fn search<'a>(
        &'a self,
        query: &'a str,
        filter: SearchFilter,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<SearchPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if query.trim().is_empty() {
                return Err(ApiError::InvalidArgument("search query is empty".to_owned()));
            }
            let body = match page {
                Some(token) => json!({ "continuation": token.as_str() }),
                None => {
                    let mut body = json!({ "query": query });
                    if let Some(params) = search_filter_params(filter) {
                        body["params"] = json!(params);
                    }
                    body
                }
            };
            let (value, _) = self.post_json("search", body, true, false, cancel).await?;
            let outcome = parse::parse_search(&value, query, filter);
            Ok(self.record_parse(outcome))
        })
    }

    fn artist<'a>(
        &'a self,
        artist_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ArtistPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let artist_id = Self::validate_id(artist_id, "artist id")?;
            let (value, _) = self
                .post_json("browse", json!({ "browseId": artist_id }), true, false, cancel)
                .await?;
            let outcome = parse::parse_artist(&value, artist_id);
            Ok(self.record_parse(outcome))
        })
    }

    fn album<'a>(
        &'a self,
        album_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AlbumPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let album_id = Self::validate_id(album_id, "album id")?;
            // Some cards carry the album's playlist id (`OLAK5uy_…`) or another
            // list id instead of an `MPRE…` page: those are browsed as lists.
            let browse_id = album_browse_id(album_id);
            let (value, _) = self
                .post_json("browse", json!({ "browseId": browse_id }), true, false, cancel)
                .await?;
            let outcome = parse::parse_album(&value, album_id);
            let album = self.record_parse(outcome);
            if album.tracks.is_empty() && album.title == album_id {
                return Err(ApiError::Parse("this album page had nothing to show".to_owned()));
            }
            Ok(album)
        })
    }

    fn playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<PlaylistPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let playlist_id = Self::validate_id(playlist_id, "playlist id")?;
            let normalized = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
            match page {
                // A podcast show has a page of its own, not a `VL` list.
                None if normalized.starts_with("MPSP") => {
                    self.browse_podcast(normalized, cancel).await
                }
                Some(token) => {
                    let (value, _) = self
                        .post_json(
                            "browse",
                            json!({ "continuation": token.as_str() }),
                            true,
                            false,
                            cancel,
                        )
                        .await?;
                    let outcome = parse::parse_playlist_continuation(&value, normalized);
                    Ok(self.record_parse(outcome))
                }
                None => {
                    let browsed = self.browse_playlist(normalized, cancel).await;
                    match browsed {
                        // A radio or mix (`RD…`) often has no page of its own:
                        // its songs are the queue it would play.
                        Err(
                            ApiError::Parse(_)
                            | ApiError::NotFound(_)
                            | ApiError::Server { status: 400 | 404, .. },
                        ) if normalized.starts_with("RD") => {
                            self.mix_page(normalized, cancel).await
                        }
                        other => other,
                    }
                }
            }
        })
    }

    fn library<'a>(
        &'a self,
        section: LibrarySection,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<LibraryPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Err(ApiError::NotSignedIn);
            }
            let browse_id = match section {
                LibrarySection::Songs => "FEmusic_liked_videos",
                LibrarySection::Albums => "FEmusic_liked_albums",
                LibrarySection::Artists => "FEmusic_library_corpus_artists",
                LibrarySection::Playlists => "FEmusic_liked_playlists",
                LibrarySection::Uploads => "FEmusic_library_privately_owned_tracks",
                LibrarySection::Podcasts => "FEmusic_library_non_music_audio_list",
            };
            let body = match page {
                Some(token) => json!({ "continuation": token.as_str() }),
                None => json!({ "browseId": browse_id }),
            };
            let (value, _) = self.post_json("browse", body, true, true, cancel).await?;
            let outcome = parse::parse_library(&value, section);
            Ok(self.record_parse(outcome))
        })
    }

    fn history<'a>(
        &'a self,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<HistoryPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Err(ApiError::NotSignedIn);
            }
            let body = match page {
                Some(token) => json!({ "continuation": token.as_str() }),
                None => json!({ "browseId": "FEmusic_history", "params": "oggECgIIAQ%3D%3D" }),
            };
            let (value, _) = self.post_json("browse", body, true, true, cancel).await?;
            let outcome = parse::parse_history(&value);
            Ok(self.record_parse(outcome))
        })
    }

    fn queue<'a>(
        &'a self,
        video_id: Option<&'a str>,
        playlist_id: Option<&'a str>,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<QueuePage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let video_id = video_id.map(str::trim).filter(|id| !id.is_empty());
            let playlist_id = playlist_id.map(str::trim).filter(|id| !id.is_empty());
            if page.is_none() && video_id.is_none() && playlist_id.is_none() {
                return Err(ApiError::InvalidArgument(
                    "queue needs a video id or a playlist id".to_owned(),
                ));
            }
            let queue_body = |playlist_id: Option<&str>| {
                let mut body = json!({
                    "isAudioOnly": true,
                    "enablePersistentPlaylistPanel": true,
                    "watchEndpointMusicSupportedConfigs": {
                        "watchEndpointMusicConfig": {
                            "hasPersistentPlaylistPanel": true,
                            "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"
                        }
                    }
                });
                if let Some(video_id) = video_id {
                    body["videoId"] = json!(video_id);
                }
                if let Some(playlist_id) = playlist_id {
                    // A podcast show's list is its page id without `MPSP`.
                    let list = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
                    body["playlistId"] = json!(list.strip_prefix("MPSP").unwrap_or(list));
                }
                body
            };
            let is_continuation = page.is_some();
            let body = match page {
                Some(token) => json!({ "continuation": token.as_str() }),
                None => queue_body(playlist_id),
            };
            let (value, _) = self.post_json("next", body, true, false, cancel).await?;
            let outcome = parse::parse_queue(&value, video_id);
            // A single video's first `next` response only contains the current
            // track plus an `automixPreviewVideoRenderer` advertising the radio
            // mix (`RDAMVM<videoId>`). YouTube Music loads that mix separately,
            // so follow it with a second `next` request when no up-next entries
            // came back and the caller did not name a playlist.
            if !is_continuation
                && playlist_id.is_none()
                && video_id.is_some()
                && outcome.value.up_next.is_empty()
                && let Some(radio_id) = parse::radio_playlist_id(&value)
            {
                let (radio_value, _) = self
                    .post_json("next", queue_body(Some(&radio_id)), true, false, cancel)
                    .await?;
                let radio_outcome = parse::parse_queue(&radio_value, video_id);
                return Ok(self.record_parse(radio_outcome));
            }
            Ok(self.record_parse(outcome))
        })
    }

    fn lyrics_link<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Option<LyricsLink>, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let video_id = Self::validate_id(video_id, "video id")?;
            let value = self.next_panel(video_id, cancel).await?;
            let outcome = parse::parse_lyrics_link(&value, video_id);
            Ok(self.record_parse(outcome))
        })
    }

    fn report_play<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, PlayReport> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return PlayReport::Failed;
            }
            if !self.shared.has_session() {
                return PlayReport::SignedOut;
            }
            let video_id = match Self::validate_id(video_id, "video id") {
                Ok(video_id) => video_id.to_owned(),
                Err(_) => return PlayReport::Failed,
            };
            let raw = match self
                .send_post_request(
                    "player",
                    json!({ "videoId": video_id }),
                    false,
                    true,
                    true,
                    false,
                    cancel,
                )
                .await
            {
                Ok(raw) => raw,
                Err(ApiError::NotSignedIn | ApiError::SessionExpired) => {
                    return PlayReport::SignedOut;
                }
                Err(ApiError::Server { status: 403, message })
                    if message.to_ascii_lowercase().contains("bot check") =>
                {
                    return PlayReport::Stopped(PlayStop::BotCheck);
                }
                Err(ApiError::Server { status: 403, .. })
                | Err(ApiError::Server { status: 429, .. })
                | Err(ApiError::RateLimited { .. }) => {
                    return PlayReport::Stopped(PlayStop::Block);
                }
                Err(_) => return PlayReport::Failed,
            };
            if raw.status == 401 {
                if raw.used_session && !self.shared.expire_session_if(raw.session_epoch) {
                    return PlayReport::Failed;
                }
                return PlayReport::SignedOut;
            }
            if raw.status == 403 || raw.status == 429 {
                return PlayReport::Stopped(
                    bytes_stop_signal(&raw.body).unwrap_or(PlayStop::Block),
                );
            }
            if !(200..300).contains(&raw.status) {
                return PlayReport::Failed;
            }
            if let Some(stop) = bytes_stop_signal(&raw.body) {
                return PlayReport::Stopped(stop);
            }
            let value: Value = match serde_json::from_slice(&raw.body) {
                Ok(value) => value,
                Err(_) => return PlayReport::Failed,
            };
            if raw.used_session && json_logged_in(&value) == Some(false) {
                let _ = self.shared.expire_session_if(raw.session_epoch);
                return PlayReport::SignedOut;
            }
            if player_asks_sign_in(&value) {
                return PlayReport::SignedOut;
            }
            let Some(base_url) = value
                .pointer("/playbackTracking/videostatsPlaybackUrl/baseUrl")
                .and_then(Value::as_str)
            else {
                return PlayReport::NotOffered;
            };
            let Some(cpn) = fresh_cpn() else {
                return PlayReport::Failed;
            };
            let Some(url) = stats_url(base_url, &self.shared.config, &cpn) else {
                return PlayReport::Failed;
            };
            let origin = self.shared.config.origin().to_owned();
            let mut headers = vec![
                ("Accept".to_owned(), "*/*".to_owned()),
                ("X-YouTube-Client-Name".to_owned(), "67".to_owned()),
                ("Origin".to_owned(), origin.clone()),
                ("X-Origin".to_owned(), origin.clone()),
                ("Referer".to_owned(), format!("{origin}/")),
            ];
            if let Ok(bootstrap) = self.bootstrap_config(cancel).await {
                headers.push((
                    "X-YouTube-Client-Version".to_owned(),
                    bootstrap.client_version.clone(),
                ));
                let visitor = self
                    .shared
                    .session()
                    .and_then(|session| session.visitor_data().map(str::to_owned))
                    .or_else(|| {
                        if bootstrap.visitor_data.is_empty() {
                            None
                        } else {
                            Some(bootstrap.visitor_data.clone())
                        }
                    });
                if let Some(visitor) = visitor.filter(|visitor| !visitor.is_empty()) {
                    headers.push(("X-Goog-Visitor-Id".to_owned(), visitor));
                }
            }
            let request = HttpRequest {
                method: HttpMethod::Get,
                url,
                body: None,
                idempotent: false,
                write: false,
                attach_session: true,
                treat_status_as_error: false,
                raw_status: true,
                allow_youtube_subdomains: true,
                extra_headers: headers,
            };
            let raw = match self.shared.execute(request, cancel.clone()).await {
                Ok(raw) => raw,
                Err(_) => return PlayReport::Failed,
            };
            match raw.status {
                200..=299 => match bytes_stop_signal(&raw.body) {
                    Some(stop) => PlayReport::Stopped(stop),
                    None => PlayReport::Reported,
                },
                401 => {
                    if raw.used_session && !self.shared.expire_session_if(raw.session_epoch) {
                        return PlayReport::Failed;
                    }
                    PlayReport::SignedOut
                }
                403 | 429 => {
                    PlayReport::Stopped(bytes_stop_signal(&raw.body).unwrap_or(PlayStop::Block))
                }
                _ => PlayReport::Failed,
            }
        })
    }

    fn set_like<'a>(
        &'a self,
        target: &'a LikeTarget,
        state: LikeState,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Err(ApiError::NotSignedIn);
            }
            let endpoint = match state {
                LikeState::Unknown => {
                    return Err(ApiError::InvalidArgument("unknown rating".into()));
                }
                LikeState::Liked => "like/like",
                LikeState::Disliked => "like/dislike",
                LikeState::Indifferent => "like/removelike",
            };
            let target_json = match target {
                LikeTarget::Track { video_id } => {
                    let video_id = Self::validate_id(video_id, "video id")?;
                    json!({ "videoId": video_id })
                }
                LikeTarget::Album { browse_id } => {
                    let playlist_id = self.resolve_album_playlist_id(browse_id, cancel).await?;
                    json!({ "playlistId": playlist_id })
                }
                LikeTarget::Playlist { playlist_id } => {
                    let playlist_id = Self::validate_id(playlist_id, "playlist id")?;
                    json!({ "playlistId": playlist_id.strip_prefix("VL").unwrap_or(playlist_id) })
                }
            };
            let _ = self.post_write(endpoint, json!({ "target": target_json }), cancel).await?;
            Ok(())
        })
    }

    fn add_to_playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Err(ApiError::NotSignedIn);
            }
            let playlist_id = Self::validate_id(playlist_id, "playlist id")?;
            let video_id = Self::validate_id(video_id, "video id")?;
            let body = json!({
                "playlistId": playlist_id.strip_prefix("VL").unwrap_or(playlist_id),
                "actions": [{ "action": "ACTION_ADD_VIDEO", "addedVideoId": video_id }]
            });
            let value = self.post_write("browse/edit_playlist", body, cancel).await?;
            ensure_playlist_edit_ok(&value)
        })
    }

    fn create_playlist<'a>(
        &'a self,
        request: CreatePlaylistRequest,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<PlaylistSummary, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Err(ApiError::NotSignedIn);
            }
            let title = request.title.trim().to_owned();
            if title.is_empty() {
                return Err(ApiError::InvalidArgument("playlist title is empty".to_owned()));
            }
            for video_id in &request.video_ids {
                Self::validate_id(video_id, "video id")?;
            }
            let mut body = json!({
                "title": title,
                "description": request.description,
                "privacyStatus": privacy_status(request.privacy),
            });
            if !request.video_ids.is_empty() {
                body["videoIds"] = json!(request.video_ids);
            }
            let value = self.post_write("playlist/create", body, cancel).await?;
            let id = value
                .get("playlistId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    ApiError::Parse("playlist/create returned no playlistId".to_owned())
                })?
                .to_owned();
            Ok(PlaylistSummary {
                id,
                title,
                privacy: request.privacy,
                track_count: request.video_ids.len() as u32,
            })
        })
    }

    fn edit_playlist<'a>(
        &'a self,
        playlist_id: &'a str,
        edit: PlaylistEdit,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Err(ApiError::NotSignedIn);
            }
            let playlist_id = Self::validate_id(playlist_id, "playlist id")?;
            let mut actions = Vec::new();
            match edit {
                PlaylistEdit::AddVideo { video_id, dedupe } => {
                    let video_id = Self::validate_id(&video_id, "video id")?;
                    let mut action =
                        json!({ "action": "ACTION_ADD_VIDEO", "addedVideoId": video_id });
                    if dedupe {
                        action["dedupeOption"] = json!("DEDUPE_OPTION_DROP_DUPLICATE");
                    }
                    actions.push(action);
                }
                PlaylistEdit::RemoveVideo { video_id, set_video_id } => {
                    let video_id = Self::validate_id(&video_id, "video id")?;
                    let set_video_id = set_video_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            ApiError::InvalidArgument("playlist entry set id is missing".to_owned())
                        })?;
                    actions.push(json!({
                        "action": "ACTION_REMOVE_VIDEO",
                        "setVideoId": set_video_id,
                        "removedVideoId": video_id
                    }));
                }
                PlaylistEdit::MoveVideo {
                    video_id,
                    before_video_id,
                    set_video_id,
                    before_set_video_id,
                } => {
                    let video_id = Self::validate_id(&video_id, "video id")?;
                    if before_video_id.as_deref().map(str::trim) == Some(video_id) {
                        return Err(ApiError::InvalidArgument(
                            "cannot move a track before itself".to_owned(),
                        ));
                    }
                    let set_video_id = set_video_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            ApiError::InvalidArgument("playlist entry set id is missing".to_owned())
                        })?;
                    let before_set_video_id =
                        before_set_video_id.as_deref().map(str::trim).filter(|id| !id.is_empty());
                    if before_video_id.is_some() && before_set_video_id.is_none() {
                        return Err(ApiError::InvalidArgument(
                            "before playlist entry set id is missing".to_owned(),
                        ));
                    }
                    if before_set_video_id == Some(set_video_id) {
                        return Err(ApiError::InvalidArgument(
                            "cannot move a track before itself".to_owned(),
                        ));
                    }
                    let mut action = json!({
                        "action": "ACTION_MOVE_VIDEO_BEFORE",
                        "setVideoId": set_video_id
                    });
                    if let Some(before) = before_set_video_id {
                        action["movedSetVideoIdSuccessor"] = json!(before);
                    }
                    actions.push(action);
                }
                PlaylistEdit::UpdateDetails { title, description, privacy } => {
                    if let Some(title) = title {
                        let trimmed = title.trim();
                        if trimmed.is_empty() {
                            return Err(ApiError::InvalidArgument(
                                "playlist title is empty".to_owned(),
                            ));
                        }
                        actions.push(json!({
                            "action": "ACTION_SET_PLAYLIST_NAME",
                            "playlistName": trimmed
                        }));
                    }
                    if let Some(description) = description {
                        actions.push(json!({
                            "action": "ACTION_SET_PLAYLIST_DESCRIPTION",
                            "playlistDescription": description
                        }));
                    }
                    if let Some(privacy) = privacy {
                        actions.push(json!({
                            "action": "ACTION_SET_PLAYLIST_PRIVACY",
                            "playlistPrivacy": privacy_status(privacy)
                        }));
                    }
                }
            }
            if actions.is_empty() {
                return Ok(());
            }
            let body = json!({
                "playlistId": playlist_id.strip_prefix("VL").unwrap_or(playlist_id),
                "actions": actions
            });
            let value = self.post_write("browse/edit_playlist", body, cancel).await?;
            ensure_playlist_edit_ok(&value)
        })
    }

    fn delete_playlist<'a>(
        &'a self,
        request: DeletePlaylistRequest,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Err(ApiError::NotSignedIn);
            }
            let playlist_id = request.playlist_id;
            let _confirmation: ConfirmDelete = request.confirm;
            let playlist_id = Self::validate_id(&playlist_id, "playlist id")?;
            let body = json!({
                "playlistId": playlist_id.strip_prefix("VL").unwrap_or(playlist_id)
            });
            // Unverified against the real service: synthetic fixtures only (see crate docs).
            let _ = self.post_write("playlist/delete", body, cancel).await?;
            Ok(())
        })
    }

    fn set_library<'a>(
        &'a self,
        target: &'a LibraryTarget,
        add: bool,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            if !self.shared.has_session() {
                return Err(ApiError::NotSignedIn);
            }
            match target {
                LibraryTarget::Artist { channel_id } => {
                    let channel_id = Self::validate_id(channel_id, "channel id")?;
                    let endpoint =
                        if add { "subscription/subscribe" } else { "subscription/unsubscribe" };
                    let _ = self
                        .post_write(endpoint, json!({ "channelIds": [channel_id] }), cancel)
                        .await?;
                    Ok(())
                }
                LibraryTarget::Track { video_id } => {
                    let video_id = Self::validate_id(video_id, "video id")?;
                    let panel = self.next_panel(video_id, cancel).await?;
                    let toggle = parse::find_library_toggle(&panel, video_id).ok_or_else(|| {
                        ApiError::NotFound(format!("library toggle for track {video_id}"))
                    })?;
                    if toggle.saved == add {
                        return Ok(());
                    }
                    let token = if add { toggle.add } else { toggle.remove };
                    let value = self
                        .post_write("feedback", json!({ "feedbackTokens": [token] }), cancel)
                        .await?;
                    if !parse::find_feedback_processed(&value) {
                        return Err(ApiError::Server {
                            status: 400,
                            message: "YouTube Music did not accept the library change".to_owned(),
                        });
                    }
                    Ok(())
                }
                LibraryTarget::Album { browse_id } => {
                    let playlist_id = self.resolve_album_playlist_id(browse_id, cancel).await?;
                    let endpoint = if add { "like/like" } else { "like/removelike" };
                    let _ = self
                        .post_write(
                            endpoint,
                            json!({ "target": { "playlistId": playlist_id } }),
                            cancel,
                        )
                        .await?;
                    Ok(())
                }
                LibraryTarget::Playlist { playlist_id } => {
                    let playlist_id = Self::validate_id(playlist_id, "playlist id")?;
                    let endpoint = if add { "like/like" } else { "like/removelike" };
                    let _ = self
                        .post_write(
                            endpoint,
                            json!({
                                "target": {
                                    "playlistId": playlist_id.strip_prefix("VL").unwrap_or(playlist_id)
                                }
                            }),
                            cancel,
                        )
                        .await?;
                    Ok(())
                }
            }
        })
    }
}

/// One line about a page that could not be read: structure only, never titles,
/// whole ids or account data.
fn log_unreadable(id: &str, value: &Value, step: &str) {
    ytm_log::warn!("{}", unreadable_line(id, value, step));
}

fn unreadable_line(id: &str, value: &Value, step: &str) -> String {
    let prefix: String = id.chars().take(4).collect();
    format!("unreadable page: id={prefix} step=\"{step}\" renderers={}", parse::page_shape(value))
}

/// The `browseId` that shows an album card's id.
fn album_browse_id(id: &str) -> String {
    if ["OLAK", "PL", "RD", "VL"].iter().any(|prefix| id.starts_with(prefix)) {
        format!("VL{}", id.strip_prefix("VL").unwrap_or(id))
    } else {
        id.to_owned()
    }
}

/// `["identity.hfcr",600]` in the reply: seconds until the next renewal.
fn rotation_interval(body: &[u8]) -> Option<std::time::Duration> {
    let text = std::str::from_utf8(body).ok()?;
    let rest = text.split_once("\"identity.hfcr\",")?.1;
    let digits: String = rest.trim_start().chars().take_while(char::is_ascii_digit).collect();
    let seconds: u64 = digits.parse().ok()?;
    Some(std::time::Duration::from_secs(seconds.clamp(60, 1800)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unreadable_page_line_holds_structure_only() {
        let reply = json!({"contents": {"twoColumnBrowseResultsRenderer": {"tabs": [{
            "musicShelfRenderer": {"title": {"runs": [{"text": "Private Title"}]},
                "browseId": "MPSPPLprivate"}}]}},
            "responseContext": {"email": "someone@example.com"}});
        let line = unreadable_line("MPSPPLprivate", &reply, "podcast: no header");
        assert_eq!(
            line,
            "unreadable page: id=MPSP step=\"podcast: no header\" \
             renderers=twoColumnBrowseResultsRenderer,musicShelfRenderer"
        );
    }

    #[test]
    fn client_debug_redacts_the_session() {
        let session = Session::from_cookie_header("SAPISID=do-not-print-me");
        let client = InnerTubeClient::new(Some(session));
        assert!(client.has_session());
        let debug = format!("{client:?}");
        assert!(!debug.contains("do-not-print-me"));
        assert!(debug.contains("Session"));
        assert!(!InnerTubeClient::new(None).has_session());
    }

    #[test]
    fn search_filter_params_are_stable_and_all_is_absent() {
        assert_eq!(search_filter_params(SearchFilter::All), None);
        assert_eq!(search_filter_params(SearchFilter::Songs), Some("EgWKAQIIAWoMEA4QChADEAQQCRAF"));
        assert!(search_filter_params(SearchFilter::Playlists).unwrap().contains('%'));
    }
}

#[cfg(test)]
mod album_id_tests {
    #[test]
    fn list_ids_are_browsed_as_lists_and_album_ids_as_they_are() {
        for (id, browse) in [
            ("MPREb_abc", "MPREb_abc"),
            ("OLAK5uy_abc", "VLOLAK5uy_abc"),
            ("VLOLAK5uy_abc", "VLOLAK5uy_abc"),
            ("UCabc", "UCabc"),
        ] {
            assert_eq!(super::album_browse_id(id), browse);
        }
    }
}
