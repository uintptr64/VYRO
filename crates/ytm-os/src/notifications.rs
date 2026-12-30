//! Now-playing notifications (spec §18, F312, F313).
//!
//! One notification per track change: `{title: track title, body: author, silent: true,
//! urgency: "low"}`, auto-closed after 5 s, with the **lowest-resolution thumbnail that is
//! still bigger than 100×100** fetched over https and attached as JPEG. A fetch failure
//! shows the notification without an icon (F313).
//!
//! Differences from the original, all of them recorded in `docs/DECISIONS.md`:
//!
//! * the 5 s auto-close is honoured on Linux by passing the `expire_timeout` hint (the
//!   original called `notification.close()` from a timer, which the notification daemon
//!   may ignore anyway);
//! * the artwork fetch is bounded: 512 KiB and a 4 s timeout, so a slow CDN cannot hold a
//!   notification back;
//! * the "lowest-res > 100×100" selection is a pure function here so it can be tested
//!   against the exact thumbnail set the spec describes.
//!
//! The `https` requirement is kept from the original; `http://` artwork is not fetched,
//! because a plaintext fetch on a shared network is exactly what the check was for.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ytm_core::{CoreError, PlayerState, Track, VideoState};

use crate::RequestSink;

/// How long a notification stays on screen, in milliseconds (§18).
pub const AUTO_CLOSE_MS: u64 = 5_000;

/// The most artwork bytes we will read (512 KiB). A YouTube thumbnail is ~20 KiB.
pub const MAX_ARTWORK_BYTES: usize = 512 * 1024;

/// How long the artwork fetch may take before the notification goes out without it.
pub const ARTWORK_TIMEOUT: Duration = Duration::from_secs(4);

/// The thumbnail filter's starting "best" size (§18 starts at 1024×1024).
const SENTINEL: u32 = 1024;

/// The lowest-resolution thumbnail that is still larger than 100×100.
///
/// Reproduces the original's loop exactly: start at 1024×1024 and take a thumbnail only if
/// it is smaller than the current best in **both** dimensions and larger than 100 in both.
/// A thumbnail with unknown dimensions (`0×0`) never wins, which is what keeps an
/// unlabelled URL from being picked over a known-small one.
pub fn lowest_res_thumbnail(track: &Track) -> Option<&str> {
    let mut best_width = SENTINEL;
    let mut best_height = SENTINEL;
    let mut url: Option<&str> = None;
    for thumbnail in &track.thumbnails {
        if thumbnail.width < best_width
            && thumbnail.height < best_height
            && thumbnail.width > 100
            && thumbnail.height > 100
        {
            best_width = thumbnail.width;
            best_height = thumbnail.height;
            url = Some(thumbnail.url.as_str());
        }
    }
    url
}

/// Whether a temporary file name belongs to the Windows toast artwork cache.
///
/// Shared with the Windows backend so startup/cleanup uses one predicate and the
/// predicate is testable off Windows.
#[cfg_attr(all(not(target_os = "windows"), not(test)), allow(dead_code))]
pub(crate) fn is_temp_artwork_name(name: &str) -> bool {
    name.starts_with("vyro-notification-") && name.ends_with(".jpg")
}

/// The icon a notification carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationIcon {
    /// No icon: the track had no usable thumbnail, or the fetch failed (F313).
    None,
    /// Base64-encoded JPEG bytes, ready for `app_icon`/`NSImage`/a Windows toast image.
    JpegBase64(String),
    /// A package/local icon name already present on disk.
    FilePath(String),
}

/// One now-playing notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// Track title (the notification's *title*, §18).
    pub title: String,
    /// Artist (the notification's *body*).
    pub body: String,
    /// `silent: true` in the original: no sound, always.
    pub silent: bool,
    /// `urgent`, `normal` or `low`; the original passed `low`.
    pub urgency: NotificationUrgency,
    /// Milliseconds before the daemon hides it (§18: 5000).
    pub timeout_ms: u64,
    /// Attached artwork.
    pub icon: NotificationIcon,
}

/// Notification urgency, as `libnotify`/`org.freedesktop.Notifications` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationUrgency {
    /// Low: no popup on some desktops, just a log entry.
    Low,
    /// Normal.
    Normal,
    /// Critical: stays until dismissed.
    Critical,
}

impl NotificationUrgency {
    /// The `urgency` hint byte (0 low, 1 normal, 2 critical).
    pub const fn as_hint(self) -> u8 {
        match self {
            NotificationUrgency::Low => 0,
            NotificationUrgency::Normal => 1,
            NotificationUrgency::Critical => 2,
        }
    }
}

impl Notification {
    /// Builds the notification for a track, without artwork.
    pub fn for_track(track: &Track) -> Self {
        Self {
            title: track.title.clone(),
            body: track.author.clone(),
            silent: true,
            urgency: NotificationUrgency::Low,
            timeout_ms: AUTO_CLOSE_MS,
            icon: NotificationIcon::None,
        }
    }

    /// Replaces the icon.
    pub fn with_icon(mut self, icon: NotificationIcon) -> Self {
        self.icon = icon;
        self
    }
}

/// The service that decides *when* to notify and hands the notification to the platform.
#[derive(Debug, Default)]
pub struct NotificationService {
    inner: Mutex<NotificationState>,
}

#[derive(Debug, Default)]
struct NotificationState {
    enabled: bool,
    installed: bool,
    last_id: Option<String>,
    /// Set when this platform cannot show a desktop notification (for example a
    /// portable Windows copy without a Start-menu shortcut carrying the app identity).
    unavailable_reason: Option<String>,
    /// The first show failure is logged once instead of being swallowed or repeated for
    /// every track change.
    failure_logged: bool,
}

/// The notifications daemon can be absent (a bare X session, a container); that is not an
/// error the app should die on, so the caller decides.
impl NotificationService {
    /// A disabled service.
    pub fn new() -> Self {
        Self::default()
    }

    /// Turns the service on or off without installing anything.
    pub fn set_enabled(&self, enabled: bool) {
        self.lock().enabled = enabled && !crate::switches::get().no_notifications;
    }

    /// Whether notifications are enabled.
    pub fn is_enabled(&self) -> bool {
        self.lock().enabled
    }

    /// The track id of the last notification shown, so a repeated state does not re-notify.
    pub fn last_notified(&self) -> Option<String> {
        self.lock().last_id.clone()
    }

    /// Wires the platform's notification backend.
    ///
    /// A platform that cannot show notifications (portable Windows without the Start-menu
    /// identity shortcut) is recorded as unavailable rather than failing the whole OS
    /// layer: notifications then stay silent and the reason is shown in Settings.
    pub(crate) fn install(&self, _sink: &RequestSink) -> Result<(), CoreError> {
        if !crate::switches::get().no_notifications {
            prepare_backend();
        }
        let unavailable_reason = unavailable_now();
        let mut guard = self.lock();
        guard.installed = true;
        guard.unavailable_reason = unavailable_reason;
        guard.failure_logged = false;
        Ok(())
    }

    /// Why desktop notifications cannot be shown on this installation, if any.
    pub fn unavailable_reason(&self) -> Option<String> {
        self.lock().unavailable_reason.clone()
    }

    /// Re-probes the platform's notification availability.
    ///
    /// The Start-menu identity shortcut can be created or removed while the app is
    /// running (portable build); Settings calls this after that action so the
    /// notification switch becomes available/disabled immediately without a restart.
    pub fn refresh_unavailable_reason(&self) {
        let reason = unavailable_now();
        let mut guard = self.lock();
        guard.unavailable_reason = reason;
        guard.failure_logged = false;
    }

    /// Handles a player state change, showing a notification when the track changed.
    ///
    /// The rule is the original's (§18): enabled, a track with details, `Playing`, and an
    /// id that differs from the last one notified. Pausing and resuming the same track
    /// does not notify again.
    pub(crate) fn player_state_changed(&self, state: &PlayerState, sink: &RequestSink) {
        if !self.is_enabled() || state.track_state != VideoState::Playing {
            return;
        }
        let Some(track) = state.track.as_ref() else {
            return;
        };
        if !track.metadata_filled || track.title.is_empty() {
            return;
        }
        {
            let mut guard = self.lock();
            if guard.unavailable_reason.is_some() {
                return;
            }
            if guard.last_id.as_deref() == Some(track.id.as_str()) {
                return;
            }
            guard.last_id = Some(track.id.clone());
        }
        // The artwork is a download: not on the publishing thread.
        #[cfg(windows)]
        {
            let (track, sink) = (track.clone(), std::sync::Arc::clone(sink));
            let _ = std::thread::Builder::new().name("ytm-os-notify".to_owned()).spawn(move || {
                if let Err(error) = show(&Self::build(&track), &sink) {
                    ytm_log::debug!("could not show notification: {error}");
                }
            });
        }
        // A failing notification daemon must never propagate into the player's state push.
        #[cfg(not(windows))]
        if let Err(error) = show(&Self::build(track), sink) {
            let mut guard = self.lock();
            if !guard.failure_logged {
                guard.failure_logged = true;
                ytm_log::warn!("could not show notification: {error}");
            }
        }
    }

    fn build(track: &Track) -> Notification {
        let notification = Notification::for_track(track);
        match lowest_res_thumbnail(track) {
            Some(url) => match fetch_artwork(url) {
                Ok(bytes) => notification.with_icon(NotificationIcon::JpegBase64(bytes)),
                Err(_) => notification,
            },
            None => notification,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, NotificationState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets the last notification, e.g. after the user disabled and re-enabled it.
    pub fn reset(&self) {
        let mut guard = self.lock();
        guard.last_id = None;
        guard.failure_logged = false;
    }
}

/// Why none can be shown, the start switch included.
fn unavailable_now() -> Option<String> {
    if crate::switches::get().no_notifications {
        return Some("turned off by --no-notifications".to_string());
    }
    backend_unavailable_reason()
}

/// Performs one-time platform setup (for example cleaning stale toast artwork on start).
fn prepare_backend() {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::notifications::prepare();
    }
}

/// Why the platform backend cannot show notifications, when that is known in advance.
fn backend_unavailable_reason() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::notifications::unavailable_reason()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Shows one notification through the platform backend.
pub(crate) fn show(notification: &Notification, sink: &RequestSink) -> Result<(), CoreError> {
    #[cfg(target_os = "linux")]
    {
        let _ = sink;
        crate::linux::notifications::show(notification)
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::notifications::show(notification, sink)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = sink;
        crate::macos::notifications::show(notification)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (notification, sink);
        Err(CoreError::Unavailable("notifications"))
    }
}

/// Fetches the artwork and returns it base64-encoded.
///
/// Only `https` is fetched (the original used `https.get` too). Bounded in both size and
/// time so a stuck CDN cannot delay the notification past its own 5 s lifetime. The
/// transport is per-platform: `ureq` with rustls on Linux, WinHTTP on Windows and
/// `/usr/bin/curl` on macOS (see `docs/DECISIONS.md` D-025 for why not one library).
pub(crate) fn fetch_artwork(url: &str) -> Result<String, CoreError> {
    validate_artwork_url(url)?;
    let bytes = fetch_bytes(url)?;
    if bytes.len() > MAX_ARTWORK_BYTES {
        return Err(CoreError::Integration(format!(
            "artwork larger than {MAX_ARTWORK_BYTES} bytes"
        )));
    }
    Ok(base64_encode(&bytes))
}

/// Rejects artwork URLs that are not public HTTPS destinations.
///
/// Track metadata is remote input: without this check a hostile or corrupted thumbnail
/// URL could make the app fetch `https://127.0.0.1/...` or a LAN/cloud-metadata address.
/// The host is parsed strictly (no userinfo, backslash or control characters), obvious
/// local names are refused, and a hostname that resolves to a non-public address is
/// refused as well.
fn validate_artwork_url(url: &str) -> Result<(), CoreError> {
    use std::net::{IpAddr, ToSocketAddrs};
    if !url.starts_with("https://") {
        return Err(CoreError::InvalidArgument(format!("artwork is not https: {url}")));
    }
    if url.bytes().any(|byte| byte == b'\\' || byte < 0x20 || byte == 0x7f || byte == b' ') {
        return Err(CoreError::InvalidArgument("artwork url contains illegal characters".into()));
    }
    let rest = &url["https://".len()..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(CoreError::InvalidArgument("artwork url has no valid host".into()));
    }
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let Some((inside, tail)) = after.split_once(']') else {
            return Err(CoreError::InvalidArgument("artwork url has a malformed IPv6 host".into()));
        };
        let port =
            tail.strip_prefix(':').and_then(|value| value.parse::<u16>().ok()).unwrap_or(443);
        (inside.to_string(), port)
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host.to_string(), port.parse::<u16>().unwrap_or(0)),
            None => (authority.to_string(), 443),
        };
        if port == 0 {
            return Err(CoreError::InvalidArgument("artwork url has an invalid port".into()));
        }
        (host, port)
    };
    if host.is_empty() {
        return Err(CoreError::InvalidArgument("artwork url has no host".into()));
    }
    // WinHTTP has no option to connect to a pre-resolved IP while keeping TLS SNI and
    // certificate validation for the original hostname, so instead of trusting an
    // arbitrary hostname that could re-resolve to a private address, only known YouTube
    // artwork hosts are fetched. Redirects are refused by the Windows backend.
    if !is_known_artwork_host(&host) {
        return Err(CoreError::InvalidArgument(
            "artwork host is not a known YouTube artwork host".into(),
        ));
    }
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return Err(CoreError::InvalidArgument("artwork url points at a local address".into()));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(CoreError::InvalidArgument(
                "artwork url points at a private address".into(),
            ));
        }
        return Ok(());
    }
    if let Ok(addresses) = (host.as_str(), port).to_socket_addrs() {
        for address in addresses {
            if !is_public_ip(address.ip()) {
                return Err(CoreError::InvalidArgument(
                    "artwork host resolves to a private address".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Known YouTube artwork host suffixes (`i.ytimg.com`, `lh3.googleusercontent.com`,
/// `yt3.ggpht.com`, `img.youtube.com`, ...).
const KNOWN_ARTWORK_HOSTS: [&str; 4] =
    ["ytimg.com", "googleusercontent.com", "ggpht.com", "youtube.com"];

fn is_known_artwork_host(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    KNOWN_ARTWORK_HOSTS.iter().any(|domain| {
        lower == *domain
            || (lower.len() > domain.len()
                && lower.ends_with(domain)
                && lower.as_bytes()[lower.len() - domain.len() - 1] == b'.')
    })
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] == 0
                || (octets[0] == 100 && (64..128).contains(&octets[1]))
                || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
                || octets[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

#[cfg(target_os = "linux")]
fn fetch_bytes(url: &str) -> Result<Vec<u8>, CoreError> {
    use std::io::Read as _;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(artwork_tls_config())
        .timeout_global(Some(ARTWORK_TIMEOUT))
        .max_redirects(0)
        .build()
        .into();
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| CoreError::Integration(format!("artwork fetch failed: {error}")))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(CoreError::Integration(format!("artwork fetch failed: HTTP {status}")));
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_ARTWORK_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| CoreError::Integration(format!("artwork read failed: {error}")))?;
    Ok(bytes)
}

#[cfg(target_os = "windows")]
fn fetch_bytes(url: &str) -> Result<Vec<u8>, CoreError> {
    crate::windows_impl::http::fetch(url, ARTWORK_TIMEOUT, MAX_ARTWORK_BYTES)
}

#[cfg(target_os = "macos")]
fn fetch_bytes(url: &str) -> Result<Vec<u8>, CoreError> {
    crate::macos::http::fetch(url, ARTWORK_TIMEOUT, MAX_ARTWORK_BYTES)
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn fetch_bytes(_url: &str) -> Result<Vec<u8>, CoreError> {
    Err(CoreError::Unavailable("the https artwork fetch"))
}

/// rustls with the `ring` provider, matching the rest of the workspace's HTTPS stack.
///
/// The workspace builds `ureq` with `rustls-no-provider`, so an agent that names no
/// provider has none and panics with "No CryptoProvider for Rustls" on the first
/// `https` request (ureq's `aws_lc_rs_if_enabled` fallback is compiled out). Every agent
/// therefore sets it explicitly; `ring` needs only a C compiler.
#[cfg(target_os = "linux")]
#[allow(deprecated)]
fn artwork_tls_config() -> ureq::tls::TlsConfig {
    use ureq::tls::TlsProvider;

    ureq::tls::TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .build()
}

/// Standard base64 (RFC 4648 §4) with padding, which is what every notification API here
/// wants. A dependency for 20 lines would be worse than the 20 lines.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let [first, second, third] =
            [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let triple = (u32::from(first) << 16) | (u32::from(second) << 8) | u32::from(third);
        out.push(TABLE[(triple >> 18) as usize & 0x3F] as char);
        out.push(TABLE[(triple >> 12) as usize & 0x3F] as char);
        out.push(if chunk.len() > 1 { TABLE[(triple >> 6) as usize & 0x3F] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[triple as usize & 0x3F] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::Thumbnail;

    fn track_with(thumbnails: Vec<Thumbnail>) -> Track {
        let mut track = Track::placeholder("vid1");
        track.title = "Song".into();
        track.author = "Artist".into();
        track.metadata_filled = true;
        track.thumbnails = thumbnails;
        track
    }

    fn thumb(url: &str, size: u32) -> Thumbnail {
        Thumbnail { url: url.into(), width: size, height: size }
    }

    #[test]
    fn notification_content_matches_the_spec() {
        let track = track_with(vec![]);
        let notification = Notification::for_track(&track);
        assert_eq!(notification.title, "Song");
        assert_eq!(notification.body, "Artist");
        assert!(notification.silent);
        assert_eq!(notification.urgency, NotificationUrgency::Low);
        assert_eq!(notification.timeout_ms, 5_000);
        assert_eq!(notification.icon, NotificationIcon::None);
        assert_eq!(AUTO_CLOSE_MS, 5_000);
    }

    #[test]
    fn only_playing_with_details_notifies_and_only_once_per_track() {
        let service = NotificationService::new();
        let sink = RequestSink::default();
        let mut state = PlayerState {
            track_state: VideoState::Playing,
            track: Some(track_with(vec![])),
            ..PlayerState::default()
        };

        // Disabled: nothing happens.
        service.player_state_changed(&state, &sink);
        assert_eq!(service.last_notified(), None);

        service.set_enabled(true);
        state.track_state = VideoState::Paused;
        service.player_state_changed(&state, &sink);
        assert_eq!(service.last_notified(), None, "paused tracks do not notify");

        state.track_state = VideoState::Playing;
        service.player_state_changed(&state, &sink);
        assert_eq!(service.last_notified().as_deref(), Some("vid1"));

        // Same track again: no second notification.
        service.player_state_changed(&state, &sink);
        assert_eq!(service.last_notified().as_deref(), Some("vid1"));

        // New track: notifies again.
        state.track.as_mut().unwrap().id = "vid2".into();
        service.player_state_changed(&state, &sink);
        assert_eq!(service.last_notified().as_deref(), Some("vid2"));
    }

    #[test]
    fn a_track_without_details_is_not_notified() {
        let service = NotificationService::new();
        let sink = RequestSink::default();
        service.set_enabled(true);
        let mut track = track_with(vec![]);
        track.metadata_filled = false;
        let state = PlayerState {
            track_state: VideoState::Playing,
            track: Some(track),
            ..PlayerState::default()
        };
        service.player_state_changed(&state, &sink);
        assert_eq!(service.last_notified(), None);
    }

    #[test]
    fn refresh_replaces_a_stale_unavailable_reason() {
        let service = NotificationService::new();
        service.lock().unavailable_reason = Some("stale shortcut check".into());
        service.refresh_unavailable_reason();
        assert_eq!(service.unavailable_reason(), backend_unavailable_reason());
    }

    #[test]
    fn reset_allows_the_same_track_to_notify_again() {
        let service = NotificationService::new();
        let sink = RequestSink::default();
        service.set_enabled(true);
        let state = PlayerState {
            track_state: VideoState::Playing,
            track: Some(track_with(vec![])),
            ..PlayerState::default()
        };
        service.player_state_changed(&state, &sink);
        service.reset();
        assert_eq!(service.last_notified(), None);
        service.player_state_changed(&state, &sink);
        assert_eq!(service.last_notified().as_deref(), Some("vid1"));
    }

    #[test]
    fn the_lowest_resolution_thumbnail_above_100_wins() {
        let track = track_with(vec![
            thumb("tiny.jpg", 60),
            thumb("small.jpg", 120),
            thumb("medium.jpg", 320),
            thumb("large.jpg", 544),
            thumb("huge.jpg", 1280),
        ]);
        assert_eq!(lowest_res_thumbnail(&track), Some("small.jpg"));
    }

    #[test]
    fn thumbnails_at_or_below_100_or_unknown_are_skipped() {
        let track = track_with(vec![
            thumb("exactly100.jpg", 100),
            thumb("unknown.jpg", 0),
            thumb("ok.jpg", 101),
        ]);
        assert_eq!(lowest_res_thumbnail(&track), Some("ok.jpg"));

        let none_usable = track_with(vec![thumb("small.jpg", 60), thumb("unknown.jpg", 0)]);
        assert_eq!(lowest_res_thumbnail(&none_usable), None);
        assert_eq!(lowest_res_thumbnail(&track_with(vec![])), None);
    }

    #[test]
    fn a_bigger_sentinel_thumbnail_than_1024_is_still_chosen() {
        // The original's sentinel is 1024, so a 2048 thumbnail is "smaller than the
        // current best" only if it is also under it; 2048 loses, and the next one wins.
        let track = track_with(vec![thumb("huge.jpg", 2048), thumb("mid.jpg", 500)]);
        assert_eq!(lowest_res_thumbnail(&track), Some("mid.jpg"));
    }

    #[test]
    fn non_square_thumbnails_need_both_dimensions_smaller() {
        let track = track_with(vec![
            Thumbnail { url: "wide.jpg".into(), width: 400, height: 200 },
            Thumbnail { url: "tall.jpg".into(), width: 200, height: 400 },
        ]);
        // wide (400,200) wins first; tall (200,400) has a *bigger* height, so it loses.
        assert_eq!(lowest_res_thumbnail(&track), Some("wide.jpg"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_artwork_fetch_does_not_follow_redirects() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let served = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_served = Arc::clone(&served);
        let server_stop = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !server_stop.load(Ordering::SeqCst)
                && server_served.load(Ordering::SeqCst) < 2
                && std::time::Instant::now() < deadline
            {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf);
                        let n = server_served.fetch_add(1, Ordering::SeqCst);
                        let response = if n == 0 {
                            "HTTP/1.1 302 Found\r\nLocation: /second\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret"
                        };
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let error = fetch_bytes(&format!("http://{addr}/start")).unwrap_err();
        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
        assert!(matches!(error, CoreError::Integration(_)), "{error:?}");
        assert_eq!(served.load(Ordering::SeqCst), 1, "redirect target must not be requested");
    }

    #[test]
    fn http_artwork_is_not_fetched() {
        let error = fetch_artwork("http://example.test/a.jpg").unwrap_err();
        assert!(matches!(error, CoreError::InvalidArgument(_)));
        let error = fetch_artwork("file:///etc/passwd").unwrap_err();
        assert!(matches!(error, CoreError::InvalidArgument(_)));
    }

    #[test]
    fn unknown_artwork_hosts_are_refused_and_known_youtube_hosts_pass_validation() {
        for denied in [
            "https://example.test/a.jpg",
            "https://i.ytimg.com.evil.test/a.jpg",
            "https://notytimg.com/a.jpg",
            "https://evil-youtube.com/a.jpg",
        ] {
            let error = fetch_artwork(denied).unwrap_err();
            assert!(matches!(error, CoreError::InvalidArgument(_)), "{denied}: {error:?}");
        }
        for allowed in [
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg",
            "https://lh3.googleusercontent.com/abc",
            "https://yt3.ggpht.com/xyz",
            "https://img.youtube.com/vi/abc/default.jpg",
        ] {
            assert!(validate_artwork_url(allowed).is_ok(), "{allowed}");
        }
    }

    #[test]
    fn private_and_local_artwork_urls_are_refused() {
        for denied in [
            "https://127.0.0.1/a.jpg",
            "https://127.1.2.3/a.jpg",
            "https://10.0.0.5/a.jpg",
            "https://172.16.1.2/a.jpg",
            "https://192.168.1.10/a.jpg",
            "https://169.254.169.254/latest/meta-data",
            "https://0.0.0.0/a.jpg",
            "https://[::1]/a.jpg",
            "https://[fc00::1]/a.jpg",
            "https://localhost/a.jpg",
            "https://printer.local/a.jpg",
            "https://user@youtube.com/a.jpg",
            "https://evil.test\\@youtube.com/a.jpg",
        ] {
            let error = fetch_artwork(denied).unwrap_err();
            assert!(matches!(error, CoreError::InvalidArgument(_)), "{denied}: {error:?}");
        }
    }

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn toast_temp_artwork_names_are_recognised() {
        assert!(is_temp_artwork_name("vyro-notification-123-0-456.jpg"));
        assert!(!is_temp_artwork_name("vyro-notification-123.png"));
        assert!(!is_temp_artwork_name("other.jpg"));
        assert!(!is_temp_artwork_name("vyro-notification-"));
    }

    #[test]
    fn urgency_hints_are_the_libnotify_bytes() {
        assert_eq!(NotificationUrgency::Low.as_hint(), 0);
        assert_eq!(NotificationUrgency::Normal.as_hint(), 1);
        assert_eq!(NotificationUrgency::Critical.as_hint(), 2);
    }
}
