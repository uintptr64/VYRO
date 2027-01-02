//! Bounded, off-thread artwork pipeline for the native UI.
//!
//! Remote artwork is decoded, downscaled and fetched on a small worker pool; the
//! UI thread only validates a URL, hands out cached texture ids and uploads the
//! already-small decoded result. The budget is deliberately strict because
//! YouTube Music pages are artwork-heavy:
//!
//! * **Host allowlist:** only HTTPS URLs on YouTube/Google image hosts are
//!   accepted ([`validate_artwork_url`]). No other URL reaches the network.
//! * **Memory:** decoded textures are kept in a size-based LRU capped at
//!   [`MEMORY_BUDGET_BYTES`] (16 MiB) by default, or a window-tied budget via
//!   [`memory_budget_for_window`] ([`ArtworkStore`]).
//! * **Disk:** the original downloaded bytes are cached atomically under the
//!   user cache directory with a bounded size ([`DiskCache`]), together with
//!   decode-ready RGBA copies keyed by URL and display size so a revisit
//!   uploads without fetching or decoding. Legacy PNG cache entries are still
//!   read or cleanly dropped.
//! * **Right-sized requests:** [`fetch_url`] rewrites Google/YouTube thumbnail
//!   URLs to the canonical bucket for the drawn size (`w120`, `w226`, `w544`,
//!   `mqdefault`/`hqdefault`/`maxresdefault`), falling back to the original URL
//!   when a derived variant fails.
//! * **Prefetch:** [`ArtworkStore::prefetch`] only queues bounded, cancellable,
//!   offline-aware work ahead of widgets (parallel workers, shared keep-alive
//!   HTTP pool); it never drains results or uploads textures. Results are
//!   drained inside the normal draw pass with a small per-pass upload count
//!   and time budget, so software-GL frame stalls stay short.
//! * **Decode limits:** source bytes, image dimensions and allocations are
//!   capped ([`DecodeLimits`]); JPEG, PNG, WebP and GIF are accepted (animated
//!   pictures show their first frame).
//! * **Visibility:** callers request only images for widgets that are actually
//!   drawn, so a virtualized shelf or track list never fetches offscreen art.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::{Color32, ColorImage, Context, TextureHandle, TextureId, TextureOptions};

/// Default byte budget for decoded textures held in memory.
pub const MEMORY_BUDGET_BYTES: usize = 16 * 1024 * 1024;
/// Smallest artwork cache budget, even for tiny windows.
pub const MIN_MEMORY_BUDGET_BYTES: usize = 8 * 1024 * 1024;
/// Largest artwork cache budget, even for very large windows (hard ceiling on 4K+ screens).
pub const MAX_MEMORY_BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// Budget while the window is hidden or minimized: nothing may stay cached.
pub const HIDDEN_MEMORY_BUDGET_BYTES: usize = 0;

/// Artwork cache budget tied to the window area: roughly two full-window RGBA
/// frames, clamped to 8–32 MiB. Keeps the cache bounded when the window is
/// resized instead of holding a fixed 64 MiB regardless of display size.
pub fn memory_budget_for_window(width: u32, height: u32) -> usize {
    let pixels = u64::from(width.max(1)) * u64::from(height.max(1));
    let bytes = pixels.saturating_mul(4).saturating_mul(2);
    bytes.clamp(MIN_MEMORY_BUDGET_BYTES as u64, MAX_MEMORY_BUDGET_BYTES as u64) as usize
}

/// Budget for the current visibility state: 0 while hidden or minimized, else
/// the window-sized budget (clamped to the 32 MiB ceiling on 4K+ screens).
pub fn memory_budget_for_window_state(width: u32, height: u32, hidden_or_minimized: bool) -> usize {
    if hidden_or_minimized {
        HIDDEN_MEMORY_BUDGET_BYTES
    } else {
        memory_budget_for_window(width, height)
    }
}
/// Most decoded covers a store keeps for a hidden window.
pub const KEPT_HIDDEN_BYTES: usize = 16 * 1024 * 1024;
/// Default byte budget for the on-disk artwork cache.
pub const DISK_BUDGET_BYTES: u64 = 128 * 1024 * 1024;
/// Threads that wait on the image host. Latency, not CPU, is what they spend,
/// so a screenful of covers is asked for at once.
pub const FETCH_WORKERS: usize = 12;
/// Most threads reading the disk cache and decoding.
pub const MAX_DECODE_WORKERS: usize = 4;
/// Most fetch threads a store may be given.
const MAX_FETCH_WORKERS: usize = 32;
/// Stack size for artwork workers; decode recursion is shallow, so the default
/// 2 MiB thread stack is wasteful when several workers are alive.
pub const WORKER_STACK_BYTES: usize = 512 * 1024;
/// Default maximum number of outstanding decode requests.
pub const MAX_PENDING_JOBS: usize = 96;
/// Longest side accepted from a source image.
pub const MAX_SOURCE_SIDE: u32 = 4096;
/// Largest source image payload accepted from the network.
pub const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Largest allocation the decoder may make for one image.
///
/// YouTube artwork tops out around 1200x1200 (5.8 MiB RGBA); 24 MiB still
/// admits much larger images while bounding the transient decode buffer.
pub const MAX_DECODE_ALLOC_BYTES: u64 = 24 * 1024 * 1024;
/// Largest side requested for an uploaded texture. Artwork is drawn far smaller.
pub const MAX_TARGET_SIDE: u32 = 1024;
/// Most prefetch requests one call accepts (the store's own pending cap is
/// [`MAX_PENDING_JOBS`]).
pub const MAX_PREFETCH_BATCH: usize = 48;

/// Default disk-cache directory: `<application cache dir>/artwork`.
pub fn default_cache_dir() -> Option<PathBuf> {
    ytm_core::identity::cache_dir().map(|dir| dir.join("artwork"))
}

/// Why an artwork request or decode failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageError {
    /// The URL is not HTTPS or its host is not on the image allowlist.
    InvalidUrl(String),
    /// The HTTP fetch failed (DNS, TLS, timeout, status).
    Http(String),
    /// The response or source file exceeded its byte cap.
    TooLarge,
    /// The image bytes were malformed or used an unsupported format.
    Decode(String),
    /// A disk-cache read or write failed.
    Io(String),
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(reason) => write!(f, "artwork URL rejected: {reason}"),
            Self::Http(reason) => write!(f, "artwork fetch failed: {reason}"),
            Self::TooLarge => f.write_str("artwork exceeded the size limit"),
            Self::Decode(reason) => write!(f, "artwork could not be decoded: {reason}"),
            Self::Io(reason) => write!(f, "artwork cache error: {reason}"),
        }
    }
}

impl std::error::Error for ImageError {}

/// A validated remote artwork URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedArtworkUrl {
    /// The original URL, trimmed of surrounding whitespace.
    pub url: String,
    /// Lower-cased host name that passed the allowlist.
    pub host: String,
}

/// Validates that `raw` is an HTTPS artwork URL on a YouTube/Google image host.
///
/// Accepted hosts: `i.ytimg.com`, `img.youtube.com`, `*.ytimg.com`,
/// `*.googleusercontent.com`, `*.ggpht.com`, and `music.youtube.com/image/...`.
/// User info, explicit ports, IP literals, other schemes and other hosts are
/// rejected so session-bearing or arbitrary URLs never enter the image pipeline.
pub fn validate_artwork_url(raw: &str) -> Result<AllowedArtworkUrl, ImageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(ImageError::InvalidUrl("empty or overlong URL".to_owned()));
    }
    if trimmed.bytes().any(|b| b < 0x21 || b == 0x7f) {
        return Err(ImageError::InvalidUrl("whitespace or control character".to_owned()));
    }
    let Some(scheme_end) = trimmed.find("://") else {
        return Err(ImageError::InvalidUrl("missing scheme".to_owned()));
    };
    if !trimmed[..scheme_end].eq_ignore_ascii_case("https") {
        return Err(ImageError::InvalidUrl("only https is allowed".to_owned()));
    }
    let rest = &trimmed[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = &rest[authority_end..];
    if authority.is_empty() {
        return Err(ImageError::InvalidUrl("missing host".to_owned()));
    }
    if authority.contains('@') {
        return Err(ImageError::InvalidUrl("user info is not allowed".to_owned()));
    }
    if authority.contains(':') || authority.starts_with('[') {
        return Err(ImageError::InvalidUrl("ports and IP literals are not allowed".to_owned()));
    }
    if authority.ends_with('.') {
        return Err(ImageError::InvalidUrl("trailing dot in host".to_owned()));
    }
    let host = authority.to_ascii_lowercase();
    if !valid_hostname(&host) {
        return Err(ImageError::InvalidUrl("malformed host".to_owned()));
    }
    let allowed = host == "i.ytimg.com"
        || host == "img.youtube.com"
        || host.ends_with(".ytimg.com")
        || host.ends_with(".googleusercontent.com")
        || host.ends_with(".ggpht.com")
        || host == "gstatic.com"
        || host.ends_with(".gstatic.com")
        || (host == "music.youtube.com" && path.starts_with("/image/"));
    if !allowed {
        return Err(ImageError::InvalidUrl(format!("host {host} is not an image host")));
    }
    Ok(AllowedArtworkUrl { url: trimmed.to_owned(), host })
}

fn valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// Caps applied to one decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Largest source width/height accepted.
    pub max_side: u32,
    /// Largest decoder allocation accepted.
    pub max_alloc_bytes: u64,
    /// Largest compressed payload accepted.
    pub max_source_bytes: usize,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_side: MAX_SOURCE_SIDE,
            max_alloc_bytes: MAX_DECODE_ALLOC_BYTES,
            max_source_bytes: MAX_SOURCE_BYTES,
        }
    }
}

impl DecodeLimits {
    /// Checks source bytes against the payload cap.
    pub fn check_source_bytes(&self, len: usize) -> Result<(), ImageError> {
        if len == 0 {
            return Err(ImageError::Decode("empty payload".to_owned()));
        }
        if len > self.max_source_bytes {
            return Err(ImageError::TooLarge);
        }
        Ok(())
    }

    /// Checks decoded dimensions against the side and allocation caps.
    pub fn check_dimensions(&self, width: u32, height: u32) -> Result<(), ImageError> {
        if width == 0 || height == 0 {
            return Err(ImageError::Decode("zero-sized image".to_owned()));
        }
        if width > self.max_side || height > self.max_side {
            return Err(ImageError::TooLarge);
        }
        let pixels = u64::from(width) * u64::from(height);
        if pixels.saturating_mul(4) > self.max_alloc_bytes {
            return Err(ImageError::TooLarge);
        }
        Ok(())
    }
}

/// A widget's size in physical pixels, which is the size its texture is
/// decoded at: any other size is resampled a second time when drawn, and
/// looks soft. Aspect ratio is preserved when clamping.
pub fn target_pixels(display_size: [f32; 2], pixels_per_point: f32) -> [u32; 2] {
    let dpr = if pixels_per_point.is_finite() { pixels_per_point.clamp(0.5, 4.0) } else { 1.0 };
    let pixels = |size: f32| (size.max(1.0) * dpr).round().min(MAX_TARGET_SIDE as f32) as u32;
    let mut width = pixels(display_size[0]).max(1);
    let mut height = pixels(display_size[1]).max(1);
    let longest = width.max(height);
    if longest > MAX_TARGET_SIDE {
        let scale = MAX_TARGET_SIDE as f32 / longest as f32;
        width = ((width as f32 * scale).ceil() as u32).clamp(1, MAX_TARGET_SIDE);
        height = ((height as f32 * scale).ceil() as u32).clamp(1, MAX_TARGET_SIDE);
    }
    [width, height]
}

/// Fetched sizes go in these steps, so a resized window asks again rarely.
const FETCH_STEP: u32 = 128;

/// The address to fetch for a picture drawn `target` pixels large.
///
/// Google's image hosts take the size from the URL, and the parser picks one
/// without knowing the display scale: drawn larger it is stretched. The size is
/// only ever raised, keeping the shape.
pub fn sized_url(url: &str, target: [u32; 2]) -> String {
    let google = ["googleusercontent.com/", "ggpht.com/", "gstatic.com/"]
        .iter()
        .any(|host| url.contains(host));
    if !google {
        return url.to_owned();
    }
    let (path, suffix) = match url.find(['?', '#']) {
        Some(index) => (&url[..index], &url[index..]),
        None => (url, ""),
    };
    let Some((base, options)) = path.rsplit_once('=') else {
        return url.to_owned();
    };
    if options.is_empty()
        || options.contains(['/', '&', '?', '#', '='])
        || !options.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return url.to_owned();
    }
    let target = target.map(|side| side.next_multiple_of(FETCH_STEP).min(MAX_TARGET_SIDE));
    let mut parts: Vec<String> = options.split('-').map(str::to_owned).collect();
    let value = |prefix: char| {
        parts.iter().enumerate().find_map(|(at, part)| {
            Some((at, part.strip_prefix(prefix)?.parse::<u32>().ok().filter(|v| *v > 0)?))
        })
    };
    let wanted = match (value('w'), value('h'), value('s')) {
        (Some((w_at, w)), Some((h_at, h)), _) => {
            let grow = (target[0] as f32 / w as f32).max(target[1] as f32 / h as f32);
            let side = |v: u32| (v as f32 * grow).ceil() as u32;
            (grow > 1.0)
                .then(|| vec![(w_at, format!("w{}", side(w))), (h_at, format!("h{}", side(h)))])
        }
        (None, None, Some((at, s))) => {
            let longest = target[0].max(target[1]);
            (longest > s).then(|| vec![(at, format!("s{longest}"))])
        }
        _ => None,
    };
    let Some(wanted) = wanted else {
        return url.to_owned();
    };
    for (at, part) in wanted {
        parts[at] = part;
    }
    format!("{base}={}{suffix}", parts.join("-"))
}

/// One artwork request queued ahead of a widget being drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtworkRequest {
    /// Validated (or to-be-validated) remote artwork URL.
    pub url: String,
    /// Display size in points, like a widget's drawn size.
    pub size: [f32; 2],
}

impl ArtworkRequest {
    /// Builds a prefetch request for `url` drawn at `size` points.
    pub fn new(url: impl Into<String>, size: [f32; 2]) -> Self {
        Self { url: url.into(), size }
    }
}

/// Canonical thumbnail sizes requested from Google/YouTube image hosts.
///
/// These cover the sizes YouTube Music itself serves (`w60`, `w120`, `w226`,
/// `w544`, …) and keep a resized window on a small set of cache entries.
pub const THUMBNAIL_BUCKETS: [u32; 9] = [60, 120, 160, 226, 320, 480, 544, 768, 1024];

/// The smallest canonical thumbnail side that still covers `side` pixels.
pub fn thumbnail_bucket(side: u32) -> u32 {
    THUMBNAIL_BUCKETS.iter().copied().find(|bucket| *bucket >= side).unwrap_or(MAX_TARGET_SIDE)
}

/// The address to fetch for a picture drawn `target` pixels large.
///
/// Unlike [`sized_url`], which only grows addresses (kept for callers that rely
/// on that), this chooses the right-size variant for the display: Google image
/// parameters (`=w544-h544-l90-rj`) are rewritten to the nearest canonical
/// bucket, including shrinking them for small cards/rows, and YouTube video
/// thumbnails (`i.ytimg.com/vi/<id>/hqdefault.jpg`) are mapped to smaller or
/// larger standard variants. The original URL stays as the cache/fallback key
/// and is retried if a derived variant fails.
pub fn fetch_url(url: &str, target: [u32; 2]) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return url.to_owned();
    }
    if let Some(rewritten) = fetch_url_google(trimmed, target) {
        return rewritten;
    }
    if let Some(rewritten) = fetch_url_ytimg(trimmed, target) {
        return rewritten;
    }
    url.to_owned()
}

fn fetch_url_google(url: &str, target: [u32; 2]) -> Option<String> {
    let google = ["googleusercontent.com/", "ggpht.com/", "gstatic.com/"]
        .iter()
        .any(|host| url.contains(host));
    if !google {
        return None;
    }
    let (path, suffix) = match url.find(['?', '#']) {
        Some(index) => (&url[..index], &url[index..]),
        None => (url, ""),
    };
    let (base, options) = path.rsplit_once('=')?;
    if options.is_empty()
        || options.contains(['/', '&', '?', '#', '='])
        || !options.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return None;
    }
    let mut parts: Vec<String> = options.split('-').map(str::to_owned).collect();
    let value = |prefix: char| {
        parts.iter().enumerate().find_map(|(at, part)| {
            Some((at, part.strip_prefix(prefix)?.parse::<u32>().ok().filter(|v| *v > 0)?))
        })
    };
    let wanted = match (value('w'), value('h'), value('s')) {
        (Some((w_at, w)), Some((h_at, h)), _) => {
            let want_w = thumbnail_bucket(target[0]);
            let want_h = thumbnail_bucket(target[1]);
            let scale = (want_w as f32 / w as f32).max(want_h as f32 / h as f32);
            let side = |v: u32| ((v as f32 * scale).ceil() as u32).clamp(1, MAX_TARGET_SIDE);
            Some(vec![(w_at, format!("w{}", side(w))), (h_at, format!("h{}", side(h)))])
        }
        (Some((w_at, w)), None, _) => {
            let want = thumbnail_bucket(target[0]);
            (want != w).then(|| vec![(w_at, format!("w{want}"))])
        }
        (None, Some((h_at, h)), _) => {
            let want = thumbnail_bucket(target[1]);
            (want != h).then(|| vec![(h_at, format!("h{want}"))])
        }
        (None, None, Some((at, s))) => {
            let want = thumbnail_bucket(target[0].max(target[1]));
            (want != s).then(|| vec![(at, format!("s{want}"))])
        }
        _ => None,
    }?;
    for (at, part) in wanted {
        parts[at] = part;
    }
    Some(format!("{base}={}{suffix}", parts.join("-")))
}

fn fetch_url_ytimg(url: &str, target: [u32; 2]) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    let host_ok = lower.contains("://i.ytimg.com/")
        || lower.contains("://img.youtube.com/")
        || lower.contains(".ytimg.com/");
    if !host_ok {
        return None;
    }
    let (path, suffix) = match url.find(['?', '#']) {
        Some(index) => (&url[..index], &url[index..]),
        None => (url, ""),
    };
    let (prefix, file) = path.rsplit_once('/')?;
    if !prefix.contains("/vi/") && !prefix.contains("/vi_webp/") {
        return None;
    }
    let current = match file {
        "default.jpg" => "default.jpg",
        "mqdefault.jpg" => "mqdefault.jpg",
        "hqdefault.jpg" => "hqdefault.jpg",
        "sddefault.jpg" => "sddefault.jpg",
        "maxresdefault.jpg" => "maxresdefault.jpg",
        "hq720.jpg" => "hq720.jpg",
        _ => return None,
    };
    let side = target[0].max(target[1]);
    let wanted = if side <= 180 {
        "mqdefault.jpg"
    } else if side <= 480 {
        "hqdefault.jpg"
    } else {
        "maxresdefault.jpg"
    };
    (wanted != current).then(|| format!("{prefix}/{wanted}{suffix}"))
}

/// Cache key for one URL at one target size.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ArtworkKey {
    /// Validated URL.
    pub url: String,
    /// Requested texture width in pixels.
    pub width: u32,
    /// Requested texture height in pixels.
    pub height: u32,
}

impl ArtworkKey {
    /// Builds a key from a validated URL and target size.
    pub fn new(url: impl Into<String>, target: [u32; 2]) -> Self {
        Self { url: url.into(), width: target[0], height: target[1] }
    }
}

impl std::fmt::Display for ArtworkKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}x{}", self.url, self.width, self.height)
    }
}

/// Stable FNV-1a hash for legacy size-keyed PNG cache files and texture ids.
fn key_hash(key: &ArtworkKey) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(b"ytm-art-v1:");
    feed(key.url.as_bytes());
    feed(&key.width.to_le_bytes());
    feed(&key.height.to_le_bytes());
    hash
}

/// Stable hash for raw URL-keyed cache files (one original payload per URL).
fn raw_key_hash(url: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(b"ytm-art-raw-v1:");
    feed(url.as_bytes());
    hash
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Fetches raw image bytes for an already-validated URL.
pub trait ArtworkFetcher: Send + Sync {
    /// Downloads the image bytes, enforcing `max_bytes`.
    fn fetch(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, ImageError>;
}

/// HTTPS fetcher using the workspace `ureq` + `rustls` (`ring`) stack.
pub struct HttpArtworkFetcher {
    agent: ureq::Agent,
}

impl std::fmt::Debug for HttpArtworkFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpArtworkFetcher").finish_non_exhaustive()
    }
}

impl HttpArtworkFetcher {
    /// Builds an agent with a bounded timeout and the workspace TLS provider.
    pub fn new() -> Self {
        use ureq::tls::{TlsConfig, TlsProvider};
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .user_agent(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/141.0.0.0 Safari/537.36",
            )
            .timeout_global(Some(Duration::from_secs(8)))
            .timeout_connect(Some(Duration::from_secs(3)))
            // One shared pool across artwork workers: keep enough idle
            // connections per image host that parallel cover fetches reuse the
            // TLS connections instead of handshaking for every thumbnail.
            .max_idle_connections(16)
            .max_idle_connections_per_host(FETCH_WORKERS)
            // A cover is a few kilobytes: the default 128 KiB each way would
            // cost more per connection than all it ever carries.
            .input_buffer_size(16 * 1024)
            .output_buffer_size(4 * 1024)
            .max_idle_age(Duration::from_secs(90))
            .max_redirects(0)
            .build()
            .into();
        Self { agent }
    }
}

impl Default for HttpArtworkFetcher {
    fn default() -> Self {
        Self::new()
    }
}

/// Lazily builds the HTTPS stack only when the first remote artwork is fetched.
#[derive(Default)]
struct LazyHttpFetcher {
    inner: OnceLock<HttpArtworkFetcher>,
}

impl ArtworkFetcher for LazyHttpFetcher {
    fn fetch(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, ImageError> {
        self.inner.get_or_init(HttpArtworkFetcher::new).fetch(url, max_bytes)
    }
}

impl ArtworkFetcher for HttpArtworkFetcher {
    fn fetch(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, ImageError> {
        let mut response = self
            .agent
            .get(url)
            .header("Accept", "image/webp,image/png,image/jpeg,*/*;q=0.5")
            .call()
            .map_err(|error| ImageError::Http(error.to_string()))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(ImageError::Http(format!("HTTP {status}")));
        }
        let mut reader = response.body_mut().as_reader();
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8 * 1024];
        loop {
            let read =
                reader.read(&mut buffer).map_err(|error| ImageError::Http(error.to_string()))?;
            if read == 0 {
                break;
            }
            if bytes.len() + read > max_bytes {
                return Err(ImageError::TooLarge);
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        if bytes.is_empty() {
            return Err(ImageError::Http("empty response".to_owned()));
        }
        Ok(bytes)
    }
}

/// Host class for artwork failure logs (never the full address).
fn url_host_class(raw: &str) -> &'static str {
    let host = raw
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(raw)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host == "ytimg.com" || host.ends_with(".ytimg.com") {
        "ytimg"
    } else if host.contains("googleusercontent") {
        "googleusercontent"
    } else if host.contains("ggpht") {
        "ggpht"
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        "youtube"
    } else if host == "gstatic.com" || host.ends_with(".gstatic.com") {
        "gstatic"
    } else {
        "other"
    }
}

/// Image format sniffed from magic bytes for diagnostics.
fn image_format_from_bytes(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        "png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis")
    {
        "avif"
    } else {
        "unknown"
    }
}

fn failure_reason(error: &ImageError) -> &'static str {
    match error {
        ImageError::InvalidUrl(_) => "url_rejected",
        ImageError::Http(_) => "http_failed",
        ImageError::TooLarge => "too_large",
        ImageError::Decode(message) if message.starts_with("unsupported format") => {
            "unsupported_format"
        }
        ImageError::Decode(_) => "decode_failed",
        ImageError::Io(_) => "cache_io",
    }
}

fn artwork_failure_message(url: &str, format: &str, error: &ImageError) -> String {
    format!(
        "artwork failed: host={} format={} reason={}",
        url_host_class(url),
        format,
        failure_reason(error)
    )
}

fn log_artwork_failure(url: &str, format: &str, error: &ImageError) {
    ytm_log::warn!("{}", artwork_failure_message(url, format, error));
}

/// Memory all decodes running at once may plan to use together.
pub const DECODE_BUDGET_BYTES: u64 = 24 * 1024 * 1024;

/// Admits decodes while their planned memory fits [`DECODE_BUDGET_BYTES`], in
/// the order they asked, so that a large one is not passed over for ever. One
/// that is larger than the budget runs alone.
struct DecodeGate {
    /// Bytes admitted, the next ticket, and the ticket whose turn it is.
    state: Mutex<(u64, u64, u64)>,
    turn: Condvar,
}

static DECODE_GATE: DecodeGate = DecodeGate { state: Mutex::new((0, 0, 0)), turn: Condvar::new() };

struct Admitted<'a> {
    gate: &'a DecodeGate,
    bytes: u64,
}

impl DecodeGate {
    fn admit(&self, bytes: u64) -> Admitted<'_> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let ticket = state.1;
        state.1 += 1;
        while state.2 != ticket
            || (state.0 > 0 && state.0.saturating_add(bytes) > DECODE_BUDGET_BYTES)
        {
            state = self.turn.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        state.0 = state.0.saturating_add(bytes);
        state.2 += 1;
        self.turn.notify_all();
        Admitted { gate: self, bytes }
    }
}

impl Drop for Admitted<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.0 = state.0.saturating_sub(self.bytes);
        self.gate.turn.notify_all();
    }
}

/// What decoding a `source` picture down to `target` holds at its worst: the
/// picture and its cropped copy, the resize filter's float rows, and the result
/// twice (bytes, then pixels).
fn decode_cost(source: [u32; 2], target: [u32; 2]) -> u64 {
    let [w, h] = source.map(u64::from);
    let [tw, th] = target.map(u64::from);
    let picture = w.saturating_mul(h).saturating_mul(8);
    let rows = w.max(h).saturating_mul(tw.max(th)).saturating_mul(16);
    picture.saturating_add(rows).saturating_add(tw.saturating_mul(th).saturating_mul(8))
}

/// Decodes JPEG/PNG/WebP/GIF bytes with limits and downscales to fit `target`.
///
/// Animated WebP and GIF show their first frame only. The image is never
/// upscaled. Aspect ratio is preserved; the returned texture fits within
/// `target` on both sides.
pub fn decode_artwork(
    bytes: &[u8],
    target: [u32; 2],
    limits: &DecodeLimits,
) -> Result<ColorImage, ImageError> {
    limits.check_source_bytes(bytes.len())?;
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| ImageError::Decode(error.to_string()))?;
    match reader.format() {
        Some(
            image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::WebP
            | image::ImageFormat::Gif,
        ) => {}
        Some(image::ImageFormat::Avif) => {
            return Err(ImageError::Decode("unsupported format AVIF".to_owned()));
        }
        Some(other) => {
            return Err(ImageError::Decode(format!("unsupported format {other:?}")));
        }
        None => {
            let format = image_format_from_bytes(bytes);
            return Err(ImageError::Decode(format!("unrecognized image format ({format})")));
        }
    }
    let mut image_limits = image::Limits::default();
    image_limits.max_image_width = Some(limits.max_side);
    image_limits.max_image_height = Some(limits.max_side);
    image_limits.max_alloc = Some(limits.max_alloc_bytes.min(MAX_DECODE_ALLOC_BYTES));
    reader.limits(image_limits);
    // The header alone says how large it is. None of the decoders can scale
    // while decoding, so the whole picture is held until it is resized.
    let size = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|header| header.into_dimensions().ok());
    let _admitted = size.map(|(width, height)| {
        // One the limits refuse is refused by the decoder, at no cost.
        let cost = limits
            .check_dimensions(width, height)
            .map_or(0, |()| decode_cost([width, height], target));
        DECODE_GATE.admit(cost)
    });
    let decoded = reader.decode().map_err(|error| match error {
        image::ImageError::Limits(_) => ImageError::TooLarge,
        other => ImageError::Decode(other.to_string()),
    })?;
    let (width, height) = (decoded.width(), decoded.height());
    limits.check_dimensions(width, height)?;
    // Cut to the target's shape here, on whole source pixels: cut by the GPU,
    // a 16:9 picture in a square was sampled half a pixel off.
    let ([x, y, w, h], [target_w, target_h]) = fill_crop([width, height], target);
    // Each step frees the one before it: a large source is the bulk.
    let cropped = if [w, h] == [width, height] {
        decoded
    } else {
        let cropped = decoded.crop_imm(x, y, w, h);
        drop(decoded);
        cropped
    };
    let resized = if [w, h] == [target_w, target_h] {
        cropped
    } else {
        // Large covers keep the sharp Lanczos filter; thumbnails that already
        // come from a sized URL (or are downscaled hard) use the much cheaper
        // bilinear filter so many covers decode in a few milliseconds.
        let downscale = (w as f32 / target_w.max(1) as f32).max(h as f32 / target_h.max(1) as f32);
        let filter = if target_w.max(target_h) >= 512 || downscale <= 1.5 {
            image::imageops::FilterType::Lanczos3
        } else {
            image::imageops::FilterType::Triangle
        };
        let resized = cropped.resize_exact(target_w, target_h, filter);
        drop(cropped);
        resized
    };
    let rgba = resized.into_rgba8();
    let raw = rgba.into_raw();
    let pixels: Vec<Color32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| Color32::from_rgba_unmultiplied(pixel[0], pixel[1], pixel[2], pixel[3]))
        .collect();
    Ok(ColorImage::new([target_w as usize, target_h as usize], pixels))
}

/// The centred part of a `source` picture that has the shape of `target`, as
/// `[x, y, width, height]`, and the size to make of it: `target` itself, or the
/// part's own size where the source is smaller (never enlarged here).
fn fill_crop(source: [u32; 2], target: [u32; 2]) -> ([u32; 4], [u32; 2]) {
    let [width, height] = source.map(u64::from);
    let [tw, th] = target.map(|side| u64::from(side.max(1)));
    let (w, h) = if width * th >= height * tw {
        (((height * tw + th / 2) / th).clamp(1, width), height)
    } else {
        (width, ((width * th + tw / 2) / tw).clamp(1, height))
    };
    let crop = [(width - w) / 2, (height - h) / 2, w, h].map(|v| v as u32);
    let size = if w >= tw && h >= th { [tw as u32, th as u32] } else { [crop[2], crop[3]] };
    (crop, size)
}

/// Atomic, size-bounded on-disk artwork cache.
///
/// Raw downloaded payloads are kept keyed by the fetched (sized) URL; decoded
/// RGBA images are kept separately keyed by original URL and display size, so a
/// revisit can upload a texture without fetching or decoding again. Legacy
/// size-keyed PNG entries are still read or dropped.
#[derive(Debug)]
pub struct DiskCache {
    root: PathBuf,
    budget_bytes: u64,
    writes_since_prune: AtomicU64,
    bytes_since_prune: AtomicU64,
    /// Added to every read: tests stand in for a slow disk with it.
    read_delay: Duration,
}

const DECODED_MAGIC: &[u8; 8] = b"YTRGv1\0\0";
const DECODED_HEADER_BYTES: usize = 8 + 4 + 4 + 8;
const DECODED_PRUNE_BYTES: u64 = 8 * 1024 * 1024;

impl DiskCache {
    /// Creates a cache rooted at `root` with `budget_bytes` total file budget.
    pub fn new(root: impl Into<PathBuf>, budget_bytes: u64) -> Self {
        Self {
            root: root.into(),
            budget_bytes,
            writes_since_prune: AtomicU64::new(0),
            bytes_since_prune: AtomicU64::new(0),
            read_delay: Duration::ZERO,
        }
    }

    fn has_decoded(&self, key: &ArtworkKey) -> bool {
        std::thread::sleep(self.read_delay);
        self.decoded_path_for(key).exists()
    }

    /// The directory this cache writes to.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn legacy_path_for(&self, key: &ArtworkKey) -> PathBuf {
        let hash = key_hash(key);
        self.root.join(format!("{hash:016x}.png"))
    }

    fn decoded_path_for(&self, key: &ArtworkKey) -> PathBuf {
        let hash = key_hash(key);
        self.root.join(format!("{hash:016x}.rgba"))
    }

    fn raw_path_for(&self, url: &str) -> PathBuf {
        let hash = raw_key_hash(url);
        self.root.join(format!("{hash:016x}.img"))
    }

    /// Raw payload paths to try for `key`: the display-sized variant first, then
    /// the original URL (for servers that only serve the original, or a fallback
    /// fetch that succeeded there).
    fn raw_candidates_for(&self, key: &ArtworkKey) -> Vec<PathBuf> {
        let derived = self.raw_path_for(&fetch_url(&key.url, [key.width, key.height]));
        let original = self.raw_path_for(&key.url);
        if derived == original { vec![derived] } else { vec![derived, original] }
    }

    fn load_decoded(&self, key: &ArtworkKey) -> Option<ColorImage> {
        let path = self.decoded_path_for(key);
        if !path.exists() {
            return None;
        }
        let max_bytes = DECODED_HEADER_BYTES
            .saturating_add((MAX_TARGET_SIDE as usize) * (MAX_TARGET_SIDE as usize) * 4);
        let bytes = read_bounded_cache_file(&path, max_bytes);
        let parsed = bytes.as_deref().and_then(parse_decoded_image);
        if let Some((width, height, raw_len, pixels)) = parsed
            && (raw_len == 0 || self.raw_len_consistent(key, raw_len))
        {
            return Some(ColorImage::new([width as usize, height as usize], pixels));
        }
        let _ = fs::remove_file(&path);
        None
    }

    /// Whether any raw payload that exists for this key still has the byte
    /// length recorded when the decoded copy was written. A missing raw file
    /// (for example pruned) does not invalidate the decoded copy.
    fn raw_len_consistent(&self, key: &ArtworkKey, raw_len: u64) -> bool {
        for path in self.raw_candidates_for(key) {
            if let Ok(metadata) = fs::metadata(&path)
                && metadata.is_file()
                && metadata.len() != raw_len
            {
                return false;
            }
        }
        true
    }

    fn current_raw_len(&self, key: &ArtworkKey) -> u64 {
        for path in self.raw_candidates_for(key) {
            if let Ok(metadata) = fs::metadata(&path)
                && metadata.is_file()
            {
                return metadata.len();
            }
        }
        0
    }

    /// Loads a decoded or raw cached image at the requested display size.
    ///
    /// Corrupt or oversized cache files are removed so the fetch path can
    /// recover cleanly. Old `.png` entries remain readable until pruned.
    pub fn load(&self, key: &ArtworkKey, limits: &DecodeLimits) -> Option<ColorImage> {
        self.load_cached(key, limits).map(|(image, _)| image)
    }

    /// Like [`Self::load`], also saying whether the image came from the
    /// decode-ready cache (so it need not be rewritten after a decode).
    pub fn load_cached(
        &self,
        key: &ArtworkKey,
        limits: &DecodeLimits,
    ) -> Option<(ColorImage, bool)> {
        std::thread::sleep(self.read_delay);
        if let Some(image) = self.load_decoded(key) {
            return Some((image, true));
        }
        for raw_path in self.raw_candidates_for(key) {
            if raw_path.exists() {
                let decoded = read_bounded_cache_file(&raw_path, limits.max_source_bytes)
                    .filter(|bytes| bytes.len() as u64 <= self.budget_bytes)
                    .and_then(|bytes| decode_artwork(&bytes, [key.width, key.height], limits).ok());
                if let Some(image) = decoded {
                    return Some((image, false));
                }
                let _ = fs::remove_file(&raw_path);
            }
        }
        let legacy_path = self.legacy_path_for(key);
        if legacy_path.exists() {
            let decoded = read_bounded_cache_file(&legacy_path, limits.max_source_bytes)
                .and_then(|bytes| decode_artwork(&bytes, [key.width, key.height], limits).ok());
            if let Some(image) = decoded {
                return Some((image, false));
            }
            let _ = fs::remove_file(&legacy_path);
        }
        None
    }

    fn maybe_prune(&self, written: usize) {
        let writes = self.writes_since_prune.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes =
            self.bytes_since_prune.fetch_add(written as u64, Ordering::Relaxed) + written as u64;
        if writes % 16 == 0 || bytes >= DECODED_PRUNE_BYTES {
            self.writes_since_prune.store(0, Ordering::Relaxed);
            self.bytes_since_prune.store(0, Ordering::Relaxed);
            self.prune();
        }
    }

    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> Result<(), ImageError> {
        fs::create_dir_all(&self.root).map_err(|error| ImageError::Io(error.to_string()))?;
        let temp = self.root.join(format!(
            ".{}.{}.{}.part",
            path.file_stem().and_then(|stem| stem.to_str()).unwrap_or("art"),
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&temp, bytes).map_err(|error| ImageError::Io(error.to_string()))?;
        fs::rename(&temp, path).map_err(|error| {
            let _ = fs::remove_file(&temp);
            ImageError::Io(error.to_string())
        })?;
        self.maybe_prune(bytes.len());
        Ok(())
    }

    /// Stores the original downloaded image bytes atomically, bounded by the
    /// disk budget; decoding happens on read at the display size.
    pub fn store_raw(&self, url: &str, bytes: &[u8]) -> Result<(), ImageError> {
        if bytes.is_empty() {
            return Err(ImageError::Decode("empty payload".to_owned()));
        }
        if bytes.len() as u64 > self.budget_bytes {
            return Err(ImageError::TooLarge);
        }
        let path = self.raw_path_for(url);
        self.write_atomic(&path, bytes)
    }

    /// Stores an already decoded RGBA texture for `key`, so the next visit can
    /// upload it without decoding the raw payload again.
    pub fn store_decoded(&self, key: &ArtworkKey, image: &ColorImage) -> Result<(), ImageError> {
        let [width, height] = image.resolution();
        if width == 0
            || height == 0
            || width > MAX_TARGET_SIDE as usize
            || height > MAX_TARGET_SIDE as usize
        {
            return Err(ImageError::TooLarge);
        }
        let raw_len = self.current_raw_len(key);
        let mut bytes = Vec::with_capacity(DECODED_HEADER_BYTES + width * height * 4);
        bytes.extend_from_slice(DECODED_MAGIC);
        bytes.extend_from_slice(&(width as u32).to_le_bytes());
        bytes.extend_from_slice(&(height as u32).to_le_bytes());
        bytes.extend_from_slice(&raw_len.to_le_bytes());
        for pixel in image.pixels() {
            bytes.extend_from_slice(&pixel.to_array());
        }
        if bytes.len() as u64 > self.budget_bytes {
            return Err(ImageError::TooLarge);
        }
        let path = self.decoded_path_for(key);
        self.write_atomic(&path, &bytes)
    }

    /// Removes the least-recently-modified files until within budget.
    pub fn prune(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
            let extension = path.extension().and_then(|ext| ext.to_str());
            if !matches!(extension, Some("img" | "png" | "rgba")) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let len = metadata.len();
            let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
            total = total.saturating_add(len);
            files.push((path, len, modified));
        }
        if total <= self.budget_bytes {
            return;
        }
        files.sort_by_key(|(_, _, modified)| *modified);
        let target = self.budget_bytes.saturating_mul(9) / 10;
        for (path, len, _) in files {
            if total <= target {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}

fn parse_decoded_image(bytes: &[u8]) -> Option<(u32, u32, u64, Vec<Color32>)> {
    if bytes.len() < DECODED_HEADER_BYTES || &bytes[..8] != DECODED_MAGIC {
        return None;
    }
    let width = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    let raw_len = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
    if width == 0 || height == 0 || width > MAX_TARGET_SIDE || height > MAX_TARGET_SIDE {
        return None;
    }
    let pixels_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if bytes.len() != DECODED_HEADER_BYTES + pixels_len {
        return None;
    }
    let pixels: Vec<Color32> = bytes[DECODED_HEADER_BYTES..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| Color32::from_rgba_premultiplied(pixel[0], pixel[1], pixel[2], pixel[3]))
        .collect();
    Some((width, height, raw_len, pixels))
}

fn read_bounded_cache_file(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes as u64 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= max_bytes).then_some(bytes)
}

/// What the UI should draw for one artwork request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkState {
    /// The image is being fetched/decoded (or queued).
    Loading,
    /// The decoded texture is ready.
    Ready {
        /// Texture id to paint.
        id: TextureId,
        /// Uploaded width in pixels.
        width: u32,
        /// Uploaded height in pixels.
        height: u32,
    },
    /// The URL was rejected or the fetch/decode failed.
    Failed,
}

/// Counters useful for tests and the memory read-back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArtworkStats {
    /// Bytes held in the decoded-texture LRU.
    pub memory_bytes: usize,
    /// Number of textures in the LRU.
    pub entries: usize,
    /// Requests currently queued/in flight.
    pub pending: usize,
    /// Failed keys remembered for this session.
    pub failed: usize,
    /// Successfully decoded and uploaded textures.
    pub decoded: u64,
    /// Failed requests (invalid URLs are not counted as fetches).
    pub errors: u64,
    /// Image decodes performed by workers (fetches and cache reads).
    pub decodes: u64,
    /// Requests served from the raw/legacy disk cache.
    pub cache_hits: u64,
    /// Raw downloaded image payloads written to disk after UI delivery.
    pub cache_writes: u64,
    /// Queued or in-flight requests cancelled as superseded/scrolled away.
    pub cancelled: u64,
    /// Fallback cover textures drawn once into the cache.
    pub cover_draws: u64,
    /// Prefetch requests enqueued ahead of widgets.
    pub prefetch_enqueued: u64,
}

struct TextureEntry {
    handle: TextureHandle,
    width: u32,
    height: u32,
    bytes: usize,
    last_used: u64,
    /// The egui pass that last drew it.
    pass: u64,
    /// Was on screen when the window was hidden: stays while it is.
    kept: bool,
}

/// Whether a decoded texture of `width` x `height` can stand in for `target`
/// without noticeable softness (same or up to 1.5x larger per side).
fn size_covers(width: u32, height: u32, target: [u32; 2]) -> bool {
    width >= target[0]
        && height >= target[1]
        && width <= target[0].saturating_mul(3) / 2 + 2
        && height <= target[1].saturating_mul(3) / 2 + 2
}

struct MemoryCache {
    entries: HashMap<ArtworkKey, TextureEntry>,
    order: VecDeque<(ArtworkKey, u64)>,
    bytes: usize,
    budget: usize,
    clock: u64,
    /// The egui pass now running; 0 before the first.
    pass: u64,
}

impl MemoryCache {
    fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            budget,
            clock: 0,
            pass: 0,
        }
    }

    fn get(&mut self, key: &ArtworkKey) -> Option<(TextureId, u32, u32)> {
        self.clock = self.clock.wrapping_add(1);
        let (clock, pass) = (self.clock, self.pass);
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_used = clock;
            entry.pass = pass;
            let result = (entry.handle.id(), entry.width, entry.height);
            self.order.push_back((key.clone(), clock));
            self.compact();
            return Some(result);
        }
        None
    }

    fn best_for_url(&mut self, url: &str) -> Option<(TextureId, u32, u32)> {
        let key = self
            .entries
            .iter()
            .filter(|(key, _)| key.url == url)
            .max_by_key(|(_, entry)| u64::from(entry.width) * u64::from(entry.height))
            .map(|(key, _)| key.clone())?;
        self.get(&key)
    }

    /// The smallest cached texture of `url` that covers `target` closely enough
    /// (at most 1.5x larger per side), so a prefetched cover can stand in for
    /// the exact widget size without another decode.
    fn best_covering(&mut self, url: &str, target: [u32; 2]) -> Option<(TextureId, u32, u32)> {
        let key = self
            .entries
            .iter()
            .filter(|(key, entry)| key.url == url && size_covers(entry.width, entry.height, target))
            .min_by_key(|(_, entry)| u64::from(entry.width) * u64::from(entry.height))
            .map(|(key, _)| key.clone())?;
        self.get(&key)
    }

    fn compact(&mut self) {
        if self.order.len() > self.entries.len().saturating_mul(4).saturating_add(64) {
            let mut live: Vec<(ArtworkKey, u64)> =
                self.entries.iter().map(|(key, entry)| (key.clone(), entry.last_used)).collect();
            live.sort_by_key(|(_, stamp)| *stamp);
            self.order = live.into();
        }
    }

    fn insert(&mut self, key: ArtworkKey, handle: TextureHandle, width: u32, height: u32) {
        let bytes =
            (width as usize).saturating_mul(height as usize).saturating_mul(4).saturating_add(128);
        // Only a hidden store keeps nothing. A picture larger than the budget
        // is still shown: dropping it would ask for it again for ever.
        if self.budget == HIDDEN_MEMORY_BUDGET_BYTES {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key.clone(),
            TextureEntry {
                handle,
                width,
                height,
                bytes,
                last_used: clock,
                pass: self.pass,
                kept: false,
            },
        );
        self.order.push_back((key, clock));
        self.evict();
    }

    /// Drops all but what the last frames drew, newest first, within
    /// [`KEPT_HIDDEN_BYTES`], and lets nothing new in.
    fn hide(&mut self) {
        let last = self.entries.values().map(|entry| entry.pass).max().unwrap_or(0);
        let mut shown: Vec<_> = self
            .entries
            .values_mut()
            .filter_map(|entry| {
                entry.kept = false;
                (entry.pass + 1 >= last).then_some(entry)
            })
            .collect();
        shown.sort_by_key(|entry| std::cmp::Reverse(entry.last_used));
        let mut total = 0usize;
        for entry in shown {
            total = total.saturating_add(entry.bytes);
            entry.kept = total <= KEPT_HIDDEN_BYTES;
        }
        self.budget = HIDDEN_MEMORY_BUDGET_BYTES;
        self.evict();
    }

    fn evict(&mut self) {
        if self.budget == HIDDEN_MEMORY_BUDGET_BYTES {
            self.entries.retain(|_, entry| entry.kept);
            self.bytes = self.entries.values().map(|entry| entry.bytes).sum();
            self.compact();
            return;
        }
        while self.bytes > self.budget {
            let Some((key, stamp)) = self.order.pop_front() else {
                break;
            };
            // Drawn in this pass or the one before: dropping it would only
            // fetch it again at once, and push out another. What is on screen
            // may exceed the budget until it scrolls away.
            let on_screen = self.entries.get(&key).is_some_and(|entry| {
                entry.last_used == stamp && self.pass != 0 && entry.pass + 1 >= self.pass
            });
            if on_screen {
                self.order.push_front((key, stamp));
                break;
            }
            if self.entries.get(&key).is_some_and(|entry| entry.last_used == stamp)
                && let Some(entry) = self.entries.remove(&key)
            {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
            }
        }
        self.compact();
    }

    fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
        // A new budget applies to everything; what is still drawn comes back
        // once.
        let pass = std::mem::take(&mut self.pass);
        self.evict();
        self.pass = pass;
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

/// Who wants a job first: lower runs first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    class: u8,
    /// For covers on screen: the later the pass that drew one, the lower.
    age: u64,
    /// Order of asking, which is the order of drawing.
    seq: u64,
}

/// Which jobs a worker takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// Everything, by rank: the decoders.
    Any,
    /// Never look-ahead: a thread kept for the screen.
    Screen,
    /// Look-ahead first. A fast scroll's rows are gone before their bytes
    /// arrive, so the rows it is about to reach cannot wait behind them.
    Ahead,
}

const ON_SCREEN: u8 = 0;
const PREFETCH: u8 = 1;
const AHEAD: u8 = 2;

#[derive(Debug, Clone)]
struct Job {
    key: ArtworkKey,
    /// Display-sized URL to request first.
    url: String,
    /// Original URL retried if a derived variant fails with an HTTP status.
    fallback_url: Option<String>,
    target: [u32; 2],
    cancel: Arc<AtomicBool>,
    queued: Instant,
    rank: Rank,
    /// What the host sent, and the address that sent it.
    payload: Option<(Vec<u8>, String)>,
}

struct JobResult {
    done: Instant,
    key: ArtworkKey,
    cancel: Arc<AtomicBool>,
    outcome: Outcome,
}

/// What a worker has to say about a job.
enum Outcome {
    Image(ColorImage),
    Failed(ImageError),
    /// Not on disk: gone to the host.
    Missed,
    /// Look-ahead found it on disk already.
    OnDisk,
}

struct JobQueue {
    queue: Mutex<Vec<Job>>,
    available: Condvar,
    closed: AtomicBool,
}

impl JobQueue {
    fn new() -> Self {
        Self {
            queue: Mutex::new(Vec::new()),
            available: Condvar::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn push(&self, job: Job) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push(job);
            // Not every worker takes every class, so all are told.
            self.available.notify_all();
        }
    }

    fn rerank(&self, key: &ArtworkKey, rank: Rank) {
        if let Ok(mut queue) = self.queue.lock()
            && let Some(job) = queue.iter_mut().find(|job| &job.key == key)
        {
            job.rank = rank;
        }
    }

    /// Removes a queued job. With `keep_fetched`, one whose bytes already
    /// arrived stays: dropping it would mean fetching them again.
    fn remove_queued(&self, key: &ArtworkKey, keep_fetched: bool) -> bool {
        let Ok(mut queue) = self.queue.lock() else {
            return false;
        };
        let Some(index) = queue
            .iter()
            .position(|job| &job.key == key && !(keep_fetched && job.payload.is_some()))
        else {
            return false;
        };
        queue.remove(index);
        true
    }

    /// The most wanted job `lane` takes, waiting for one.
    fn pop(&self, lane: Lane) -> Option<Job> {
        let mut queue = self.queue.lock().ok()?;
        loop {
            // A cancelled job with bytes in hand still goes to the disk cache.
            queue.retain(|job| job.payload.is_some() || !job.cancel.load(Ordering::SeqCst));
            let next = queue
                .iter()
                .enumerate()
                .filter(|(_, job)| lane != Lane::Screen || job.rank.class != AHEAD)
                .min_by_key(|(_, job)| (lane == Lane::Ahead && job.rank.class != AHEAD, job.rank))
                .map(|(index, _)| index);
            if let Some(index) = next {
                return Some(queue.remove(index));
            }
            if self.closed.load(Ordering::SeqCst) {
                return None;
            }
            queue = self.available.wait(queue).ok()?;
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.available.notify_all();
    }
}

/// Where covers spent their time, summed over all jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArtworkTimings {
    /// Queued, waiting for a worker.
    pub queue: Duration,
    /// Reading the disk cache.
    pub disk: Duration,
    /// Fetching from the image host.
    pub network: Duration,
    /// Decoding and resizing.
    pub decode: Duration,
    /// Decoded, waiting for the UI thread to upload.
    pub upload_wait: Duration,
}

#[derive(Default)]
struct ArtworkMetrics {
    queue_ns: AtomicU64,
    disk_ns: AtomicU64,
    network_ns: AtomicU64,
    decode_ns: AtomicU64,
    upload_wait_ns: AtomicU64,
    decodes: AtomicU64,
    cache_hits: AtomicU64,
    cache_writes: AtomicU64,
    cancelled: AtomicU64,
    prefetch_enqueued: AtomicU64,
}

struct PendingRequest {
    cancel: Arc<AtomicBool>,
    prefetch: bool,
    /// Wanted only on disk, for when it scrolls into view.
    ahead: bool,
    /// The list that looked ahead for it.
    group: u64,
    /// The window and pass that last drew it.
    drawn: (egui::ViewportId, u64),
}

struct WorkerShared {
    /// Disk reads and decodes.
    cpu: Arc<JobQueue>,
    /// Fetches.
    net: Arc<JobQueue>,
    results: Mutex<Sender<JobResult>>,
    fetcher: Arc<dyn ArtworkFetcher>,
    disk: Option<Arc<DiskCache>>,
    limits: DecodeLimits,
    wake: Arc<Mutex<Option<Context>>>,
    wake_armed: Arc<AtomicBool>,
    metrics: Arc<ArtworkMetrics>,
}

fn cpu_loop(shared: Arc<WorkerShared>) {
    // Decoding must not take the core the window thread wants.
    ytm_os::lower_thread_priority();
    while let Some(job) = shared.cpu.pop(Lane::Any) {
        add_since(&shared.metrics.queue_ns, job.queued);
        match job.payload {
            Some(_) => decode_job(job, &shared),
            None => disk_job(job, &shared),
        }
    }
}

fn net_loop(shared: Arc<WorkerShared>, lane: Lane) {
    while let Some(mut job) = shared.net.pop(lane) {
        add_since(&shared.metrics.queue_ns, job.queued);
        let started = Instant::now();
        let fetched = fetch_job_bytes(&job, &shared);
        add_since(&shared.metrics.network_ns, started);
        match fetched {
            Ok(fetched) => {
                job.payload = Some(fetched);
                job.queued = Instant::now();
                shared.cpu.push(job);
            }
            Err(error) => {
                if !job.cancel.load(Ordering::SeqCst) {
                    log_artwork_failure(&job.url, "unknown", &error);
                    send_result(&shared, &job, Outcome::Failed(error));
                }
            }
        }
    }
}

fn send_result(shared: &WorkerShared, job: &Job, outcome: Outcome) {
    let sent = shared.results.lock().ok().is_some_and(|sender| {
        sender
            .send(JobResult {
                done: Instant::now(),
                key: job.key.clone(),
                cancel: Arc::clone(&job.cancel),
                outcome,
            })
            .is_ok()
    });
    if sent {
        wake_ui(&shared.wake, &shared.wake_armed);
    }
}

/// Serves a job from the disk cache, or hands it on to be fetched. All file
/// access is here and in [`decode_job`], never on the UI thread.
fn disk_job(mut job: Job, shared: &WorkerShared) {
    let started = Instant::now();
    if job.rank.class == AHEAD
        && let Some(disk) = &shared.disk
        && disk.has_decoded(&job.key)
    {
        send_result(shared, &job, Outcome::OnDisk);
        return;
    }
    let cached = shared.disk.as_ref().and_then(|disk| disk.load_cached(&job.key, &shared.limits));
    add_since(&shared.metrics.disk_ns, started);
    let Some((image, already_decoded)) = cached else {
        // A widget may be waiting to hear that there is nothing to wait for.
        if job.rank.class == ON_SCREEN {
            send_result(shared, &job, Outcome::Missed);
        }
        job.queued = Instant::now();
        shared.net.push(job);
        return;
    };
    shared.metrics.decodes.fetch_add(1, Ordering::Relaxed);
    shared.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
    let write = (!already_decoded).then(|| image.clone());
    send_result(shared, &job, Outcome::Image(image));
    if let Some(image) = write
        && let Some(disk) = &shared.disk
    {
        let _ = disk.store_decoded(&job.key, &image);
    }
}

/// Decodes what was fetched, shows it, then writes both cache copies.
fn decode_job(mut job: Job, shared: &WorkerShared) {
    let Some((bytes, used_url)) = job.payload.take() else {
        return;
    };
    let store_raw = |disk: &DiskCache| {
        if disk.store_raw(&used_url, &bytes).is_ok() {
            shared.metrics.cache_writes.fetch_add(1, Ordering::Relaxed);
        }
    };
    if job.cancel.load(Ordering::SeqCst) {
        // Paid for: keep it, so that it is never asked for again.
        if let Some(disk) = &shared.disk {
            store_raw(disk);
        }
        return;
    }
    shared.metrics.decodes.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    let decoded = decode_artwork(&bytes, job.target, &shared.limits);
    add_since(&shared.metrics.decode_ns, started);
    let image = match decoded {
        Ok(image) => image,
        Err(error) => {
            log_artwork_failure(&job.url, image_format_from_bytes(&bytes), &error);
            send_result(shared, &job, Outcome::Failed(error));
            return;
        }
    };
    let write = |image: &ColorImage| {
        if let Some(disk) = &shared.disk {
            store_raw(disk);
            let _ = disk.store_decoded(&job.key, image);
        }
    };
    // Look-ahead is only wanted on disk: done means written, or a widget
    // asking in between would find nothing and ask the host again.
    if job.rank.class == AHEAD {
        write(&image);
        send_result(shared, &job, Outcome::Image(image));
    } else {
        let copy = shared.disk.as_ref().map(|_| image.clone());
        send_result(shared, &job, Outcome::Image(image));
        if let Some(copy) = copy {
            write(&copy);
        }
    }
}

fn add_since(total: &AtomicU64, since: Instant) {
    let ns = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
    total.fetch_add(ns, Ordering::Relaxed);
}

fn wake_ui(wake: &Arc<Mutex<Option<Context>>>, armed: &Arc<AtomicBool>) {
    if !armed.swap(true, Ordering::SeqCst)
        && let Some(ctx) = wake.lock().ok().and_then(|guard| guard.clone())
    {
        ctx.request_repaint();
    }
}

fn should_try_fallback(error: &ImageError) -> bool {
    matches!(error, ImageError::Http(message) if message.starts_with("HTTP "))
}

fn fetch_job_bytes(job: &Job, shared: &WorkerShared) -> Result<(Vec<u8>, String), ImageError> {
    match shared.fetcher.fetch(&job.url, shared.limits.max_source_bytes) {
        Ok(bytes) => Ok((bytes, job.url.clone())),
        Err(error) => {
            let fallback = job.fallback_url.as_deref().filter(|original| *original != job.url);
            if let Some(original) = fallback
                && should_try_fallback(&error)
                && !job.cancel.load(Ordering::SeqCst)
            {
                return shared
                    .fetcher
                    .fetch(original, shared.limits.max_source_bytes)
                    .map(|bytes| (bytes, original.to_owned()));
            }
            Err(error)
        }
    }
}

struct WorkerPool {
    cpu: Arc<JobQueue>,
    net: Arc<JobQueue>,
    results: Receiver<JobResult>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

/// Off-thread artwork cache and request coordinator.
///
/// Construct one per UI (for example in the pages state) and call
/// [`ArtworkStore::texture`] only for artwork that is visible this frame.
pub struct ArtworkStore {
    workers: Option<WorkerPool>,
    memory: MemoryCache,
    pending: HashMap<ArtworkKey, PendingRequest>,
    pending_order: VecDeque<ArtworkKey>,
    failed: HashMap<ArtworkKey, ImageError>,
    fetcher: Arc<dyn ArtworkFetcher>,
    disk: Option<Arc<DiskCache>>,
    limits: DecodeLimits,
    /// Set by [`Self::set_worker_count`], for the decoders.
    worker_count: Option<usize>,
    fetch_workers: usize,
    /// Keys look-ahead has seen on disk, so a scroll frame does not look again.
    on_disk: std::collections::HashSet<u64>,
    seq: u64,
    /// Decoded, waiting for their turn to upload.
    ready: VecDeque<JobResult>,
    /// Finished results may upload this many a pass; grows while frames keep up.
    upload_cap: usize,
    /// Bytes uploaded in the pass of `uploads`.
    uploaded_bytes: usize,
    /// UI-thread time artwork has taken in one pass.
    spent: (u64, Duration),
    /// When the pass now running began.
    pass_began: Option<(u64, Instant)>,
    wake: Arc<Mutex<Option<Context>>>,
    wake_armed: Arc<AtomicBool>,
    metrics: Arc<ArtworkMetrics>,
    decoded: u64,
    errors: u64,
    cover_draws: u64,
    last_error: Option<String>,
    /// Pass number and textures uploaded in it, for [`UPLOADS_PER_PASS`].
    uploads: (u64, usize),
    /// While offline, prefetch is skipped/cancelled; on-demand requests still
    /// check the disk cache first.
    offline: bool,
}

/// All the UI thread spends on artwork in one pass: waiting for a worker's
/// disk read, taking results over and handing textures to egui. What does not
/// fit shows in a later frame.
const FRAME_BUDGET: Duration = Duration::from_millis(1);
/// A pass that follows one with uploads later than this was held up by them.
const SLOW_PASS: Duration = Duration::from_millis(30);
/// One following sooner than this kept up.
const KEPT_UP: Duration = Duration::from_millis(21);
/// Most results uploaded in a pass, and their pixels, once frames keep up.
const MAX_UPLOADS_PER_PASS: usize = 8;
const UPLOAD_BYTES: usize = 1024 * 1024;

/// Most finished images turned into textures in one pass at first, so a page of pictures
/// arriving at once does not stall a scrolling frame. Uploads happen only while
/// drawing (never from prefetch before the first paint).
const UPLOADS_PER_PASS: usize = 2;

impl std::fmt::Debug for ArtworkStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtworkStore")
            .field("memory_bytes", &self.memory.bytes)
            .field("entries", &self.memory.entries.len())
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl Default for ArtworkStore {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerPool {
    fn rerank(&self, key: &ArtworkKey, rank: Rank) {
        self.cpu.rerank(key, rank);
        self.net.rerank(key, rank);
    }

    fn remove_queued(&self, key: &ArtworkKey, keep_fetched: bool) -> bool {
        self.cpu.remove_queued(key, keep_fetched) || self.net.remove_queued(key, keep_fetched)
    }

    fn close(&self) {
        self.cpu.close();
        self.net.close();
    }
}

impl ArtworkStore {
    /// Creates a store with the default memory budget, disk cache and
    /// the workspace HTTPS fetcher.
    pub fn new() -> Self {
        Self::with_fetcher(Arc::new(LazyHttpFetcher::default()), default_cache_dir())
    }

    /// Creates a store with a custom fetcher (for tests or a platform transport)
    /// and optional disk-cache directory.
    pub fn with_fetcher(fetcher: Arc<dyn ArtworkFetcher>, disk_root: Option<PathBuf>) -> Self {
        Self {
            workers: None,
            memory: MemoryCache::new(MEMORY_BUDGET_BYTES),
            pending: HashMap::new(),
            pending_order: VecDeque::new(),
            failed: HashMap::new(),
            fetcher,
            disk: disk_root.map(|root| Arc::new(DiskCache::new(root, DISK_BUDGET_BYTES))),
            limits: DecodeLimits::default(),
            worker_count: None,
            fetch_workers: FETCH_WORKERS,
            on_disk: Default::default(),
            seq: 0,
            ready: VecDeque::new(),
            upload_cap: UPLOADS_PER_PASS,
            uploaded_bytes: 0,
            spent: (0, Duration::ZERO),
            pass_began: None,
            wake: Arc::new(Mutex::new(None)),
            wake_armed: Arc::new(AtomicBool::new(false)),
            metrics: Arc::new(ArtworkMetrics::default()),
            decoded: 0,
            errors: 0,
            cover_draws: 0,
            last_error: None,
            uploads: (0, 0),
            offline: false,
        }
    }

    /// Overrides the worker count before the first request.
    pub fn set_worker_count(&mut self, count: usize) {
        self.worker_count = Some(count.clamp(1, MAX_DECODE_WORKERS));
        self.fetch_workers = count.clamp(1, MAX_FETCH_WORKERS);
    }

    /// Overrides the number of fetch threads before the first request.
    pub fn set_fetch_workers(&mut self, count: usize) {
        self.fetch_workers = count.clamp(1, MAX_FETCH_WORKERS);
    }

    /// Makes every disk-cache read this much slower (tests and benchmarks).
    #[doc(hidden)]
    pub fn set_disk_read_delay(&mut self, delay: Duration) {
        if let Some(disk) = self.disk.as_mut().and_then(Arc::get_mut) {
            disk.read_delay = delay;
        }
    }

    /// The most UI-thread time one pass has been charged, for tests.
    #[cfg(test)]
    fn spent_this_pass(&self) -> Duration {
        self.spent.1
    }

    /// Overrides decode limits before the first request.
    pub fn set_decode_limits(&mut self, limits: DecodeLimits) {
        self.limits = limits;
    }

    /// Returns the current memory/disk/request counters.
    pub fn stats(&self) -> ArtworkStats {
        ArtworkStats {
            memory_bytes: self.memory.bytes,
            entries: self.memory.entries.len(),
            pending: self.pending.len(),
            failed: self.failed.len(),
            decoded: self.decoded,
            errors: self.errors,
            decodes: self.metrics.decodes.load(Ordering::Relaxed),
            cache_hits: self.metrics.cache_hits.load(Ordering::Relaxed),
            cache_writes: self.metrics.cache_writes.load(Ordering::Relaxed),
            cancelled: self.metrics.cancelled.load(Ordering::Relaxed),
            cover_draws: self.cover_draws,
            prefetch_enqueued: self.metrics.prefetch_enqueued.load(Ordering::Relaxed),
        }
    }

    /// Time spent per stage since the store was made.
    pub fn timings(&self) -> ArtworkTimings {
        let get = |ns: &AtomicU64| Duration::from_nanos(ns.load(Ordering::Relaxed));
        ArtworkTimings {
            queue: get(&self.metrics.queue_ns),
            disk: get(&self.metrics.disk_ns),
            network: get(&self.metrics.network_ns),
            decode: get(&self.metrics.decode_ns),
            upload_wait: get(&self.metrics.upload_wait_ns),
        }
    }

    /// The most recent failure message, if any (safe for logs/diagnostics).
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Clears the remembered failure for `url` so the next call retries it.
    pub fn retry_url(&mut self, url: &str) {
        let url = url.trim();
        self.failed.retain(|key, _| key.url != url);
    }

    /// Drops all uploaded textures from memory (the disk cache remains).
    pub fn clear_memory(&mut self) {
        self.memory.clear();
    }

    /// Sets the decoded-texture cache budget and evicts older entries now.
    pub fn set_memory_budget(&mut self, bytes: usize) {
        self.memory.set_budget(bytes);
    }

    /// Sets the decoded-texture cache budget from the window size.
    pub fn set_memory_budget_for_window(&mut self, width: u32, height: u32) {
        self.set_memory_budget(memory_budget_for_window(width, height));
    }

    /// Sets the budget from window size and hidden/minimized state (0 when hidden).
    pub fn set_memory_budget_for_window_state(
        &mut self,
        width: u32,
        height: u32,
        hidden_or_minimized: bool,
    ) {
        self.set_memory_budget(memory_budget_for_window_state(width, height, hidden_or_minimized));
    }

    /// Current decoded-texture cache budget in bytes.
    pub fn memory_budget(&self) -> usize {
        self.memory.budget
    }

    /// Releases every texture, pending request, worker thread and failure
    /// record. Called when the window is minimized or hidden to the tray; the
    /// pool and disk cache rebuild lazily when the window is shown again.
    pub fn release_resources(&mut self) {
        self.clear_memory();
        self.memory.set_budget(HIDDEN_MEMORY_BUDGET_BYTES);
        self.stop_loading();
    }

    /// For a hidden window whose device lives on: as
    /// [`Self::release_resources`], but the covers on screen stay, so that the
    /// first frame shown again has no placeholder it did not have.
    pub fn release_hidden(&mut self) {
        self.memory.hide();
        self.stop_loading();
    }

    fn stop_loading(&mut self) {
        self.failed.clear();
        for request in self.pending.values() {
            request.cancel.store(true, Ordering::SeqCst);
        }
        self.pending.clear();
        self.ready.clear();
        self.pending_order.clear();
        self.last_error = None;
        if let Some(pool) = self.workers.take() {
            pool.close();
            // Workers may be in an 8 s HTTP timeout; do not block the UI.
            drop(pool.handles);
        }
    }

    /// Marks the app offline or online. While offline, new prefetch work is
    /// skipped and queued/in-flight prefetch jobs are cancelled; on-demand
    /// artwork still loads from the disk cache and retries the network only if
    /// a visible widget asks for it.
    pub fn set_offline(&mut self, offline: bool) {
        if offline && !self.offline {
            self.offline = true;
            self.cancel_prefetch();
        } else {
            self.offline = offline;
        }
    }

    /// Whether prefetch is currently suppressed because the app is offline.
    pub fn is_offline(&self) -> bool {
        self.offline
    }

    /// Cancels queued and in-flight prefetch requests (visible requests stay).
    pub fn cancel_prefetch(&mut self) -> usize {
        let keys: Vec<ArtworkKey> = self
            .pending
            .iter()
            .filter(|(_, request)| request.prefetch)
            .map(|(key, _)| key.clone())
            .collect();
        if keys.is_empty() {
            return 0;
        }
        for key in &keys {
            if let Some(pool) = &self.workers {
                let _ = pool.remove_queued(key, false);
            }
            if let Some(request) = self.pending.remove(key) {
                request.cancel.store(true, Ordering::SeqCst);
            }
        }
        self.pending_order.retain(|key| !keys.contains(key));
        self.metrics.cancelled.fetch_add(keys.len() as u64, Ordering::Relaxed);
        keys.len()
    }

    /// Eagerly queues artwork that the current page/sidebar is about to draw.
    ///
    /// This only queues work: it never drains worker results or uploads
    /// textures, so it is safe to call before a frame is painted. Requests are
    /// bounded, deduplicated, queued behind visible widgets and skipped when
    /// offline or hidden. Invalid URLs are ignored. Returns how many jobs were
    /// newly queued.
    pub fn prefetch(&mut self, ctx: &Context, requests: &[ArtworkRequest]) -> usize {
        self.queue_unseen(ctx, requests, None)
    }

    /// Like [`Self::prefetch`] for covers a scroll is about to reach: they are
    /// only brought into the disk cache, behind all other work, and take no
    /// memory or upload until a widget draws them. `group` names the list
    /// asking: its newest request replaces its older ones.
    pub fn prefetch_ahead(
        &mut self,
        ctx: &Context,
        group: u64,
        requests: &[ArtworkRequest],
    ) -> usize {
        if self.disk.is_none() {
            return 0;
        }
        self.reorder_ahead(group, requests);
        self.queue_unseen(ctx, requests, Some(group))
    }

    /// Makes queued look-ahead follow the latest request: its order is the new
    /// order of fetching, and what it no longer names is dropped.
    fn reorder_ahead(&mut self, group: u64, requests: &[ArtworkRequest]) {
        let Some(pool) = &self.workers else {
            return;
        };
        let wanted: HashMap<&str, usize> =
            requests.iter().enumerate().map(|(at, request)| (request.url.trim(), at)).collect();
        let mut kept = Vec::new();
        let mut gone = Vec::new();
        for (key, request) in &self.pending {
            if !request.ahead || request.group != group {
                continue;
            }
            match wanted.get(key.url.as_str()) {
                Some(at) => kept.push((*at, key.clone())),
                None if pool.remove_queued(key, true) => gone.push(key.clone()),
                None => {}
            }
        }
        kept.sort_by_key(|(at, _)| *at);
        for (_, key) in kept {
            self.seq += 1;
            pool.rerank(&key, Rank { class: AHEAD, age: 0, seq: self.seq });
        }
        for key in &gone {
            if let Some(request) = self.pending.remove(key) {
                request.cancel.store(true, Ordering::SeqCst);
                self.metrics.cancelled.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.pending_order.retain(|key| !gone.contains(key));
    }

    fn queue_unseen(
        &mut self,
        ctx: &Context,
        requests: &[ArtworkRequest],
        group: Option<u64>,
    ) -> usize {
        let ahead = group.is_some();
        let pass = ctx.cumulative_pass_nr();
        if self.offline || self.memory.budget == HIDDEN_MEMORY_BUDGET_BYTES {
            return 0;
        }
        let mut enqueued = 0usize;
        for request in requests.iter().take(MAX_PREFETCH_BATCH) {
            let started = Instant::now();
            let Ok(allowed) = validate_artwork_url(&request.url) else {
                continue;
            };
            let target = target_pixels(request.size, ctx.pixels_per_point());
            let key = ArtworkKey::new(allowed.url.clone(), target);
            if self.failed.contains_key(&key) || self.pending.contains_key(&key) {
                continue;
            }
            if self.memory.best_covering(&allowed.url, target).is_some() {
                continue;
            }
            if ahead && self.on_disk.contains(&key_hash(&key)) {
                continue;
            }
            if self.pending.len() >= MAX_PENDING_JOBS && (ahead || !self.evict_oldest_prefetch()) {
                break;
            }
            let class = if ahead { AHEAD } else { PREFETCH };
            self.enqueue(ctx, key, &allowed.url, class, group);
            self.charge(pass, started);
            enqueued += 1;
            self.metrics.prefetch_enqueued.fetch_add(1, Ordering::Relaxed);
        }
        enqueued
    }

    /// What is left of this pass's [`FRAME_BUDGET`]. A context that never ran
    /// a pass paints nothing, so there is no frame to protect.
    fn budget_left(&mut self, pass: u64) -> Duration {
        if self.spent.0 != pass {
            self.spent = (pass, Duration::ZERO);
        }
        if pass == 0 { FRAME_BUDGET } else { FRAME_BUDGET.saturating_sub(self.spent.1) }
    }

    fn charge(&mut self, pass: u64, started: Instant) {
        if self.spent.0 != pass {
            self.spent = (pass, Duration::ZERO);
        }
        self.spent.1 += started.elapsed();
    }

    fn remember_on_disk(&mut self, key: &ArtworkKey) {
        if self.on_disk.len() >= 4096 {
            self.on_disk.clear();
        }
        self.on_disk.insert(key_hash(key));
    }

    fn next_rank(&mut self, class: u8, pass: u64) -> Rank {
        self.seq += 1;
        let age = if class == ON_SCREEN { u64::MAX - pass } else { 0 };
        Rank { class, age, seq: self.seq }
    }

    fn enqueue(
        &mut self,
        ctx: &Context,
        key: ArtworkKey,
        url: &str,
        class: u8,
        group: Option<u64>,
    ) {
        if let Ok(mut guard) = self.wake.lock() {
            *guard = Some(ctx.clone());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let drawn = (ctx.viewport_id(), ctx.cumulative_pass_nr());
        self.pending.insert(
            key.clone(),
            PendingRequest {
                cancel: Arc::clone(&cancel),
                prefetch: class != ON_SCREEN,
                ahead: group.is_some(),
                group: group.unwrap_or(0),
                drawn,
            },
        );
        self.pending_order.push_back(key.clone());
        let rank = self.next_rank(class, drawn.1);
        let target = [key.width, key.height];
        let sized = fetch_url(url, target);
        let fallback_url = (sized != url).then(|| url.to_owned());
        self.ensure_workers().cpu.push(Job {
            key,
            url: sized,
            fallback_url,
            target,
            cancel,
            queued: Instant::now(),
            rank,
            payload: None,
        });
    }

    /// Drains finished worker results into the texture cache without starting
    /// any new work (tests and diagnostics use this to watch prefetch finish).
    pub fn pump(&mut self, ctx: &Context) {
        self.drain(ctx);
    }

    /// Returns the texture for `raw_url` at the widget's displayed pixel size.
    ///
    /// This never blocks: it drains finished worker results, returns a cached
    /// texture, or enqueues one job and returns [`ArtworkState::Loading`].
    /// Invalid hosts return [`ArtworkState::Failed`] without any I/O.
    pub fn texture(
        &mut self,
        ctx: &Context,
        raw_url: &str,
        display_size: [f32; 2],
    ) -> ArtworkState {
        self.texture_impl(ctx, raw_url, display_size, false)
    }

    /// Like [`Self::texture`], but first reuses the largest texture already
    /// decoded for this URL at any target size. Miniplayer backdrops use this so
    /// a cover decoded by a page or the player bar is painted again instead of
    /// decoding a second copy.
    pub fn texture_reusing_cached(
        &mut self,
        ctx: &Context,
        raw_url: &str,
        display_size: [f32; 2],
    ) -> ArtworkState {
        self.texture_impl(ctx, raw_url, display_size, true)
    }

    /// Inserts an already-decoded image into the texture cache (screenshots and
    /// tests use this to provide a local thumbnail without network I/O).
    pub fn preload(
        &mut self,
        ctx: &Context,
        raw_url: &str,
        image: ColorImage,
    ) -> Option<(TextureId, u32, u32)> {
        let allowed = validate_artwork_url(raw_url).ok()?;
        self.drain(ctx);
        let resolution = image.resolution();
        let (width, height) = (resolution[0] as u32, resolution[1] as u32);
        let key = ArtworkKey::new(allowed.url, [width.max(1), height.max(1)]);
        let handle =
            ctx.load_texture(format!("artwork-{}", key_hash(&key)), image, TextureOptions::LINEAR);
        let id = handle.id();
        self.memory.insert(key, handle, width, height);
        self.decoded = self.decoded.saturating_add(1);
        Some((id, width, height))
    }

    /// Returns a cached fallback cover texture, drawing it once per key/size.
    ///
    /// The draw closure runs only on a cache miss; later frames reuse the
    /// uploaded texture with no drawing cost.
    pub fn cover_texture(
        &mut self,
        ctx: &Context,
        key: &str,
        display_size: [f32; 2],
        draw: impl FnOnce(u32, u32) -> ColorImage,
    ) -> Option<(TextureId, u32, u32)> {
        let target = target_pixels(display_size, ctx.pixels_per_point());
        let cache_key = ArtworkKey::new(format!("cover:{key}"), target);
        if let Some(hit) = self.memory.get(&cache_key) {
            return Some(hit);
        }
        let image = draw(target[0].max(1), target[1].max(1));
        let resolution = image.resolution();
        let (width, height) = (resolution[0] as u32, resolution[1] as u32);
        let handle = ctx.load_texture(
            format!("cover-{}", key_hash(&cache_key)),
            image,
            TextureOptions::LINEAR,
        );
        let id = handle.id();
        self.memory.insert(cache_key, handle, width, height);
        self.cover_draws = self.cover_draws.saturating_add(1);
        Some((id, width, height))
    }

    fn texture_impl(
        &mut self,
        ctx: &Context,
        raw_url: &str,
        display_size: [f32; 2],
        reuse_cached: bool,
    ) -> ArtworkState {
        self.drain(ctx);
        let target = target_pixels(display_size, ctx.pixels_per_point());
        let trimmed = raw_url.trim();
        let probe_key = ArtworkKey::new(trimmed.to_owned(), target);
        if self.failed.contains_key(&probe_key) {
            return ArtworkState::Failed;
        }
        let allowed = match validate_artwork_url(raw_url) {
            Ok(allowed) => allowed,
            Err(error) => {
                self.last_error = Some(error.to_string());
                log_artwork_failure(trimmed, "unknown", &error);
                self.failed.insert(probe_key, error);
                return ArtworkState::Failed;
            }
        };
        // Only a copy at least this large: a thumbnail left by a list row is
        // far too small for a backdrop.
        if reuse_cached
            && let Some((id, width, height)) = self.memory.best_for_url(&allowed.url)
            && width >= target[0]
            && height >= target[1]
        {
            return ArtworkState::Ready { id, width, height };
        }
        let key = ArtworkKey::new(allowed.url.clone(), target);
        if let Some((id, width, height)) = self.memory.get(&key) {
            return ArtworkState::Ready { id, width, height };
        }
        if self.failed.contains_key(&key) {
            return ArtworkState::Failed;
        }
        // A prefetched texture close to this size covers the widget without
        // another decode (a slightly larger image drawn a little smaller).
        if let Some((id, width, height)) = self.memory.best_covering(&allowed.url, target) {
            return ArtworkState::Ready { id, width, height };
        }
        // Hidden: nothing decoded could be kept, so asking would only decode
        // it, drop it and ask again on the frame its arrival wakes.
        if self.memory.budget == HIDDEN_MEMORY_BUDGET_BYTES {
            return ArtworkState::Loading;
        }
        // Until this size is decoded another one of the same picture stands in.
        let waiting = match self.memory.best_for_url(&allowed.url) {
            Some((id, width, height)) => ArtworkState::Ready { id, width, height },
            None => ArtworkState::Loading,
        };
        if self.pending.get(&key).is_some_and(|request| request.prefetch) {
            // Look-ahead in hand: what it brought is on disk or on its way.
            self.touch_pending(ctx, &key);
            return waiting;
        }
        if self.pending.contains_key(&key) {
            self.touch_pending(ctx, &key);
            return waiting;
        }
        // Another size of the same picture is already queued: if it will cover
        // this widget (or fetches the exact same URL variant), wait for it
        // instead of starting a duplicate network request.
        let target_fetch = fetch_url(&allowed.url, target);
        let related = self
            .pending
            .iter()
            .find(|(pending_key, request)| {
                pending_key.url == allowed.url
                    && **pending_key != key
                    && (size_covers(pending_key.width, pending_key.height, target)
                        || (!request.ahead
                            && fetch_url(&allowed.url, [pending_key.width, pending_key.height])
                                == target_fetch))
            })
            .map(|(pending_key, _)| pending_key.clone());
        if let Some(related) = related {
            self.touch_pending(ctx, &related);
            return waiting;
        }
        if self.pending.len() >= MAX_PENDING_JOBS && !self.evict_oldest_pending() {
            return waiting;
        }
        // A worker brings it for a later frame: nothing here ever waits.
        self.enqueue(ctx, key.clone(), &allowed.url, ON_SCREEN, None);
        waiting
    }

    /// Hands a decoded picture to egui and keeps it.
    fn upload(
        &mut self,
        ctx: &Context,
        key: ArtworkKey,
        image: ColorImage,
    ) -> (TextureId, u32, u32) {
        let pass = ctx.cumulative_pass_nr();
        if self.uploads.0 != pass || pass == 0 {
            self.uploads = (pass, 0);
            self.uploaded_bytes = 0;
        }
        let [width, height] = image.resolution().map(|side| side as u32);
        self.uploads.1 += 1;
        self.uploaded_bytes += width as usize * height as usize * 4;
        self.remember_on_disk(&key);
        let handle =
            ctx.load_texture(format!("artwork-{}", key_hash(&key)), image, TextureOptions::LINEAR);
        let id = handle.id();
        self.memory.insert(key, handle, width, height);
        self.decoded = self.decoded.saturating_add(1);
        (id, width, height)
    }

    /// A widget draws something still on its way: it is work for the screen
    /// now, in the order of drawing.
    fn touch_pending(&mut self, ctx: &Context, key: &ArtworkKey) {
        let drawn = (ctx.viewport_id(), ctx.cumulative_pass_nr());
        let Some(request) = self.pending.get_mut(key) else {
            return;
        };
        if !request.prefetch && request.drawn == drawn {
            return;
        }
        request.prefetch = false;
        request.ahead = false;
        request.drawn = drawn;
        let rank = self.next_rank(ON_SCREEN, drawn.1);
        if let Some(pool) = &self.workers {
            pool.rerank(key, rank);
        }
        if let Some(index) = self.pending_order.iter().position(|pending| pending == key) {
            self.pending_order.remove(index);
        }
        self.pending_order.push_back(key.clone());
    }

    /// Drops work for covers no longer drawn, before it is started.
    fn cancel_scrolled_away(&mut self, viewport: egui::ViewportId, pass: u64) {
        let Some(pool) = &self.workers else {
            return;
        };
        let gone: Vec<ArtworkKey> = self
            .pending
            .iter()
            .filter(|(_, request)| {
                !request.prefetch && request.drawn.0 == viewport && request.drawn.1 + 2 < pass
            })
            .filter(|(key, _)| pool.remove_queued(key, true))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &gone {
            if let Some(request) = self.pending.remove(key) {
                request.cancel.store(true, Ordering::SeqCst);
                self.metrics.cancelled.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.pending_order.retain(|key| !gone.contains(key));
    }

    /// Cancels the least-recently-visible pending request (queued or in flight)
    /// so a newly visible image can take its slot.
    fn evict_oldest_pending(&mut self) -> bool {
        // Prefer cancelling a queued job over one already in flight: dropping a
        // queued job actually stops the work, while cancelling an in-flight fetch
        // only discards its result after the network request completes.
        let mut skipped = VecDeque::new();
        while let Some(key) = self.pending_order.pop_front() {
            if !self.pending.contains_key(&key) {
                continue;
            }
            let removed_queued =
                self.workers.as_ref().is_some_and(|pool| pool.remove_queued(&key, false));
            if removed_queued {
                for skipped_key in skipped.into_iter().rev() {
                    self.pending_order.push_front(skipped_key);
                }
                if let Some(request) = self.pending.remove(&key) {
                    request.cancel.store(true, Ordering::SeqCst);
                    self.metrics.cancelled.fetch_add(1, Ordering::Relaxed);
                }
                return true;
            }
            skipped.push_back(key);
        }
        if let Some(key) = skipped.pop_front() {
            self.pending_order.extend(skipped);
            if let Some(request) = self.pending.remove(&key) {
                request.cancel.store(true, Ordering::SeqCst);
                self.metrics.cancelled.fetch_add(1, Ordering::Relaxed);
                return true;
            }
        }
        false
    }

    /// Cancels the oldest prefetch request to make room for more prefetch work.
    /// Visible requests are never evicted here.
    fn evict_oldest_prefetch(&mut self) -> bool {
        let mut chosen: Option<ArtworkKey> = None;
        for key in &self.pending_order {
            if !self.pending.get(key).is_some_and(|request| request.prefetch) {
                continue;
            }
            let queued = self.workers.as_ref().is_some_and(|pool| pool.remove_queued(key, false));
            chosen = Some(key.clone());
            if queued {
                break;
            }
        }
        let Some(key) = chosen else {
            return false;
        };
        self.pending_order.retain(|pending| pending != &key);
        if let Some(request) = self.pending.remove(&key) {
            request.cancel.store(true, Ordering::SeqCst);
            self.metrics.cancelled.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    fn ensure_workers(&mut self) -> &WorkerPool {
        if self.workers.is_none() {
            let cpu = Arc::new(JobQueue::new());
            let net = Arc::new(JobQueue::new());
            let (result_tx, result_rx) = mpsc::channel();
            let shared = Arc::new(WorkerShared {
                cpu: cpu.clone(),
                net: net.clone(),
                results: Mutex::new(result_tx),
                fetcher: self.fetcher.clone(),
                disk: self.disk.clone(),
                limits: self.limits,
                wake: self.wake.clone(),
                wake_armed: self.wake_armed.clone(),
                metrics: Arc::clone(&self.metrics),
            });
            // One core stays free for the UI and the audio.
            let cores = std::thread::available_parallelism().map_or(2, usize::from);
            let decoders =
                self.worker_count.unwrap_or_else(|| (cores - 1).clamp(1, MAX_DECODE_WORKERS));
            let fetchers = self.fetch_workers;
            // Half stay free of look-ahead, for what is on screen or about
            // to be; the others take it first.
            let ahead_fetchers = (fetchers / 2).max(1);
            // Starting a dozen threads takes milliseconds on a busy Windows
            // machine: the first one starts the rest, not the UI thread.
            let spawn = move |index: usize, shared: Arc<WorkerShared>| {
                let builder = std::thread::Builder::new()
                    .name(format!("ytm-artwork-{index}"))
                    .stack_size(WORKER_STACK_BYTES);
                if index < decoders {
                    builder.spawn(move || cpu_loop(shared))
                } else {
                    let lane =
                        if index - decoders < ahead_fetchers { Lane::Ahead } else { Lane::Screen };
                    builder.spawn(move || net_loop(shared, lane))
                }
            };
            let first = std::thread::Builder::new()
                .name("ytm-artwork-0".to_owned())
                .stack_size(WORKER_STACK_BYTES)
                .spawn(move || {
                    for index in 1..decoders + fetchers {
                        let _ = spawn(index, shared.clone());
                    }
                    cpu_loop(shared);
                });
            let handles: Vec<_> = first.into_iter().collect();
            self.workers = Some(WorkerPool { cpu, net, results: result_rx, handles });
        }
        self.workers.as_ref().expect("worker pool was just created")
    }

    /// Whether this pass has used its uploads or its time.
    fn upload_budget_spent(&self, pass: u64) -> bool {
        pass != 0
            && ((self.uploads.0 == pass
                && (self.uploads.1 >= self.upload_cap || self.uploaded_bytes >= UPLOAD_BYTES))
                || (self.spent.0 == pass && self.spent.1 >= FRAME_BUDGET))
    }

    /// Learns from the time between passes whether the uploads of the last one
    /// were cheap: more of them then, and back to few the moment they are not.
    /// A software renderer stays at the floor.
    fn pace(&mut self, pass: u64, now: Instant) {
        let Some((last, began)) = self.pass_began.replace((pass, now)) else {
            return;
        };
        if pass == last {
            self.pass_began = Some((last, began));
            return;
        }
        if pass != last + 1 {
            return;
        }
        let took = now.saturating_duration_since(began);
        let uploaded = if self.uploads.0 == last { self.uploads.1 } else { 0 };
        if uploaded == 0 {
            return;
        }
        if took > SLOW_PASS {
            self.upload_cap = UPLOADS_PER_PASS;
        } else if took < KEPT_UP && uploaded >= self.upload_cap {
            self.upload_cap = (self.upload_cap * 2).min(MAX_UPLOADS_PER_PASS);
        }
    }

    fn drain(&mut self, ctx: &Context) {
        // A context that has never run a pass paints nothing, so there is no
        // frame to protect (and no later pass to leave the rest for).
        let pass = ctx.cumulative_pass_nr();
        self.memory.pass = pass;
        let new_pass = self.pass_began.is_none_or(|(last, _)| last != pass);
        if pass != 0 && new_pass {
            self.pace(pass, Instant::now());
        }
        // Re-arm before reading so a result that arrives after this point
        // is guaranteed to trigger one coalesced repaint. A late wake for a
        // key already removed must not leave the flag set either.
        self.wake_armed.store(false, Ordering::SeqCst);
        if self.pending.is_empty() {
            return;
        }
        if pass != 0 && new_pass {
            self.cancel_scrolled_away(ctx.viewport_id(), pass);
        }
        if pass == 0 {
            self.uploads = (0, 0);
        }
        // Several widgets drain in one pass; the budget is the pass's.
        if self.budget_left(pass).is_zero() {
            ctx.request_repaint();
            return;
        }
        let started = Instant::now();
        while let Some(result) = self.workers.as_ref().and_then(|pool| pool.results.try_recv().ok())
        {
            self.ready.push_back(result);
        }
        // What costs no upload is dealt with first.
        for result in std::mem::take(&mut self.ready) {
            let Some(current) = self.pending.get(&result.key) else {
                continue;
            };
            if !Arc::ptr_eq(&current.cancel, &result.cancel) {
                continue;
            }
            let ahead = current.ahead;
            match result.outcome {
                Outcome::Missed => {}
                Outcome::Failed(error) => {
                    self.finish(&result.key, result.done);
                    self.last_error = Some(error.to_string());
                    self.errors = self.errors.saturating_add(1);
                    self.failed.insert(result.key, error);
                }
                // Wanted by a widget by now: it asks again and gets it read.
                Outcome::OnDisk => {
                    self.remember_on_disk(&result.key);
                    self.finish(&result.key, result.done);
                }
                Outcome::Image(_) if ahead => {
                    self.remember_on_disk(&result.key);
                    self.finish(&result.key, result.done);
                }
                Outcome::Image(_) => self.ready.push_back(result),
            }
        }
        self.charge(pass, started);
        while !self.ready.is_empty() {
            if self.upload_budget_spent(pass) {
                // The rest wait for the next frame.
                ctx.request_repaint();
                break;
            }
            let started = Instant::now();
            // What is on screen goes up before what was only prefetched.
            let next = self
                .ready
                .iter()
                .position(|result| {
                    self.pending.get(&result.key).is_some_and(|request| !request.prefetch)
                })
                .unwrap_or(0);
            let Some(result) = self.ready.remove(next) else {
                break;
            };
            self.finish(&result.key, result.done);
            if let Outcome::Image(image) = result.outcome {
                self.upload(ctx, result.key, image);
            }
            self.charge(pass, started);
        }
    }

    fn finish(&mut self, key: &ArtworkKey, done: Instant) {
        self.pending.remove(key);
        self.pending_order.retain(|pending| pending != key);
        add_since(&self.metrics.upload_wait_ns, done);
    }
}

impl Drop for ArtworkStore {
    fn drop(&mut self) {
        if let Some(pool) = self.workers.take() {
            pool.close();
            // Do not join: a worker may be inside an 8 s HTTPS timeout and the
            // UI must not block on teardown. Threads exit on their own.
            drop(pool.handles);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_share_one_budget_and_a_large_one_runs_alone() {
        let gate = DecodeGate { state: Mutex::new((0, 0, 0)), turn: Condvar::new() };
        let held = |gate: &DecodeGate| gate.state.lock().unwrap().0;
        let large = gate.admit(DECODE_BUDGET_BYTES * 3);
        assert_eq!(held(&gate), DECODE_BUDGET_BYTES * 3);
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| drop(gate.admit(1)));
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!waiting.is_finished(), "admitted beside an oversized one");
            drop(large);
        });
        let (first, second) =
            (gate.admit(DECODE_BUDGET_BYTES / 2), gate.admit(DECODE_BUDGET_BYTES / 2));
        assert_eq!(held(&gate), DECODE_BUDGET_BYTES);
        drop((first, second));
        assert_eq!(held(&gate), 0);
    }
    use std::time::Instant;

    struct StaticFetcher {
        bytes: Vec<u8>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl StaticFetcher {
        fn new(bytes: Vec<u8>) -> Self {
            Self { bytes, calls: std::sync::atomic::AtomicUsize::new(0) }
        }
    }

    impl ArtworkFetcher for StaticFetcher {
        fn fetch(&self, _url: &str, max_bytes: usize) -> Result<Vec<u8>, ImageError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.bytes.len() > max_bytes {
                return Err(ImageError::TooLarge);
            }
            Ok(self.bytes.clone())
        }
    }

    fn test_png(width: u32, height: u32) -> Vec<u8> {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                pixels.extend_from_slice(&[
                    (x * 255 / width.max(1)) as u8,
                    (y * 255 / height.max(1)) as u8,
                    160,
                    255,
                ]);
            }
        }
        let buffer = image::RgbaImage::from_raw(width, height, pixels).unwrap();
        let mut bytes = Vec::new();
        let mut cursor = Cursor::new(&mut bytes);
        image::DynamicImage::ImageRgba8(buffer)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ytm-ui-images-{tag}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn url_allowlist_accepts_only_https_youtube_google_image_hosts() {
        for ok in [
            "https://i.ytimg.com/vi/abc/hqdefault.jpg",
            "https://yt3.ggpht.com/abc=w544-h544-l90-rj",
            "https://yt3.googleusercontent.com/abc=w544",
            "https://lh3.googleusercontent.com/abc=w120",
            "https://music.youtube.com/image/mixart?r=abc",
            "https://i9.ytimg.com/s_p/abc",
            "https://www.gstatic.com/youtube/img/recap=s512",
            "https://yt3.googleusercontent.com/recap=w544-h544-l90-rj",
        ] {
            let parsed = validate_artwork_url(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
            assert!(parsed.host.contains('.'));
            assert_eq!(parsed.url, ok);
        }
        for bad in [
            "http://i.ytimg.com/vi/abc/hqdefault.jpg",
            "https://i.ytimg.com.evil.com/art.jpg",
            "https://user@i.ytimg.com/art.jpg",
            "https://i.ytimg.com:8443/art.jpg",
            "https://127.0.0.1/art.jpg",
            "https://evilgoogleusercontent.com/art.jpg",
            "https://music.youtube.com/watch?v=abc",
            "https://example.com/art.jpg",
            "ftp://i.ytimg.com/art.jpg",
            "https://i.ytimg.com/art with space.jpg",
            "",
        ] {
            assert!(validate_artwork_url(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn http_artwork_fetcher_does_not_follow_redirects() {
        use std::io::Write;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut served = 0;
            while served < 2 && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf);
                        let response = if served == 0 {
                            "HTTP/1.1 302 Found\r\nLocation: /second\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret"
                        };
                        let _ = stream.write_all(response.as_bytes());
                        served += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            served
        });
        let fetcher = HttpArtworkFetcher::new();
        let result = fetcher.fetch(&format!("http://{addr}/start"), 1024);
        let served = server.join().unwrap();
        assert!(
            matches!(result, Err(ImageError::Http(_))),
            "redirect must be rejected: {result:?}"
        );
        assert_eq!(served, 1, "the redirected address must never be requested");
    }

    #[test]
    fn picture_addresses_grow_to_the_drawn_size_and_never_shrink() {
        let url = "https://lh3.googleusercontent.com/abc=w240-h240-l90-rj";
        assert_eq!(
            sized_url(url, [384, 384]),
            "https://lh3.googleusercontent.com/abc=w384-h384-l90-rj"
        );
        assert_eq!(sized_url(url, [96, 96]), url);
        assert_eq!(sized_url(url, [125, 125]), url);
        assert_eq!(
            sized_url("https://lh3.googleusercontent.com/a=w240-h135", [480, 128]),
            "https://lh3.googleusercontent.com/a=w512-h288"
        );
        assert_eq!(
            sized_url("https://yt3.ggpht.com/a=s88-c-k", [128, 128]),
            "https://yt3.ggpht.com/a=s128-c-k"
        );
        assert_eq!(
            sized_url("https://yt3.googleusercontent.com/a=w240-h240?foo=bar", [384, 384]),
            "https://yt3.googleusercontent.com/a=w384-h384?foo=bar"
        );
        assert_eq!(
            sized_url("https://www.gstatic.com/youtube/img/a=s88-c-k", [128, 128]),
            "https://www.gstatic.com/youtube/img/a=s128-c-k"
        );
        for untouched in [
            "https://i.ytimg.com/vi/x/hq.jpg?v=1",
            "https://yt3.ggpht.com/plain",
            "https://yt3.googleusercontent.com/a=w240-h240&token=1",
            "https://yt3.googleusercontent.com/a=foo=bar",
            "not a url",
        ] {
            assert_eq!(sized_url(untouched, [512, 512]), untouched);
        }
    }

    #[test]
    fn animated_gif_and_webp_show_their_first_frame() {
        for bytes in [
            &include_bytes!("../tests/fixtures/synthetic/animated.gif")[..],
            &include_bytes!("../tests/fixtures/synthetic/animated.webp")[..],
        ] {
            let format = image_format_from_bytes(bytes);
            assert!(matches!(format, "gif" | "webp"), "{format}");
            let image = decode_artwork(bytes, [8, 8], &DecodeLimits::default())
                .unwrap_or_else(|error| panic!("{format}: {error}"));
            assert_eq!(image.resolution(), [8, 8]);
            let first = image.pixels()[0];
            assert!(
                first.r() > 170 && first.g() < 100 && first.b() < 100,
                "{format} first frame should be red, got {first:?}"
            );
        }
    }

    #[test]
    fn avif_is_reported_as_unsupported_and_failures_never_log_addresses_or_titles() {
        let avif = b"\0\0\0\x1cftypavif\0\0\0\0avifmif1miaf";
        assert_eq!(image_format_from_bytes(avif), "avif");
        let error = decode_artwork(avif, [64, 64], &DecodeLimits::default()).unwrap_err();
        assert!(
            matches!(&error, ImageError::Decode(message) if message.to_lowercase().contains("avif")),
            "{error:?}"
        );
        let line = artwork_failure_message(
            "https://i.ytimg.com/vi/SECRET_TITLE/hqdefault.jpg?token=SECRET",
            "avif",
            &error,
        );
        assert!(line.contains("host=ytimg"), "{line}");
        assert!(line.contains("format=avif"), "{line}");
        assert!(line.contains("reason=unsupported_format"), "{line}");
        assert!(!line.contains("SECRET"), "{line}");
        assert!(!line.contains("hqdefault"), "{line}");

        let rejected = validate_artwork_url("https://example.com/secret-title.jpg").unwrap_err();
        let line =
            artwork_failure_message("https://example.com/secret-title.jpg", "unknown", &rejected);
        assert_eq!(line, "artwork failed: host=other format=unknown reason=url_rejected");
    }

    #[test]
    fn fallback_cover_texture_matches_the_physical_pixel_size_per_scale() {
        let ctx = Context::default();
        ctx.set_pixels_per_point(1.25);
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
        out.textures_delta.clear();
        assert_eq!(ctx.pixels_per_point(), 1.25);
        let mut store = ArtworkStore::default();
        let (_, width, height) = store
            .cover_texture(&ctx, "recap:scale", [80.0, 80.0], |width, height| {
                ColorImage::filled([width as usize, height as usize], Color32::RED)
            })
            .expect("cover texture");
        assert_eq!((width, height), (100, 100));
        ctx.set_pixels_per_point(1.0);
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
        out.textures_delta.clear();
        let (_, width, height) = store
            .cover_texture(&ctx, "recap:scale", [80.0, 80.0], |width, height| {
                ColorImage::filled([width as usize, height as usize], Color32::BLUE)
            })
            .expect("cover texture");
        assert_eq!((width, height), (80, 80));
        assert_eq!(store.stats().cover_draws, 2, "each scale has its own texture");
    }

    #[test]
    fn fallback_cover_textures_are_drawn_once_and_cached() {
        let ctx = Context::default();
        let mut store = ArtworkStore::default();
        let mut draws = 0usize;
        let first = store
            .cover_texture(&ctx, "recap:test", [64.0, 64.0], |width, height| {
                draws += 1;
                ColorImage::filled(
                    [width as usize, height as usize],
                    Color32::from_rgb(80, 20, 120),
                )
            })
            .expect("cover texture");
        let second = store
            .cover_texture(&ctx, "recap:test", [64.0, 64.0], |width, height| {
                draws += 1;
                ColorImage::filled([width as usize, height as usize], Color32::BLACK)
            })
            .expect("cached cover texture");
        assert_eq!(draws, 1, "the second frame must reuse the cached texture");
        assert_eq!(first.0, second.0);
        assert_eq!(store.stats().cover_draws, 1);

        let bigger = store
            .cover_texture(&ctx, "recap:test", [128.0, 128.0], |width, height| {
                draws += 1;
                ColorImage::filled([width as usize, height as usize], Color32::BLUE)
            })
            .expect("larger cover texture");
        assert_eq!(draws, 2);
        assert_ne!(first.0, bigger.0);
        assert_eq!(store.stats().cover_draws, 2);
    }

    #[test]
    fn target_pixels_is_the_drawn_size_and_clamps() {
        assert_eq!(target_pixels([125.0, 125.0], 1.0), [125, 125]);
        assert_eq!(target_pixels([123.0, 123.0], 1.5), [185, 185]);
        assert_eq!(target_pixels([23.0, 23.0], 1.0), [23, 23]);
        assert_eq!(target_pixels([5000.0, 10.0], 4.0), [1024, 40]);
    }

    #[test]
    fn a_wide_picture_is_cut_to_the_tile_without_upscaling() {
        let png = test_png(320, 180);
        let image = decode_artwork(&png, [90, 90], &DecodeLimits::default()).unwrap();
        assert_eq!(image.resolution(), [90, 90]);
        // Smaller than the tile: cut square, left for the painter to stretch.
        let image = decode_artwork(&png, [200, 200], &DecodeLimits::default()).unwrap();
        assert_eq!(image.resolution(), [180, 180]);
    }

    #[test]
    fn decode_downscales_and_enforces_limits() {
        let png = test_png(128, 64);
        let limits = DecodeLimits::default();
        let image = decode_artwork(&png, [64, 64], &limits).unwrap();
        assert_eq!(image.resolution(), [64, 64], "cut to the tile's shape");
        let image = decode_artwork(&png, [64, 16], &limits).unwrap();
        assert_eq!(image.resolution(), [64, 16], "cut, then downscaled");

        // Never upscales.
        let image = decode_artwork(&png, [256, 256], &limits).unwrap();
        assert_eq!(image.resolution(), [64, 64]);

        // Side and allocation limits.
        let mut strict = limits;
        strict.max_side = 100;
        assert!(matches!(decode_artwork(&png, [64, 64], &strict), Err(ImageError::TooLarge)));
        let mut alloc = limits;
        alloc.max_alloc_bytes = 1024;
        assert!(matches!(decode_artwork(&png, [64, 64], &alloc), Err(ImageError::TooLarge)));
        let mut source = limits;
        source.max_source_bytes = 10;
        assert!(matches!(decode_artwork(&png, [64, 64], &source), Err(ImageError::TooLarge)));
        assert!(matches!(
            decode_artwork(b"not an image", [64, 64], &limits),
            Err(ImageError::Decode(_))
        ));
    }

    type Gate = Arc<(Mutex<bool>, std::sync::Condvar)>;

    struct RecordingFetcher {
        bytes: Vec<u8>,
        calls: Mutex<Vec<String>>,
        gate: Option<(String, Gate)>,
    }

    impl RecordingFetcher {
        fn with_gate(bytes: Vec<u8>, gate_substring: &str) -> Self {
            Self {
                bytes,
                calls: Mutex::new(Vec::new()),
                gate: Some((
                    gate_substring.to_owned(),
                    Arc::new((Mutex::new(false), std::sync::Condvar::new())),
                )),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ArtworkFetcher for RecordingFetcher {
        fn fetch(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, ImageError> {
            self.calls.lock().unwrap().push(url.to_owned());
            if let Some((needle, gate)) = &self.gate
                && url.contains(needle)
            {
                let (lock, cv) = &**gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
            }
            if self.bytes.len() > max_bytes {
                return Err(ImageError::TooLarge);
            }
            Ok(self.bytes.clone())
        }
    }

    fn open_gate(fetcher: &RecordingFetcher) {
        if let Some((_, gate)) = &fetcher.gate {
            let (lock, cv) = &**gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
    }

    fn wait_for<F: FnMut() -> bool>(mut condition: F, seconds: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        condition()
    }

    #[test]
    fn disk_cache_round_trips_raw_bytes_and_prunes_legacy_pngs() {
        let root = temp_dir("disk");
        let cache = DiskCache::new(&root, 1024 * 1024);
        let png = test_png(64, 64);
        let url = "https://i.ytimg.com/a.jpg";
        let key = ArtworkKey::new(url, [64, 64]);
        cache.store_raw(url, &png).unwrap();
        // Raw bytes are stored once per URL and decoded at the requested size.
        assert_eq!(fs::read(cache.raw_path_for(url)).unwrap(), png);
        assert!(!cache.legacy_path_for(&key).exists());
        let loaded = cache.load(&key, &DecodeLimits::default()).unwrap();
        let expected = decode_artwork(&png, [64, 64], &DecodeLimits::default()).unwrap();
        assert_eq!(loaded.resolution(), [64, 64]);
        assert_eq!(loaded.pixels()[0], expected.pixels()[0]);
        // Same raw entry decodes at a different display size without another file.
        let small_key = ArtworkKey::new(url, [32, 16]);
        let small = cache.load(&small_key, &DecodeLimits::default()).unwrap();
        assert_eq!(small.resolution(), [32, 16]);

        // Old size-keyed PNG entries stay readable until they are corrupt.
        let legacy_url = "https://i.ytimg.com/legacy.jpg";
        let legacy_key = ArtworkKey::new(legacy_url, [64, 64]);
        fs::write(cache.legacy_path_for(&legacy_key), &png).unwrap();
        let legacy = cache.load(&legacy_key, &DecodeLimits::default()).unwrap();
        assert_eq!(legacy.resolution(), [64, 64]);
        fs::write(cache.legacy_path_for(&legacy_key), b"not a png").unwrap();
        assert!(cache.load(&legacy_key, &DecodeLimits::default()).is_none());
        assert!(!cache.legacy_path_for(&legacy_key).exists());

        // Corrupt raw bytes are removed cleanly.
        let corrupt_url = "https://i.ytimg.com/corrupt.jpg";
        let corrupt_key = ArtworkKey::new(corrupt_url, [64, 64]);
        cache.store_raw(corrupt_url, b"not an image").unwrap();
        assert!(cache.load(&corrupt_key, &DecodeLimits::default()).is_none());
        assert!(!cache.raw_path_for(corrupt_url).exists());

        // Oversized raw bytes are refused, and pruning keeps both extensions bounded.
        let tiny = DiskCache::new(&root, 10);
        assert!(matches!(tiny.store_raw(url, &png), Err(ImageError::TooLarge)));
        let prune_root = temp_dir("prune");
        let per_file = png.len() as u64;
        let budget = per_file * 3;
        let prune = DiskCache::new(&prune_root, budget);
        for index in 0..6 {
            let u = format!("https://i.ytimg.com/prune{index}.jpg");
            prune.store_raw(&u, &png).unwrap();
        }
        let legacy_path =
            prune.legacy_path_for(&ArtworkKey::new("https://i.ytimg.com/old.jpg", [64, 64]));
        fs::write(&legacy_path, &png).unwrap();
        prune.prune();
        let mut total = 0u64;
        for entry in fs::read_dir(&prune_root).unwrap().flatten() {
            let len = entry.metadata().unwrap().len();
            let ext = entry.path().extension().and_then(|e| e.to_str()).map(str::to_owned);
            if matches!(ext.as_deref(), Some("img" | "png")) {
                total += len;
            }
        }
        assert!(total <= budget, "cache total {total} <= budget {budget}");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&prune_root);
    }

    #[test]
    fn visible_requests_are_promoted_ahead_of_scrolled_away_jobs() {
        let root = temp_dir("priority");
        let fetcher = Arc::new(RecordingFetcher::with_gate(test_png(64, 64), "gate-a"));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        store.set_worker_count(1);
        let ctx = Context::default();
        let a = "https://i.ytimg.com/vi/gate-a/art.jpg";
        let b = "https://i.ytimg.com/vi/scrolled-b/art.jpg";
        let c = "https://i.ytimg.com/vi/scrolled-c/art.jpg";
        assert_eq!(store.texture(&ctx, a, [64.0, 64.0]), ArtworkState::Loading);
        assert!(wait_for(|| fetcher.calls().len() == 1, 3), "A should start first");
        assert_eq!(store.texture(&ctx, b, [64.0, 64.0]), ArtworkState::Loading);
        assert_eq!(store.texture(&ctx, c, [64.0, 64.0]), ArtworkState::Loading);
        // B is visible again (drawn on a later frame): it is promoted to the front.
        assert_eq!(store.texture(&ctx, b, [64.0, 64.0]), ArtworkState::Loading);
        open_gate(&fetcher);
        // Drain via A only: touching B/C again would re-promote them and
        // change the scheduling order this test is asserting.
        assert!(
            wait_for(
                || {
                    let a_state = store.texture(&ctx, a, [64.0, 64.0]);
                    fetcher.calls().len() == 3
                        && store.stats().pending == 0
                        && matches!(a_state, ArtworkState::Ready { .. })
                },
                5
            ),
            "all jobs complete; calls={:?} stats={:?}",
            fetcher.calls(),
            store.stats()
        );
        assert!(matches!(store.texture(&ctx, b, [64.0, 64.0]), ArtworkState::Ready { .. }));
        assert!(matches!(store.texture(&ctx, c, [64.0, 64.0]), ArtworkState::Ready { .. }));
        let calls = fetcher.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], a);
        assert_eq!(calls[1], b, "promoted visible B runs before scrolled-away C");
        assert_eq!(calls[2], c);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn full_queue_evicts_scrolled_away_jobs_and_cancels_their_work() {
        let root = temp_dir("cancel");
        let fetcher = Arc::new(RecordingFetcher::with_gate(test_png(64, 64), "gate-a"));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        store.set_worker_count(1);
        let ctx = Context::default();
        let gate_url = "https://i.ytimg.com/vi/gate-a/art.jpg";
        let old_url = "https://i.ytimg.com/vi/old-scrolled/art.jpg";
        let new_url = "https://i.ytimg.com/vi/new-visible/art.jpg";
        assert_eq!(store.texture(&ctx, gate_url, [64.0, 64.0]), ArtworkState::Loading);
        assert!(wait_for(|| fetcher.calls().len() == 1, 3), "gate job starts");
        // Fill the queue with scrolled-away requests, then mark the in-flight
        // visible job recent so the oldest scrolled-away job is the eviction target.
        for index in 1..MAX_PENDING_JOBS {
            let url = if index == 1 {
                old_url.to_owned()
            } else {
                format!("https://i.ytimg.com/vi/scroll-{index}/art.jpg")
            };
            assert_eq!(store.texture(&ctx, &url, [64.0, 64.0]), ArtworkState::Loading);
        }
        assert_eq!(store.stats().pending, MAX_PENDING_JOBS);
        assert_eq!(store.texture(&ctx, gate_url, [64.0, 64.0]), ArtworkState::Loading);
        // One more visible request must evict the oldest scrolled-away queued job.
        assert_eq!(store.texture(&ctx, new_url, [64.0, 64.0]), ArtworkState::Loading);
        assert!(store.stats().cancelled >= 1, "oldest scrolled job cancelled");
        open_gate(&fetcher);
        assert!(
            wait_for(
                || {
                    let gate_ready = matches!(
                        store.texture(&ctx, gate_url, [64.0, 64.0]),
                        ArtworkState::Ready { .. }
                    );
                    let new_ready = matches!(
                        store.texture(&ctx, new_url, [64.0, 64.0]),
                        ArtworkState::Ready { .. }
                    );
                    gate_ready && new_ready && store.stats().pending == 0
                },
                8
            ),
            "cancelled queue drains; stats={:?}",
            store.stats()
        );
        let calls = fetcher.calls();
        assert!(calls.iter().any(|url| url == gate_url));
        assert!(calls.iter().any(|url| url == new_url));
        assert!(!calls.iter().any(|url| url == old_url), "cancelled job never fetched: {calls:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn raw_cache_avoids_refetch_and_legacy_png_stays_readable() {
        let root = temp_dir("raw-cache");
        let png = test_png(128, 64);
        let ctx = Context::default();
        let url = "https://i.ytimg.com/vi/cached/art.jpg";
        let fetcher = Arc::new(StaticFetcher::new(png.clone()));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), Some(root.clone()));
        store.set_worker_count(1);
        assert_eq!(store.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Loading);
        assert!(
            wait_for(
                || {
                    matches!(store.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Ready { .. })
                        && store.stats().cache_writes == 1
                },
                5
            ),
            "first load ready and raw cache written"
        );
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(root.join(format!("{:016x}.img", raw_key_hash(url)))).unwrap(), png);
        assert!(
            !root.join(format!("{:016x}.png", key_hash(&ArtworkKey::new(url, [64, 64])))).exists()
        );

        // Warm raw cache decodes at the requested display size without fetching.
        let fetcher2 = Arc::new(StaticFetcher::new(png.clone()));
        let mut store2 = ArtworkStore::with_fetcher(fetcher2.clone(), Some(root.clone()));
        store2.set_worker_count(1);
        let small = "https://i.ytimg.com/vi/cached/art.jpg";
        assert_ne!(store2.texture(&ctx, small, [63.0, 31.0]), ArtworkState::Failed);
        assert!(wait_for(
            || match store2.texture(&ctx, small, [63.0, 31.0]) {
                ArtworkState::Ready { width, height, .. } => {
                    assert_eq!((width, height), (63, 31));
                    true
                }
                _ => false,
            },
            5
        ));
        assert_eq!(fetcher2.calls.load(Ordering::SeqCst), 0);
        let stats2 = store2.stats();
        assert_eq!(stats2.cache_hits, 1);
        assert_eq!(stats2.decodes, 1);
        assert_eq!(stats2.cache_writes, 0);

        // Corrupt raw entry is dropped and refetched.
        let raw_path = root.join(format!("{:016x}.img", raw_key_hash(url)));
        fs::write(&raw_path, b"broken").unwrap();
        let fetcher3 = Arc::new(StaticFetcher::new(png.clone()));
        let mut store3 = ArtworkStore::with_fetcher(fetcher3.clone(), Some(root.clone()));
        store3.set_worker_count(1);
        assert_eq!(store3.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Loading);
        // Ready is published before the cache file is written; wait for both.
        assert!(wait_for(
            || matches!(store3.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Ready { .. })
                && store3.stats().cache_writes == 1,
            5
        ));
        assert_eq!(fetcher3.calls.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&raw_path).unwrap(), png);

        // Legacy size-keyed PNG cache hit works without fetching.
        let legacy_url = "https://i.ytimg.com/vi/legacy-hit/art.jpg";
        let legacy_key = ArtworkKey::new(legacy_url, [64, 64]);
        let cache = DiskCache::new(&root, DISK_BUDGET_BYTES);
        fs::write(cache.legacy_path_for(&legacy_key), &png).unwrap();
        let fetcher4 = Arc::new(StaticFetcher::new(png));
        let mut store4 = ArtworkStore::with_fetcher(fetcher4.clone(), Some(root.clone()));
        store4.set_worker_count(1);
        assert_ne!(store4.texture(&ctx, legacy_url, [64.0, 64.0]), ArtworkState::Failed);
        assert!(wait_for(
            || matches!(store4.texture(&ctx, legacy_url, [64.0, 64.0]), ArtworkState::Ready { .. }),
            5
        ));
        assert_eq!(fetcher4.calls.load(Ordering::SeqCst), 0);
        assert_eq!(store4.stats().cache_hits, 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn home_page_batch_counts_decodes_writes_and_zero_png_encodes() {
        const COVERS: usize = 14;
        let root = temp_dir("home-counts");
        let png = test_png(96, 96);
        let ctx = Context::default();
        let urls: Vec<String> = (0..COVERS)
            .map(|index| format!("https://i.ytimg.com/vi/home{index}/art.jpg"))
            .collect();
        let fetcher = Arc::new(StaticFetcher::new(png.clone()));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), Some(root.clone()));
        store.set_worker_count(2);
        for url in &urls {
            assert_eq!(store.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Loading);
        }
        assert!(
            wait_for(
                || {
                    let mut ready = 0;
                    for url in &urls {
                        if matches!(
                            store.texture(&ctx, url, [64.0, 64.0]),
                            ArtworkState::Ready { .. }
                        ) {
                            ready += 1;
                        }
                    }
                    ready == COVERS && store.stats().cache_writes == COVERS as u64
                },
                10
            ),
            "cold batch stats={:?}",
            store.stats()
        );
        let cold = store.stats();
        assert_eq!(cold.decoded, COVERS as u64);
        assert_eq!(cold.decodes, COVERS as u64);
        assert_eq!(cold.cache_writes, COVERS as u64);
        assert_eq!(cold.cache_hits, 0);
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), COVERS);
        let png_files = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("png"))
            .count();
        let raw_files = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("img"))
            .count();
        assert_eq!(png_files, 0, "no PNG re-encode in the hot path");
        assert_eq!(raw_files, COVERS);

        // Warm batch: same raw files are decoded at display size, no fetch/write.
        let fetcher2 = Arc::new(StaticFetcher::new(png));
        let mut warm = ArtworkStore::with_fetcher(fetcher2.clone(), Some(root.clone()));
        warm.set_worker_count(2);
        // A cover whose decoded copy is on disk already is there at once.
        for url in &urls {
            assert_ne!(warm.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Failed);
        }
        assert!(
            wait_for(
                || {
                    let mut ready = 0;
                    for url in &urls {
                        if matches!(
                            warm.texture(&ctx, url, [64.0, 64.0]),
                            ArtworkState::Ready { .. }
                        ) {
                            ready += 1;
                        }
                    }
                    ready == COVERS
                },
                10
            ),
            "warm batch stats={:?}",
            warm.stats()
        );
        let warm_stats = warm.stats();
        assert_eq!(fetcher2.calls.load(Ordering::SeqCst), 0);
        assert_eq!(warm_stats.cache_hits, COVERS as u64);
        assert_eq!(warm_stats.decodes, COVERS as u64);
        assert_eq!(warm_stats.cache_writes, 0);
        let _ = fs::remove_dir_all(&root);
    }

    /// Passes egui was asked for while `store` draws `urls` once a pass, for
    /// `passes` passes with time for the workers in between.
    fn passes_asked(store: &mut ArtworkStore, urls: &[&str], passes: usize) -> (usize, usize) {
        let ctx = Context::default();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let mut ready = 0;
        // egui's own start-up frames are over before counting.
        for _ in 0..3 {
            ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        }
        ctx.set_request_repaint_callback(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        });
        for pass in 0..passes {
            let mut drawn = 0;
            let mut output = ctx.run_ui(Default::default(), |ui| {
                for url in urls {
                    let state = store.texture(ui.ctx(), url, [64.0, 64.0]);
                    drawn += usize::from(matches!(state, ArtworkState::Ready { .. }));
                }
            });
            output.textures_delta.clear();
            // The second half: everything has had time to arrive.
            if pass == passes / 2 {
                asked.store(0, Ordering::SeqCst);
            }
            ready = drawn;
            std::thread::sleep(Duration::from_millis(5));
        }
        (asked.load(Ordering::SeqCst), ready)
    }

    #[test]
    fn hiding_keeps_the_covers_on_screen_within_a_bound() {
        let ctx = Context::default();
        let mut store = ArtworkStore::new();
        let url = |name: &str| format!("https://i.ytimg.com/vi/{name}/0.jpg");
        let image = |side: usize| ColorImage::filled([side, side], egui::Color32::WHITE);
        let frame_at = |store: &mut ArtworkStore, draw: &[&str], side: f32| {
            let mut ready = Vec::new();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                for name in draw {
                    let state = store.texture(ui.ctx(), &url(name), [side, side]);
                    ready.push(matches!(state, ArtworkState::Ready { .. }));
                }
            });
            output.textures_delta.clear();
            ready
        };
        let frame = |store: &mut ArtworkStore, draw: &[&str]| frame_at(store, draw, 64.0);
        frame(&mut store, &[]);
        store.preload(&ctx, &url("gone"), image(64));
        store.preload(&ctx, &url("shown"), image(64));
        for _ in 0..3 {
            assert_eq!(frame(&mut store, &["shown"]), [true]);
        }
        store.release_hidden();
        // The shell then names the hidden budget: the covers stay.
        store.set_memory_budget_for_window_state(1280, 720, true);
        assert_eq!(frame(&mut store, &["shown", "gone"]), [true, false]);
        store.set_memory_budget_for_window(1280, 720);
        assert_eq!(frame(&mut store, &["shown"]), [true], "no placeholder on return");

        // Past the bound only the newest are kept: three of five 4 MiB covers.
        store.set_memory_budget(64 * 1024 * 1024);
        let big = ["a", "b", "c", "d", "e"];
        for name in big {
            store.preload(&ctx, &url(name), image(1024));
        }
        frame_at(&mut store, &big, 1024.0);
        store.release_hidden();
        let kept = frame_at(&mut store, &big, 1024.0);
        assert_eq!(kept.iter().filter(|ready| **ready).count(), 3);
        // A lost device keeps nothing.
        store.release_resources();
        assert_eq!(frame(&mut store, &["shown"]), [false]);
    }

    /// The busy loop of a hidden window: a store released and then drawn
    /// decoded a picture, dropped it, and was woken to ask again, for ever.
    #[test]
    fn a_hidden_store_asks_for_nothing_and_loses_no_picture() {
        let fetcher = Arc::new(StaticFetcher::new(test_png(64, 64)));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        let urls = ["https://i.ytimg.com/vi/a/0.jpg", "https://i.ytimg.com/vi/b/0.jpg"];
        store.release_resources();
        assert_eq!(passes_asked(&mut store, &urls, 40), (0, 0));
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 0);
        store.set_memory_budget_for_window(1280, 720);
        assert_eq!(passes_asked(&mut store, &urls, 100), (0, 2));
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
    }

    /// The same loop with a window on screen: pictures that do not all fit.
    #[test]
    fn pictures_on_screen_stay_although_they_exceed_the_budget() {
        for budget in [1000, 64 * 64 * 4 + 512] {
            let fetcher = Arc::new(StaticFetcher::new(test_png(64, 64)));
            let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
            store.set_memory_budget(budget);
            let urls = ["https://i.ytimg.com/vi/a/0.jpg", "https://i.ytimg.com/vi/b/0.jpg"];
            assert_eq!(passes_asked(&mut store, &urls, 100), (0, 2), "{budget}");
            assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2, "{budget}");
            // Off the screen they go back down to the budget.
            let _ = passes_asked(&mut store, &[], 4);
            store.set_memory_budget(budget);
            assert!(store.stats().memory_bytes <= budget, "{budget}");
        }
    }

    #[test]
    fn memory_cache_is_lru_and_bounded() {
        let ctx = Context::default();
        let mut cache = MemoryCache::new(4 * 64 * 64 * 4 + 512);
        for i in 0..5 {
            let image = ColorImage::filled([64, 64], Color32::from_rgb(i as u8, 0, 0));
            let handle = ctx.load_texture(format!("t{i}"), image, TextureOptions::LINEAR);
            cache.insert(
                ArtworkKey::new(format!("https://i.ytimg.com/{i}.jpg"), [64, 64]),
                handle,
                64,
                64,
            );
        }
        assert!(cache.bytes <= cache.budget);
        assert!(cache.entries.len() <= 4, "oldest entries evicted: {}", cache.entries.len());
        // Touch the first key to make it recent, then insert another and ensure
        // the touched key survives.
        let first = ArtworkKey::new("https://i.ytimg.com/0.jpg", [64, 64]);
        let _ = cache.get(&first);
        let image = ColorImage::filled([64, 64], Color32::BLACK);
        let handle = ctx.load_texture("t6", image, TextureOptions::LINEAR);
        cache.insert(ArtworkKey::new("https://i.ytimg.com/6.jpg", [64, 64]), handle, 64, 64);
        assert!(cache.entries.len() <= 4);
    }

    #[test]
    fn window_budget_scales_and_clamps() {
        assert_eq!(memory_budget_for_window(1280, 800), MIN_MEMORY_BUDGET_BYTES);
        assert_eq!(memory_budget_for_window(1920, 1080), 1920 * 1080 * 4 * 2);
        assert_eq!(memory_budget_for_window(3840, 2160), MAX_MEMORY_BUDGET_BYTES);
        assert_eq!(memory_budget_for_window(7680, 4320), MAX_MEMORY_BUDGET_BYTES);
        assert_eq!(memory_budget_for_window_state(3840, 2160, false), MAX_MEMORY_BUDGET_BYTES);
        assert_eq!(memory_budget_for_window_state(3840, 2160, true), HIDDEN_MEMORY_BUDGET_BYTES);
        assert_eq!(memory_budget_for_window_state(1280, 800, true), 0);
        let mut store = ArtworkStore::default();
        store.set_memory_budget_for_window_state(3840, 2160, false);
        assert_eq!(store.memory_budget(), MAX_MEMORY_BUDGET_BYTES);
        store.set_memory_budget_for_window_state(1280, 800, true);
        assert_eq!(store.memory_budget(), HIDDEN_MEMORY_BUDGET_BYTES);
        store.release_resources();
        assert_eq!(store.memory_budget(), HIDDEN_MEMORY_BUDGET_BYTES);
    }

    #[test]
    fn store_decodes_off_thread_wakes_and_caches() {
        let bytes = test_png(128, 128);
        let fetcher = Arc::new(StaticFetcher::new(bytes.clone()));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        store.set_worker_count(1);
        let ctx = Context::default();
        let url = "https://i.ytimg.com/vi/abc/art.jpg";
        let started = Instant::now();
        let first = store.texture(&ctx, url, [64.0, 64.0]);
        assert_eq!(first, ArtworkState::Loading);
        assert!(started.elapsed() < Duration::from_millis(100), "request must not block the UI");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = first;
        while !matches!(state, ArtworkState::Ready { .. }) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            state = store.texture(&ctx, url, [64.0, 64.0]);
        }
        match state {
            ArtworkState::Ready { width, height, .. } => {
                assert_eq!((width, height), (64, 64));
            }
            other => panic!("expected ready texture, got {other:?}"),
        }
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
        let stats = store.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.decoded, 1);
        // A second request at the same quantized size hits the cache.
        assert!(matches!(store.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Ready { .. }));
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
        // A backdrop request the cached copy covers reuses it.
        match store.texture_reusing_cached(&ctx, url, [48.0, 30.0]) {
            ArtworkState::Ready { width, height, .. } => assert_eq!((width, height), (64, 64)),
            other => panic!("expected reused texture, got {other:?}"),
        }
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.stats().decoded, 1);
        // Disallowed URLs never reach the fetcher.
        assert_eq!(
            store.texture(&ctx, "https://example.com/x.jpg", [64.0, 64.0]),
            ArtworkState::Failed
        );
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
    }

    struct DelayedFetcher {
        bytes: Vec<u8>,
        delay: Duration,
        calls: Mutex<Vec<String>>,
        active: std::sync::atomic::AtomicUsize,
        max_active: std::sync::atomic::AtomicUsize,
        fail_contains: Option<(String, ImageError)>,
    }

    impl DelayedFetcher {
        fn new(bytes: Vec<u8>, delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                bytes,
                delay,
                calls: Mutex::new(Vec::new()),
                active: std::sync::atomic::AtomicUsize::new(0),
                max_active: std::sync::atomic::AtomicUsize::new(0),
                fail_contains: None,
            })
        }

        fn failing(bytes: Vec<u8>, needle: &str) -> Arc<Self> {
            Arc::new(Self {
                bytes,
                delay: Duration::ZERO,
                calls: Mutex::new(Vec::new()),
                active: std::sync::atomic::AtomicUsize::new(0),
                max_active: std::sync::atomic::AtomicUsize::new(0),
                fail_contains: Some((needle.to_owned(), ImageError::Http("HTTP 404".into()))),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ArtworkFetcher for DelayedFetcher {
        fn fetch(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, ImageError> {
            self.calls.lock().unwrap().push(url.to_owned());
            if let Some((needle, error)) = &self.fail_contains
                && url.contains(needle)
            {
                return Err(error.clone());
            }
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            if self.bytes.len() > max_bytes {
                return Err(ImageError::TooLarge);
            }
            Ok(self.bytes.clone())
        }
    }

    #[test]
    fn display_urls_pick_right_sized_google_and_youtube_variants() {
        let google = "https://yt3.googleusercontent.com/abc=w544-h544-l90-rj";
        assert_eq!(
            fetch_url(google, [120, 120]),
            "https://yt3.googleusercontent.com/abc=w120-h120-l90-rj"
        );
        assert_eq!(
            fetch_url(google, [150, 150]),
            "https://yt3.googleusercontent.com/abc=w160-h160-l90-rj"
        );
        assert_eq!(
            fetch_url(google, [200, 200]),
            "https://yt3.googleusercontent.com/abc=w226-h226-l90-rj"
        );
        assert_eq!(
            fetch_url("https://yt3.ggpht.com/a=s88-c-k", [120, 120]),
            "https://yt3.ggpht.com/a=s120-c-k"
        );
        assert_eq!(
            fetch_url("https://lh3.googleusercontent.com/a=w240", [96, 96]),
            "https://lh3.googleusercontent.com/a=w120"
        );
        let video = "https://i.ytimg.com/vi/abc/hqdefault.jpg?sqp=sig";
        assert_eq!(fetch_url(video, [40, 40]), "https://i.ytimg.com/vi/abc/mqdefault.jpg?sqp=sig");
        assert_eq!(fetch_url(video, [300, 300]), video);
        assert_eq!(
            fetch_url(video, [600, 600]),
            "https://i.ytimg.com/vi/abc/maxresdefault.jpg?sqp=sig"
        );
        assert_eq!(
            fetch_url("https://i.ytimg.com/vi/abc/art.jpg", [40, 40]),
            "https://i.ytimg.com/vi/abc/art.jpg"
        );
    }

    #[test]
    fn sized_variant_falls_back_to_original_url_when_the_host_404s() {
        let bytes = test_png(128, 128);
        let fetcher = DelayedFetcher::failing(bytes, "mqdefault.jpg");
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        let ctx = Context::default();
        let url = "https://i.ytimg.com/vi/fallback/hqdefault.jpg";
        assert_eq!(store.texture(&ctx, url, [40.0, 40.0]), ArtworkState::Loading);
        assert!(wait_for(
            || matches!(store.texture(&ctx, url, [40.0, 40.0]), ArtworkState::Ready { .. }),
            5
        ));
        let calls = fetcher.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].contains("mqdefault.jpg"));
        assert_eq!(calls[1], url, "original URL is retried after a 404 variant");
    }

    #[test]
    fn decode_512_cover_to_card_size_is_fast() {
        let png = test_png(512, 512);
        let limits = DecodeLimits::default();
        let started = Instant::now();
        let mut last = None;
        for _ in 0..5 {
            last = Some(decode_artwork(&png, [176, 176], &limits).expect("decode"));
        }
        let average = started.elapsed() / 5;
        assert_eq!(last.expect("decoded").resolution(), [176, 176]);
        println!("MEASURE decode 512x512 -> 176x176 average={average:?}");
        assert!(average < Duration::from_millis(1000), "decode too slow: {average:?}");
    }

    #[test]
    fn prefetch_runs_in_parallel_and_revisit_uses_disk_without_fetching() {
        let root = temp_dir("prefetch-speed");
        let png = test_png(96, 96);
        let urls: Vec<String> =
            (0..8).map(|i| format!("https://i.ytimg.com/vi/fast{i}/art.jpg")).collect();
        let requests: Vec<ArtworkRequest> =
            urls.iter().map(|url| ArtworkRequest::new(url.clone(), [160.0, 160.0])).collect();
        let ctx = Context::default();
        let fetcher = DelayedFetcher::new(png.clone(), Duration::from_millis(200));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), Some(root.clone()));
        let started = Instant::now();
        assert_eq!(store.prefetch(&ctx, &requests), 8);
        assert!(
            started.elapsed() < Duration::from_millis(80),
            "prefetch must not block the UI thread"
        );
        assert!(wait_for(
            || {
                store.pump(&ctx);
                store.stats().decoded == 8 && store.stats().cache_writes == 8
            },
            6
        ));
        let cold = started.elapsed();
        let max_active = fetcher.max_active.load(Ordering::SeqCst);
        assert!(max_active >= 2, "prefetch workers must run in parallel, max={max_active}");
        assert!(cold < Duration::from_millis(1600), "cold prefetch took {cold:?}");
        // Wait until the decode-ready cache files are also written.
        assert!(wait_for(
            || {
                fs::read_dir(&root)
                    .map(|entries| {
                        entries
                            .flatten()
                            .filter(|e| {
                                e.path().extension().and_then(|x| x.to_str()) == Some("rgba")
                            })
                            .count()
                    })
                    .unwrap_or(0)
                    == 8
            },
            4
        ));
        // The prefetched texture is ready to paint without a widget request.
        let first = urls[0].as_str();
        assert!(matches!(store.texture(&ctx, first, [150.0, 150.0]), ArtworkState::Ready { .. }));

        // Second visit: new store, same disk cache, still-delayed fetcher. No
        // network call is made and decode-ready textures arrive much faster.
        let fetcher2 = DelayedFetcher::new(png, Duration::from_millis(200));
        let mut warm = ArtworkStore::with_fetcher(fetcher2.clone(), Some(root.clone()));
        let started = Instant::now();
        assert_eq!(warm.prefetch(&ctx, &requests), 8);
        assert!(wait_for(
            || {
                warm.pump(&ctx);
                warm.stats().decoded == 8
            },
            5
        ));
        let cached = started.elapsed();
        assert!(fetcher2.calls().is_empty(), "warm prefetch fetched: {:?}", fetcher2.calls());
        assert_eq!(warm.stats().cache_hits, 8);
        assert!(cached < cold, "warm {cached:?} should beat cold {cold:?}");
        println!(
            "MEASURE prefetch 8 covers (200ms fake server): max_parallel={max_active} cold={cold:?} cached={cached:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prefetch_only_queues_and_never_drains_or_uploads_before_first_paint() {
        let png = test_png(64, 64);
        let fetcher = DelayedFetcher::new(png, Duration::from_millis(10));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        store.set_worker_count(4);
        let ctx = Context::default();
        // egui's own start-up frames are over before checking the first paint.
        for _ in 0..2 {
            ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        }
        let requests: Vec<ArtworkRequest> = (0..32)
            .map(|i| {
                ArtworkRequest::new(
                    format!("https://i.ytimg.com/vi/pre{i}/hqdefault.jpg"),
                    [176.0, 176.0],
                )
            })
            .collect();
        let started = Instant::now();
        assert_eq!(store.prefetch(&ctx, &requests), 32);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_millis(50), "prefetch blocked the UI thread: {elapsed:?}");
        assert_eq!(store.stats().decoded, 0, "prefetch uploaded a texture synchronously");
        // Let the workers finish while nothing drains their results.
        assert!(wait_for(|| fetcher.calls().len() == 32, 5));
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(store.stats().decoded, 0, "prefetch drained finished textures");
        assert_eq!(store.stats().entries, 0, "prefetch populated the texture cache");
        // The first frame has no textures queued by prefetch and stays fast;
        // uploads wait for the normal draw pass.
        let frame_started = Instant::now();
        let mut output = ctx.run_ui(Default::default(), |_| {});
        let frame_time = frame_started.elapsed();
        assert!(
            output.textures_delta.set.is_empty(),
            "prefetch queued textures into the first paint: {}",
            output.textures_delta.set.len()
        );
        assert!(frame_time < Duration::from_millis(100), "first frame took {frame_time:?}");
        output.textures_delta.clear();
        // Draining now happens on the UI thread inside a pass, with a per-pass
        // upload budget rather than all 32 textures at once.
        store.pump(&ctx);
        assert_eq!(store.stats().decoded, UPLOADS_PER_PASS as u64);
        assert_eq!(store.stats().pending, 32 - UPLOADS_PER_PASS);
        let mut passes = 0;
        while store.stats().pending > 0 && passes < 64 {
            let mut output = ctx.run_ui(Default::default(), |_| {});
            output.textures_delta.clear();
            store.pump(&ctx);
            passes += 1;
        }
        assert_eq!(store.stats().decoded, 32);
        assert_eq!(store.stats().pending, 0);
        assert_eq!(store.stats().entries, 32);
    }

    #[test]
    fn upload_budget_caps_count_bytes_and_time_per_pass() {
        const { assert!(UPLOADS_PER_PASS <= 2 && MAX_UPLOADS_PER_PASS <= 8) };
        const { assert!(FRAME_BUDGET.as_millis() <= 1) };
        let fetcher = Arc::new(StaticFetcher::new(test_png(32, 32)));
        let mut store = ArtworkStore::with_fetcher(fetcher, None);
        store.uploads = (7, 1);
        assert!(!store.upload_budget_spent(7));
        store.uploaded_bytes = UPLOAD_BYTES;
        assert!(store.upload_budget_spent(7));
        store.uploaded_bytes = 0;
        store.spent = (7, FRAME_BUDGET);
        assert!(store.upload_budget_spent(7));
        store.spent = (6, FRAME_BUDGET);
        store.uploads = (7, UPLOADS_PER_PASS);
        assert!(store.upload_budget_spent(7));
        // A context that never ran a pass is not throttled (no frame to protect).
        assert!(!store.upload_budget_spent(0));
    }

    #[test]
    fn covers_upload_at_most_budget_per_pass_and_drain_across_frames() {
        let png = test_png(96, 96);
        let fetcher = DelayedFetcher::new(png, Duration::from_millis(5));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        store.set_worker_count(4);
        let ctx = Context::default();
        for _ in 0..2 {
            ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        }
        let requests: Vec<ArtworkRequest> = (0..10)
            .map(|i| {
                ArtworkRequest::new(
                    format!("https://i.ytimg.com/vi/frame{i}/hqdefault.jpg"),
                    [96.0, 96.0],
                )
            })
            .collect();
        assert_eq!(store.prefetch(&ctx, &requests), 10);
        assert!(wait_for(|| fetcher.calls().len() == 10, 5));
        std::thread::sleep(Duration::from_millis(30));
        let mut uploads_per_pass = Vec::new();
        for _ in 0..500 {
            if store.stats().pending == 0 {
                break;
            }
            // A debug build on a loaded machine is still decoding.
            std::thread::sleep(Duration::from_millis(5));
            let mut output = ctx.run_ui(Default::default(), |_| {});
            let before = store.stats().decoded;
            store.pump(&ctx);
            let uploaded = (store.stats().decoded - before) as usize;
            assert!(uploaded <= MAX_UPLOADS_PER_PASS, "pass uploaded {uploaded} textures");
            uploads_per_pass.push(uploaded);
            output.textures_delta.clear();
        }
        assert_eq!(store.stats().decoded, 10);
        assert_eq!(store.stats().pending, 0);
        // The first batch is at the floor; a loaded machine's time budget may
        // make it smaller still.
        assert!(
            uploads_per_pass
                .iter()
                .find(|count| **count > 0)
                .is_some_and(|n| *n <= UPLOADS_PER_PASS)
        );
        assert!(uploads_per_pass.iter().filter(|count| **count > 0).count() >= 2);
    }

    #[test]
    fn offline_cancels_prefetch_and_skips_new_prefetch_until_online() {
        let png = test_png(64, 64);
        let fetcher = DelayedFetcher::new(png.clone(), Duration::from_millis(100));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        store.set_worker_count(2);
        let ctx = Context::default();
        let requests: Vec<ArtworkRequest> = (0..8)
            .map(|i| {
                ArtworkRequest::new(format!("https://i.ytimg.com/vi/off{i}/art.jpg"), [64.0, 64.0])
            })
            .collect();
        assert_eq!(store.prefetch(&ctx, &requests), 8);
        assert!(wait_for(|| !fetcher.calls().is_empty(), 2));
        store.set_offline(true);
        assert_eq!(store.stats().pending, 0, "prefetch cancelled when going offline");
        assert!(store.stats().cancelled >= 6);
        let calls_when_offline = fetcher.calls().len();
        assert!(calls_when_offline <= 2, "only in-flight fetches finish: {calls_when_offline}");
        let more = [ArtworkRequest::new("https://i.ytimg.com/vi/offline2/art.jpg", [64.0, 64.0])];
        assert_eq!(store.prefetch(&ctx, &more), 0);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(fetcher.calls().len(), calls_when_offline, "offline sent no new fetch");
        store.set_offline(false);
        assert_eq!(store.prefetch(&ctx, &more), 1);
        assert!(wait_for(
            || {
                store.pump(&ctx);
                store.stats().decoded >= 1
            },
            4
        ));
    }

    #[test]
    fn offline_visible_request_still_serves_from_disk_cache() {
        let root = temp_dir("offline-disk");
        let png = test_png(96, 96);
        let url = "https://i.ytimg.com/vi/disk/art.jpg";
        let ctx = Context::default();
        let online = DelayedFetcher::new(png.clone(), Duration::ZERO);
        let mut store = ArtworkStore::with_fetcher(online.clone(), Some(root.clone()));
        assert_eq!(store.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Loading);
        assert!(wait_for(
            || matches!(store.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Ready { .. })
                && store.stats().cache_writes == 1,
            4
        ));
        // The decode-ready copy is written after the raw one.
        let disk = DiskCache::new(root.clone(), DISK_BUDGET_BYTES);
        let decoded = disk.decoded_path_for(&ArtworkKey::new(url, [64, 64]));
        assert!(wait_for(|| decoded.exists(), 4));
        let offline = DelayedFetcher::new(png, Duration::from_millis(500));
        let mut store = ArtworkStore::with_fetcher(offline.clone(), Some(root.clone()));
        store.set_offline(true);
        assert!(wait_for(
            || matches!(store.texture(&ctx, url, [64.0, 64.0]), ArtworkState::Ready { .. }),
            4
        ));
        assert!(offline.calls().is_empty(), "disk cache should serve without network");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn http_fetcher_reuses_one_keep_alive_connection() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("one connection");
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut served = 0usize;
            let mut buffered = Vec::new();
            while served < 2 {
                let mut chunk = [0u8; 512];
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buffered.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
                while let Some(pos) = buffered.windows(4).position(|w| w == b"\r\n\r\n") {
                    buffered.drain(..pos + 4);
                    let body = b"img";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                        body.len()
                    );
                    if stream.write_all(response.as_bytes()).is_err()
                        || stream.write_all(body).is_err()
                    {
                        return served;
                    }
                    let _ = stream.flush();
                    served += 1;
                    if served == 2 {
                        break;
                    }
                }
            }
            served
        });
        let fetcher = HttpArtworkFetcher::new();
        let url = format!("http://{addr}/a");
        assert_eq!(fetcher.fetch(&url, 1024).unwrap(), b"img");
        assert_eq!(fetcher.fetch(&url, 1024).unwrap(), b"img");
        assert_eq!(server.join().unwrap(), 2);
    }

    fn pass(ctx: &Context, draw: impl FnMut(&mut egui::Ui)) {
        ctx.run_ui(Default::default(), draw).textures_delta.clear();
    }

    fn art(tag: &str, index: usize) -> String {
        format!("https://i.ytimg.com/vi/{tag}{index}/art.jpg")
    }

    /// One worker of each kind, its fetch held at `/gate`.
    fn gated(ctx: &Context) -> (ArtworkStore, Arc<RecordingFetcher>) {
        let fetcher = Arc::new(RecordingFetcher::with_gate(test_png(64, 64), "/gate"));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), None);
        store.set_worker_count(1);
        pass(ctx, |_| {});
        pass(ctx, |ui| {
            let _ = store.texture(ui.ctx(), &art("gate", 0), [64.0, 64.0]);
        });
        assert!(wait_for(|| fetcher.calls().len() == 1, 3));
        (store, fetcher)
    }

    #[test]
    fn covers_on_screen_are_fetched_in_drawing_order_before_prefetch() {
        let ctx = Context::default();
        let (mut store, fetcher) = gated(&ctx);
        store.prefetch(&ctx, &[ArtworkRequest::new(art("later", 0), [64.0, 64.0])]);
        pass(&ctx, |ui| {
            for index in 0..3 {
                let _ = store.texture(ui.ctx(), &art("seen", index), [64.0, 64.0]);
            }
        });
        std::thread::sleep(Duration::from_millis(30));
        open_gate(&fetcher);
        assert!(wait_for(|| fetcher.calls().len() == 5, 5));
        assert_eq!(
            fetcher.calls()[1..],
            [art("seen", 0), art("seen", 1), art("seen", 2), art("later", 0)]
        );
    }

    #[test]
    fn covers_scrolled_away_are_never_fetched() {
        let ctx = Context::default();
        let (mut store, fetcher) = gated(&ctx);
        pass(&ctx, |ui| {
            let _ = store.texture(ui.ctx(), &art("gone", 0), [64.0, 64.0]);
        });
        std::thread::sleep(Duration::from_millis(30));
        for _ in 0..4 {
            pass(&ctx, |ui| {
                let _ = store.texture(ui.ctx(), &art("stays", 0), [64.0, 64.0]);
            });
        }
        assert_eq!(store.stats().cancelled, 1);
        open_gate(&fetcher);
        assert!(wait_for(
            || {
                // Uploads are budgeted per pass: each look needs a new one.
                pass(&ctx, |_| {});
                store.pump(&ctx);
                store.stats().pending == 0
            },
            5
        ));
        assert!(!fetcher.calls().contains(&art("gone", 0)), "{:?}", fetcher.calls());
    }

    /// The disk cache of `count` covers at 64 pixels, filled by scroll-ahead.
    fn filled(tag: &str, count: usize) -> (PathBuf, Vec<ArtworkRequest>) {
        let root = temp_dir(tag);
        let fetcher = Arc::new(StaticFetcher::new(test_png(64, 64)));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), Some(root.clone()));
        let ctx = Context::default();
        let requests: Vec<ArtworkRequest> =
            (0..count).map(|i| ArtworkRequest::new(art(tag, i), [64.0, 64.0])).collect();
        assert_eq!(store.prefetch_ahead(&ctx, 1, &requests), count);
        assert_eq!(store.prefetch_ahead(&ctx, 1, &requests), 0, "asked once");
        let disk = DiskCache::new(root.clone(), DISK_BUDGET_BYTES);
        assert!(wait_for(
            || {
                store.pump(&ctx);
                store.stats().pending == 0
                    && requests.iter().all(|r| {
                        disk.decoded_path_for(&ArtworkKey::new(r.url.clone(), [64, 64])).exists()
                    })
            },
            5
        ));
        assert_eq!((store.stats().entries, store.stats().decoded), (0, 0), "disk only");
        assert_eq!(store.prefetch_ahead(&ctx, 1, &requests), 0, "already on disk");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), count);
        (root, requests)
    }

    /// Draws `requests` once a pass until all show: the passes it took and the
    /// longest of them.
    fn draw_until_shown(
        store: &mut ArtworkStore,
        ctx: &Context,
        requests: &[ArtworkRequest],
    ) -> (usize, Duration) {
        let mut longest = Duration::ZERO;
        for number in 1..500 {
            let mut ready = 0;
            let started = Instant::now();
            pass(ctx, |ui| {
                for r in requests {
                    let state = store.texture(ui.ctx(), &r.url, r.size);
                    ready += usize::from(matches!(state, ArtworkState::Ready { .. }));
                }
            });
            longest = longest.max(started.elapsed());
            if ready == requests.len() {
                return (number, longest);
            }
            std::thread::sleep(Duration::from_millis(7));
        }
        panic!("covers never shown: {:?}", store.stats());
    }

    #[test]
    fn cached_covers_show_within_a_few_frames_of_a_restart() {
        let (root, requests) = filled("restart", 24);
        let fetcher = Arc::new(StaticFetcher::new(test_png(64, 64)));
        let mut store = ArtworkStore::with_fetcher(fetcher.clone(), Some(root.clone()));
        let ctx = Context::default();
        pass(&ctx, |_| {});
        let (frames, _) = draw_until_shown(&mut store, &ctx, &requests);
        assert!(frames <= 20, "{frames}");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_slow_disk_never_holds_a_frame() {
        let (root, requests) = filled("slow-disk", 24);
        let fetcher = Arc::new(StaticFetcher::new(test_png(64, 64)));
        let mut store = ArtworkStore::with_fetcher(fetcher, Some(root.clone()));
        store.set_disk_read_delay(Duration::from_millis(20));
        let ctx = Context::default();
        pass(&ctx, |_| {});
        let (_, longest) = draw_until_shown(&mut store, &ctx, &requests);
        // 24 reads of 20 ms on the UI thread would be half a second.
        assert!(longest < Duration::from_millis(18), "{longest:?}");
        assert!(store.spent_this_pass() < Duration::from_millis(12));
        let ahead: Vec<ArtworkRequest> =
            (0..24).map(|i| ArtworkRequest::new(art("unseen", i), [64.0, 64.0])).collect();
        let started = Instant::now();
        store.prefetch_ahead(&ctx, 2, &ahead);
        assert!(started.elapsed() < Duration::from_millis(18));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn slow_frames_bring_uploads_back_to_the_floor() {
        let mut store =
            ArtworkStore::with_fetcher(Arc::new(StaticFetcher::new(test_png(8, 8))), None);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        store.pace(1, at(0));
        for (pass, ms, cap) in [(2, 16, 4), (3, 32, 8), (4, 48, 8), (5, 300, UPLOADS_PER_PASS)] {
            store.uploads = (pass - 1, store.upload_cap);
            store.pace(pass, at(ms));
            assert_eq!(store.upload_cap, cap, "pass {pass}");
        }
    }
}
