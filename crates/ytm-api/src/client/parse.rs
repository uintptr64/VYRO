//! Defensive parsing of YouTube Music InnerTube responses into the page models.
//!
//! The parser never panics on missing or unexpected fields and never fails a
//! whole page because one renderer is unknown: unknown structural renderers are
//! skipped and counted in [`ParseStats`], while every known sibling is kept.
//!
//! The response shapes here were verified against recorded signed-out
//! responses (`tests/fixtures/live`) and synthetic signed-in shapes
//! (`tests/fixtures/synthetic`). Signed-in reads and all write responses are
//! untested against the real service.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;
use ytm_core::VideoType;

use crate::error::ApiError;
use crate::model::{
    AccountProfile, AlbumPage, AlbumRef, ArtistPage, ArtistRef, Artwork, CoverFallback,
    EpisodeInfo, ExploreLink, ExplorePage, HistoryGroup, HistoryPage, HomePage, ItemKind,
    LibraryPage, LibrarySection, LikeState, LyricsLink, MediaItem, PageToken, PlayCount,
    PlaylistPage, PodcastDetails, QueueEntry, QueuePage, SearchFilter, SearchPage, Shelf, Track,
    music_video_type,
};

/// Bootstrap values lifted from the `music.youtube.com` shell page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BootstrapConfig {
    pub api_key: String,
    pub client_version: String,
    pub visitor_data: String,
}

/// Counts of structural renderers the parser did not recognise.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ParseStats {
    pub skipped: BTreeMap<String, u64>,
}

impl ParseStats {
    fn skip(&mut self, name: &str) {
        *self.skipped.entry(name.to_owned()).or_insert(0) += 1;
    }

    pub fn total(&self) -> u64 {
        self.skipped.values().sum()
    }
}

/// A parsed value and the renderers skipped while producing it.
#[derive(Debug)]
pub(crate) struct ParseOutcome<T> {
    pub value: T,
    pub stats: ParseStats,
}

mod podcast;
pub(crate) use podcast::{page_shape, parse_podcast};

#[derive(Default)]
struct Parser {
    stats: ParseStats,
    /// Extra text of the episode rows read so far.
    episodes: Vec<EpisodeInfo>,
}

impl Parser {
    fn new() -> Self {
        Self::default()
    }

    fn finish<T>(self, value: T) -> ParseOutcome<T> {
        ParseOutcome { value, stats: self.stats }
    }

    fn skip(&mut self, name: &str) {
        self.stats.skip(name);
    }
}

/// Extracts a JSON string field from the bootstrap HTML.
pub(crate) fn parse_bootstrap_html(html: &str) -> Result<BootstrapConfig, ApiError> {
    let api_key = html_field(html, "INNERTUBE_API_KEY")
        .filter(|v| v.len() >= 10)
        .ok_or_else(|| ApiError::Parse("INNERTUBE_API_KEY missing from shell page".to_owned()))?;
    let client_version = html_field(html, "INNERTUBE_CLIENT_VERSION")
        .or_else(|| html_field(html, "INNERTUBE_CONTEXT_CLIENT_VERSION"))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            ApiError::Parse("INNERTUBE_CLIENT_VERSION missing from shell page".to_owned())
        })?;
    let visitor_data = html_field(html, "VISITOR_DATA").unwrap_or_default();
    Ok(BootstrapConfig { api_key, client_version, visitor_data })
}

fn html_field(html: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\":\"");
    let start = html.find(&needle)? + needle.len();
    let bytes = html.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => {
                let raw = &html[start..index];
                return serde_json::from_str::<String>(&format!("\"{raw}\"")).ok();
            }
            _ => index += 1,
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Primitive field helpers
// ---------------------------------------------------------------------------

fn opt_str(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn field_str(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(opt_str)
}

/// Text of a `{simpleText}` or `{runs:[{text}]}` object, or a plain string.
fn text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(text) = value.get("simpleText").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(runs) = value.get("runs").and_then(Value::as_array) {
        let mut out = String::new();
        for run in runs {
            if let Some(text) = run.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
        return out;
    }
    String::new()
}

fn text_at(value: &Value, key: &str) -> String {
    value.get(key).map(text).unwrap_or_default()
}

fn trimmed_nonempty(text: String) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() { None } else { Some(trimmed.to_owned()) }
}

#[derive(Debug, Clone, Default)]
struct Nav {
    browse_id: Option<String>,
    page_type: Option<String>,
    watch_video: Option<String>,
    watch_playlist: Option<String>,
}

fn nav_from_endpoint(endpoint: &Value) -> Nav {
    let mut nav = Nav::default();
    if let Some(browse) = endpoint.get("browseEndpoint") {
        nav.browse_id = field_str(browse, "browseId");
        nav.page_type = browse
            .pointer(
                "/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
            )
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if let Some(watch) = endpoint.get("watchEndpoint") {
        nav.watch_video = field_str(watch, "videoId");
        nav.watch_playlist = field_str(watch, "playlistId");
    }
    if let Some(watch) = endpoint.get("watchPlaylistEndpoint") {
        nav.watch_playlist = nav.watch_playlist.or_else(|| field_str(watch, "playlistId"));
    }
    nav
}

fn merge_nav(target: &mut Nav, source: Nav) {
    if target.browse_id.is_none() {
        target.browse_id = source.browse_id;
    }
    if target.page_type.is_none() {
        target.page_type = source.page_type;
    }
    if target.watch_video.is_none() {
        target.watch_video = source.watch_video;
    }
    if target.watch_playlist.is_none() {
        target.watch_playlist = source.watch_playlist;
    }
}

fn collect_navs(value: &Value, depth: usize, out: &mut Nav) {
    if depth > 5 {
        return;
    }
    match value {
        Value::Object(map) => {
            if map.contains_key("browseEndpoint")
                || map.contains_key("watchEndpoint")
                || map.contains_key("watchPlaylistEndpoint")
            {
                merge_nav(out, nav_from_endpoint(value));
            }
            for (key, child) in map {
                if matches!(
                    key.as_str(),
                    "menu"
                        | "menuRenderer"
                        | "buttons"
                        | "thumbnail"
                        | "thumbnailRenderer"
                        | "thumbnails"
                        | "accessibility"
                        | "accessibilityData"
                ) {
                    continue;
                }
                collect_navs(child, depth + 1, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_navs(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone)]
struct RunInfo {
    text: String,
    nav: Nav,
}

fn run_infos(value: &Value) -> Vec<RunInfo> {
    let mut runs = Vec::new();
    if let Some(array) = value.get("runs").and_then(Value::as_array) {
        for run in array {
            let text = run.get("text").and_then(Value::as_str).unwrap_or_default().to_owned();
            let nav = run.get("navigationEndpoint").map(nav_from_endpoint).unwrap_or_default();
            runs.push(RunInfo { text, nav });
        }
    } else if let Some(simple) = value.get("simpleText").and_then(Value::as_str) {
        runs.push(RunInfo { text: simple.to_owned(), nav: Nav::default() });
    }
    runs
}

/// Splits runs on the `•` separator the web client uses between metadata fields.
fn bullet_segments(value: &Value) -> Vec<RunInfo> {
    let mut segments: Vec<RunInfo> = Vec::new();
    for run in run_infos(value) {
        let pieces: Vec<&str> = run.text.split('•').collect();
        if pieces.len() == 1 {
            push_segment(&mut segments, run.text, run.nav);
        } else {
            for (index, piece) in pieces.iter().enumerate() {
                let nav = if index == 0 { run.nav.clone() } else { Nav::default() };
                push_segment(&mut segments, (*piece).to_owned(), nav);
            }
        }
    }
    segments
}

fn is_joiner(text: &str) -> bool {
    let t = text.trim().trim_matches(',').to_ascii_lowercase();
    matches!(
        t.as_str(),
        "&" | "and"
            | ","
            | "feat."
            | "feat"
            | "ft."
            | "ft"
            | "featuring"
            | "with"
            | "×"
            | "x"
            | "+"
            | "/"
            | "-"
            | "–"
            | "—"
    ) || text.trim() == ","
}

fn ends_with_joiner(text: &str) -> bool {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return false;
    }
    if matches!(trimmed.chars().last(), Some('&' | ',' | '+' | '/' | '×')) {
        return true;
    }
    let last = trimmed.rsplit(char::is_whitespace).next().unwrap_or(trimmed);
    let word = last.trim_matches(['(', ')']).to_ascii_lowercase();
    matches!(
        word.as_str(),
        "and" | "feat." | "feat" | "ft." | "ft" | "featuring" | "with" | "×" | "x"
    )
}

fn append_joined(last: &mut String, piece: &str) {
    let piece = piece.trim();
    if piece.is_empty() {
        return;
    }
    if matches!(piece.chars().next(), Some(',' | '.' | ';' | ':' | ')' | ']')) {
        last.push_str(piece);
    } else {
        if !last.ends_with(' ') && !last.is_empty() {
            last.push(' ');
        }
        last.push_str(piece);
    }
}

fn push_segment(segments: &mut Vec<RunInfo>, text: String, nav: Nav) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some(last) = segments.last_mut() {
        // A joiner ("&", ",", "feat.") belongs to the previous artist field, and
        // the field after a joiner is still the same artist list, not a bullet.
        if is_joiner(trimmed) || ends_with_joiner(&last.text) {
            append_joined(&mut last.text, trimmed);
            return;
        }
        if last.nav.browse_id.is_none() && nav.browse_id.is_none() {
            // Adjacent runs without navigation are one field (e.g. "13.5M" + " subscribers").
            append_joined(&mut last.text, trimmed);
            return;
        }
    }
    segments.push(RunInfo { text: trimmed.to_owned(), nav });
}

/// Joins a card/two-row subtitle's runs, inserting a bullet at run boundaries
/// where the response forgot the explicit separator but the runs are separate
/// metadata fields (e.g. "Playlist" + "YouTube Music" + "2 songs").
fn subtitle_text(value: &Value) -> String {
    if value.is_string() || value.get("simpleText").is_some() {
        return text(value);
    }
    let Some(runs) = value.get("runs").and_then(Value::as_array) else {
        return text(value);
    };
    let mut out = String::new();
    let mut previous = "";
    for run in runs {
        let Some(piece) = run.get("text").and_then(Value::as_str) else {
            continue;
        };
        if piece.is_empty() {
            continue;
        }
        if !previous.is_empty() {
            let prev_end = previous.chars().last();
            let next_start = piece.chars().next();
            let joined_by_separator = matches!(
                prev_end,
                Some(
                    ' ' | '\t'
                        | '\n'
                        | '•'
                        | '·'
                        | '-'
                        | '–'
                        | '—'
                        | ','
                        | '&'
                        | '/'
                        | ':'
                        | ';'
                        | '.'
                        | '('
                        | '['
                ) | Some(')')
            ) || matches!(
                next_start,
                Some(' ' | '\t' | '\n' | '•' | '·' | ',' | '&' | '/' | ':' | ';' | '.' | ')' | ']')
            );
            let is_connector = is_joiner(piece) || ends_with_joiner(previous);
            if !joined_by_separator && !is_connector {
                out.push_str(" • ");
            }
        }
        out.push_str(piece);
        previous = piece;
    }
    out.trim().to_owned()
}

fn is_metadata_noise(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    if lower.ends_with(" plays")
        || lower.ends_with(" play")
        || lower.ends_with(" views")
        || lower.ends_with(" view")
        || lower.ends_with(" likes")
        || lower.ends_with(" subscribers")
    {
        return true;
    }
    if lower.contains(" plays") || lower.contains(" views") {
        return true;
    }
    parse_clock(&lower).is_some()
}

fn kind_from_label(label: &str) -> Option<ItemKind> {
    let head = label.trim().split([',', '&']).next().unwrap_or("").trim().to_ascii_lowercase();
    match head.as_str() {
        "song" | "songs" => Some(ItemKind::Song),
        "video" | "music video" | "videos" => Some(ItemKind::Video),
        "album" | "single" | "ep" | "albums" => Some(ItemKind::Album),
        "playlist" | "community playlist" => Some(ItemKind::Playlist),
        "artist" | "artists" => Some(ItemKind::Artist),
        "mix" | "mix playlist" => Some(ItemKind::Mix),
        "podcast" | "podcast show" | "shows" => Some(ItemKind::Podcast),
        "episode" | "episodes" => Some(ItemKind::Episode),
        "upload" | "uploaded song" => Some(ItemKind::Upload),
        "category" | "genre" | "mood" | "music genre" => Some(ItemKind::Category),
        _ => None,
    }
}

fn kind_from_page_type(page_type: Option<&str>) -> Option<ItemKind> {
    let page_type = page_type?;
    match page_type {
        "MUSIC_PAGE_TYPE_ALBUM" | "MUSIC_PAGE_TYPE_AUDIOBOOK" => Some(ItemKind::Album),
        "MUSIC_PAGE_TYPE_PLAYLIST" => Some(ItemKind::Playlist),
        "MUSIC_PAGE_TYPE_ARTIST" => Some(ItemKind::Artist),
        "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE" => Some(ItemKind::Podcast),
        "MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE" => Some(ItemKind::Episode),
        "MUSIC_PAGE_TYPE_TRACK_LYRICS" | "MUSIC_PAGE_TYPE_TRACK_RELATED" => None,
        _ => None,
    }
}

/// An episode's page id is `MPED` and its video id.
fn episode_video_id(kind: ItemKind, nav: &Nav) -> Option<String> {
    let id = nav.browse_id.as_deref()?.strip_prefix("MPED")?;
    (kind == ItemKind::Episode && !id.is_empty()).then(|| id.to_owned())
}

fn normalize_playlist_id(raw: &str) -> String {
    raw.strip_prefix("VL").unwrap_or(raw).to_owned()
}

// ---------------------------------------------------------------------------
// Images and durations
// ---------------------------------------------------------------------------

fn image_host_allowed(url: &str) -> bool {
    let Some((scheme, host, _)) = super::auth::parse_origin(url) else {
        return false;
    };
    if scheme != "https" {
        return false;
    }
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "ytimg.com"
        || host.ends_with(".ytimg.com")
        || host == "ggpht.com"
        || host.ends_with(".ggpht.com")
        || host == "googleusercontent.com"
        || host.ends_with(".googleusercontent.com")
        || host == "gstatic.com"
        || host.ends_with(".gstatic.com")
}

#[derive(Debug, Clone)]
struct ThumbCandidate {
    url: String,
    width: u32,
    height: u32,
    animated: bool,
    priority: u8,
}

fn normalize_image_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        trimmed.to_owned()
    };
    image_host_allowed(&url).then_some(url)
}

fn looks_animated(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("an_webp") || lower.contains(".gif") || lower.contains(".webp")
}

fn collect_thumbnail_candidates(
    value: &Value,
    depth: usize,
    imageish: bool,
    priority: u8,
    out: &mut Vec<ThumbCandidate>,
) {
    if depth > 6 {
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(raw_url) = map.get("url").and_then(Value::as_str)
                && (imageish || map.contains_key("width") || map.contains_key("height"))
                && let Some(url) = normalize_image_url(raw_url)
            {
                let width = map.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                let height = map.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                let animated = looks_animated(&url);
                out.push(ThumbCandidate { url, width, height, animated, priority });
            }
            for (key, child) in map {
                if matches!(
                    key.as_str(),
                    "menu"
                        | "menuRenderer"
                        | "navigationEndpoint"
                        | "serviceEndpoint"
                        | "buttons"
                        | "accessibility"
                        | "accessibilityData"
                        | "movingThumbnailRenderer"
                        | "movingThumbnailDetails"
                        | "richThumbnail"
                        | "videoDetails"
                        | "trackingParams"
                        | "clickTrackingParams"
                        | "loggingContext"
                ) {
                    continue;
                }
                let lower = key.to_ascii_lowercase();
                let child_imageish = imageish
                    || lower.contains("thumbnail")
                    || lower.contains("image")
                    || lower.contains("photo")
                    || lower.contains("avatar")
                    || lower.contains("cover")
                    || lower.contains("artwork")
                    || lower.contains("background")
                    || lower.contains("foreground");
                let child_priority = if lower.contains("background") {
                    priority.saturating_add(1)
                } else {
                    priority
                };
                collect_thumbnail_candidates(child, depth + 1, child_imageish, child_priority, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_thumbnail_candidates(item, depth + 1, imageish, priority, out);
            }
        }
        _ => {}
    }
}

fn thumbnail_candidates(value: &Value, imageish: bool) -> Vec<ThumbCandidate> {
    let mut out = Vec::new();
    collect_thumbnail_candidates(value, 0, imageish, 0, &mut out);
    out
}

/// Least width wanted of a video thumbnail: a card's side at 200 % scale.
const VIDEO_WANT: u32 = 544;

fn pick_thumbnail(candidates: &[ThumbCandidate], want: u32, square_only: bool) -> Option<Artwork> {
    let mut best: Option<(u32, &ThumbCandidate)> = None;
    for candidate in candidates {
        if square_only
            && (candidate.width == 0
                || candidate.height == 0
                || candidate.width.abs_diff(candidate.height) > 2)
        {
            continue;
        }
        // Google's picture hosts are asked for the drawn size later
        // (`sized_url`); video thumbnails only come in the listed sizes, and
        // one near 240 was stretched on a card.
        let want = if candidate.url.contains("ytimg.com") { want.max(VIDEO_WANT) } else { want };
        let base = if candidate.width == 0 {
            want
        } else if candidate.width <= want {
            want - candidate.width
        } else {
            (candidate.width - want) * 2
        };
        // Prefer a still cover over an animated preview when both exist.
        let score = u32::from(candidate.priority)
            .saturating_mul(100_000)
            .saturating_add(base)
            .saturating_add(if candidate.animated { 4096 } else { 0 });
        if best.as_ref().is_none_or(|(best_score, _)| score < *best_score) {
            best = Some((score, candidate));
        }
    }
    best.map(|(_, candidate)| {
        let width = if candidate.width == 0 { want } else { candidate.width };
        let height = if candidate.height == 0 { want } else { candidate.height };
        Artwork::url(candidate.url.clone(), width, height)
    })
}

fn best_thumbnail(thumbnails: &Value, want: u32) -> Option<Artwork> {
    pick_thumbnail(&thumbnail_candidates(thumbnails, true), want, false)
}

fn best_square_thumbnail(thumbnails: &Value, want: u32) -> Option<Artwork> {
    pick_thumbnail(&thumbnail_candidates(thumbnails, true), want, true)
}

/// Prefers a square image (artist avatar) over a wide header banner so the
/// circular/normal crops do not upscale a thin slice.
fn find_square_artwork(value: &Value, want: u32) -> Option<Artwork> {
    pick_thumbnail(&thumbnail_candidates(value, false), want, true)
}

fn find_artwork(value: &Value, want: u32) -> Option<Artwork> {
    pick_thumbnail(&thumbnail_candidates(value, false), want, false)
}

fn playlist_artwork(
    kind: ItemKind,
    id: &str,
    title: &str,
    artwork: Option<Artwork>,
) -> Option<Artwork> {
    if !matches!(kind, ItemKind::Playlist | ItemKind::Mix) {
        return artwork;
    }
    let cover = CoverFallback::new(id, title);
    Some(match artwork {
        Some(artwork) => artwork.with_fallback(cover),
        None => Artwork::fallback(cover),
    })
}

/// Parses a `H:MM` / `M:SS` / `H:MM:SS` clock anywhere in `text`.
fn parse_clock(text: &str) -> Option<u32> {
    for token in text.split_whitespace() {
        let token = token.trim_matches(|c: char| !c.is_ascii_digit() && c != ':');
        if !token.contains(':') {
            continue;
        }
        let parts: Vec<&str> = token.split(':').collect();
        if parts.len() < 2
            || parts.len() > 3
            || parts.iter().any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()))
        {
            continue;
        }
        let mut seconds = 0u32;
        for part in parts {
            let value: u32 = part.parse().ok()?;
            seconds = seconds.saturating_mul(60).saturating_add(value);
        }
        return Some(seconds);
    }
    None
}

fn parse_duration_words(text: &str) -> u32 {
    let lower = text.to_ascii_lowercase();
    let mut total = 0u32;
    let tokens: Vec<&str> =
        lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|s| !s.is_empty()).collect();
    for window in tokens.windows(2) {
        if let Ok(value) = window[0].parse::<u32>() {
            if window[1].starts_with("hour") {
                total = total.saturating_add(value.saturating_mul(3600));
            } else if window[1].starts_with("minute") || window[1] == "min" {
                total = total.saturating_add(value.saturating_mul(60));
            } else if window[1].starts_with("second") {
                total = total.saturating_add(value);
            }
        }
    }
    total
}

fn parse_track_count(text: &str) -> u32 {
    // Only a number directly followed by a song/track unit is a track count.
    // A header like "4 hours, 2 minutes" must not turn into "4 tracks".
    let tokens: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    for pair in tokens.windows(2) {
        if let Ok(count) = pair[0].parse::<u32>() {
            let unit = pair[1].to_ascii_lowercase();
            if unit.starts_with("song") || unit.starts_with("track") {
                return count;
            }
        }
    }
    0
}

fn parse_year(text: &str) -> Option<u32> {
    for token in text.split(|c: char| !c.is_ascii_digit()) {
        if token.len() == 4
            && let Ok(year) = token.parse::<u32>()
            && (1900..=2200).contains(&year)
        {
            return Some(year);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Play / view counts
// ---------------------------------------------------------------------------

fn unicode_digit(c: char) -> Option<u32> {
    if let Some(d) = c.to_digit(10) {
        return Some(d);
    }
    let code = c as u32;
    let ranges = [
        (0x0660, 0x0669),
        (0x06F0, 0x06F9),
        (0x0966, 0x096F),
        (0x09E6, 0x09EF),
        (0x0A66, 0x0A6F),
        (0x0AE6, 0x0AEF),
        (0x0B66, 0x0B6F),
        (0x0BE6, 0x0BEF),
        (0x0C66, 0x0C6F),
        (0x0CE6, 0x0CEF),
        (0x0D66, 0x0D6F),
        (0x1040, 0x1049),
    ];
    for (start, end) in ranges {
        if (start..=end).contains(&code) {
            return Some(code - start);
        }
    }
    None
}

fn is_number_separator(c: char) -> bool {
    matches!(c, '.' | ',' | '\'' | '’' | ' ' | '\u{a0}' | '\u{202f}' | '\u{2009}' | '\u{2007}')
}

fn decimal_candidate(compact: &str, sep: char) -> Option<usize> {
    let positions: Vec<usize> = compact.match_indices(sep).map(|(index, _)| index).collect();
    let last = *positions.last()?;
    let after = &compact[last + 1..];
    if positions.len() > 1 {
        if after.len() == 3 {
            None
        } else if after.len() == 1 || after.len() == 2 {
            Some(last)
        } else {
            None
        }
    } else if after.len() == 3 && last > 0 {
        None
    } else {
        Some(last)
    }
}

fn parse_numeric_token(token: &str) -> Option<(f64, bool)> {
    let compact: String =
        token.chars().filter(|c| !c.is_whitespace() && *c != '\'' && *c != '’').collect();
    let last_dot = compact.rfind('.');
    let last_comma = compact.rfind(',');
    let decimal = match (last_dot, last_comma) {
        (Some(dot), Some(comma)) => Some(dot.max(comma)),
        (Some(_), None) => decimal_candidate(&compact, '.'),
        (None, Some(_)) => decimal_candidate(&compact, ','),
        (None, None) => None,
    };
    let (int_part, frac_part) = match decimal {
        Some(index) => (&compact[..index], &compact[index + 1..]),
        None => (compact.as_str(), ""),
    };
    if int_part.is_empty() || frac_part.contains(['.', ',']) {
        return None;
    }
    let int_digits: String = int_part.chars().filter(|c| c.is_ascii_digit()).collect();
    let frac_digits: String = frac_part.chars().filter(|c| c.is_ascii_digit()).collect();
    if int_digits.is_empty()
        || int_digits.len() != int_part.chars().filter(|c| !matches!(c, ',' | '.')).count()
        || frac_digits.len() != frac_part.len()
    {
        return None;
    }
    let mut value = int_digits;
    let had_fraction = !frac_digits.is_empty();
    if had_fraction {
        value.push('.');
        value.push_str(&frac_digits);
    }
    let number: f64 = value.parse().ok()?;
    number.is_finite().then_some((number, had_fraction))
}

/// Splits a count label into its numeric value and the trailing unit/word.
fn scan_count_text(text: &str) -> Option<(f64, bool, &str)> {
    let mut start = None;
    for (index, c) in text.char_indices() {
        if unicode_digit(c).is_some() {
            start = Some(index);
            break;
        }
        if c.is_ascii_alphabetic() {
            return None;
        }
    }
    let start = start?;
    let mut number = String::new();
    let mut rest_start = text.len();
    let mut iter = text[start..].char_indices().peekable();
    while let Some((offset, c)) = iter.next() {
        if let Some(digit) = unicode_digit(c) {
            number.push(char::from_digit(digit, 10)?);
        } else if is_number_separator(c) {
            let next_is_digit = iter.peek().is_some_and(|(_, next)| unicode_digit(*next).is_some());
            if next_is_digit {
                number.push(c);
            } else {
                rest_start = start + offset;
                break;
            }
        } else {
            rest_start = start + offset;
            break;
        }
    }
    let (value, had_fraction) = parse_numeric_token(&number)?;
    Some((value, had_fraction, &text[rest_start..]))
}

fn magnitude_from(rest: &str) -> Option<u64> {
    let rest = rest.trim_start();
    if rest.is_empty() {
        return None;
    }
    const CJK: [(&str, u64); 18] = [
        ("백만", 1_000_000),
        ("천만", 10_000_000),
        ("십억", 1_000_000_000),
        ("百万", 1_000_000),
        ("百萬", 1_000_000),
        ("千万", 10_000_000),
        ("千萬", 10_000_000),
        ("十亿", 1_000_000_000),
        ("十億", 1_000_000_000),
        ("천", 1_000),
        ("만", 10_000),
        ("억", 100_000_000),
        ("조", 1_000_000_000_000),
        ("千", 1_000),
        ("万", 10_000),
        ("萬", 10_000),
        ("亿", 100_000_000),
        ("億", 100_000_000),
    ];
    for (token, magnitude) in CJK {
        if rest.starts_with(token) {
            return Some(magnitude);
        }
    }
    if rest.starts_with('兆') {
        return Some(1_000_000_000_000);
    }
    let word: String = rest.chars().take_while(|c| c.is_alphabetic()).collect();
    if word.is_empty() {
        return None;
    }
    let lower = word.to_lowercase();
    let magnitude = match lower.as_str() {
        "k" | "thousand" | "thousands" | "tsd" | "tausend" | "mille" | "mil" | "milhar"
        | "milhares" | "тыс" | "тысяч" | "тысячи" | "тысяча" | "tys" | "rb" | "ribu" | "bin"
        | "lakh" | "lac" | "ألف" | "الف" => 1_000,
        "m" | "mn" | "million" | "millions" | "millionen" | "mio" | "millón" | "millon"
        | "millones" | "milhão" | "milhao" | "milhões" | "milhoes" | "млн" | "миллион"
        | "миллиона" | "миллионов" | "mln" | "milyon" | "jt" | "juta" | "triệu" | "trieu"
        | "مليون" | "miljoen" | "milion" | "miliony" | "milionów" | "miljon" | "miljoonaa"
        | "miljoni" | "miljoner" => 1_000_000,
        "b"
        | "bn"
        | "billion"
        | "billions"
        | "mrd"
        | "milliard"
        | "milliards"
        | "millardo"
        | "millardos"
        | "bilhão"
        | "bilhao"
        | "bilhões"
        | "bilhoes"
        | "млрд"
        | "миллиард"
        | "миллиарда"
        | "миллиардов"
        | "milyar"
        | "miliar"
        | "mijard"
        | "miljard"
        | "miljardia"
        | "miljarder"
        | "مليار"
        | "tỷ"
        | "ty" => 1_000_000_000,
        "t" | "tn" | "trillion" | "trillions" => 1_000_000_000_000,
        "crore" | "करोड़" => 10_000_000,
        _ => return None,
    };
    Some(magnitude)
}

fn is_excluded_count_phrase(text: &str) -> bool {
    let lower = text.to_lowercase();
    let tokens: Vec<&str> =
        lower.split(|c: char| !c.is_alphanumeric()).filter(|token| !token.is_empty()).collect();
    const EXCLUDED: &[&str] = &[
        "song",
        "songs",
        "track",
        "tracks",
        "year",
        "years",
        "minute",
        "minutes",
        "min",
        "mins",
        "hour",
        "hours",
        "hr",
        "hrs",
        "second",
        "seconds",
        "sec",
        "secs",
        "day",
        "days",
        "week",
        "weeks",
        "month",
        "months",
        "subscriber",
        "subscribers",
        "audience",
        "monthly",
        "like",
        "likes",
        "episode",
        "episodes",
        "podcast",
        "podcasts",
        "follower",
        "followers",
        "video",
        "videos",
        "album",
        "albums",
        "single",
        "singles",
        "playlist",
        "playlists",
        "item",
        "items",
    ];
    tokens.iter().any(|token| EXCLUDED.contains(token))
}

fn has_count_signal(text: &str, rest: &str) -> bool {
    if magnitude_from(rest).is_some() {
        return true;
    }
    if text.chars().any(|c| !c.is_ascii() && c.is_alphabetic()) {
        return true;
    }
    let lower = text.to_lowercase();
    let tokens: Vec<&str> =
        lower.split(|c: char| !c.is_alphanumeric()).filter(|token| !token.is_empty()).collect();
    const WORDS: &[&str] = &[
        "play",
        "plays",
        "view",
        "views",
        "vues",
        "vue",
        "aufruf",
        "aufrufe",
        "wiedergabe",
        "wiedergaben",
        "reproduccion",
        "reproducciones",
        "visualizacion",
        "visualizaciones",
        "visualizacoes",
        "visualização",
        "visualizações",
        "reprodução",
        "reproduções",
        "reproductions",
        "lectures",
        "visualizzazioni",
        "visualizzazione",
        "weergaven",
        "weergave",
        "visninger",
        "visning",
        "visningar",
        "katselua",
        "katselukerrat",
        "afspilninger",
        "afspilning",
        "spilninger",
        "odtworzenia",
        "wyswietlen",
        "wyświetleń",
        "wyświetlenia",
        "просмотр",
        "просмотров",
        "просмотры",
        "прослушивания",
        "прослушиваний",
        "görüntüleme",
        "görüntülenme",
        "izlenme",
        "zobrazení",
        "prehrávaní",
        "näyttökertaa",
        "toistot",
    ];
    tokens.iter().any(|token| WORDS.contains(token))
}

fn play_count_from_text(text: &str, trust_column: bool) -> Option<PlayCount> {
    let trimmed = text.trim();
    let (value, had_fraction, rest) = scan_count_text(trimmed)?;
    if trimmed.is_empty()
        || parse_clock(trimmed).is_some()
        || is_excluded_count_phrase(trimmed)
        || !trimmed.chars().any(char::is_alphabetic)
    {
        return None;
    }
    let rest_trimmed = rest.trim_start();
    if rest_trimmed.is_empty() {
        return None;
    }
    if trimmed.is_ascii()
        && !trimmed.chars().any(char::is_whitespace)
        && magnitude_from(rest_trimmed).is_none()
    {
        return None;
    }
    if !trust_column && !has_count_signal(trimmed, rest_trimmed) {
        return None;
    }
    let magnitude = magnitude_from(rest_trimmed);
    let parsed = match magnitude {
        Some(unit) => value * unit as f64,
        None => {
            if had_fraction && value.fract() != 0.0 {
                return Some(PlayCount::new(trimmed, None));
            }
            value
        }
    };
    if !parsed.is_finite() || parsed < 0.0 || parsed > u64::MAX as f64 {
        return Some(PlayCount::new(trimmed, None));
    }
    Some(PlayCount::new(trimmed, Some(parsed.round() as u64)))
}

fn flex_column_text(row: &Value, index: usize) -> Option<(String, bool)> {
    let value = row
        .get("flexColumns")?
        .as_array()?
        .get(index)?
        .get("musicResponsiveListItemFlexColumnRenderer")?
        .get("text")?;
    let runs = run_infos(value);
    let has_nav = runs.iter().any(|run| {
        run.nav.browse_id.is_some()
            || run.nav.page_type.is_some()
            || run.nav.watch_video.is_some()
            || run.nav.watch_playlist.is_some()
    });
    Some((text(value), has_nav))
}

fn text_segments(value: &Value) -> Vec<String> {
    subtitle_text(value)
        .split('•')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
        .collect()
}

fn linked_segment_texts(value: &Value) -> Vec<String> {
    run_infos(value)
        .into_iter()
        .filter(|run| {
            run.nav.browse_id.is_some()
                || run.nav.page_type.is_some()
                || run.nav.watch_video.is_some()
                || run.nav.watch_playlist.is_some()
        })
        .map(|run| run.text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .collect()
}

fn responsive_play_count(row: &Value) -> Option<PlayCount> {
    let columns = row.get("flexColumns")?.as_array()?;
    // A dedicated unlinked column after the title/subtitle is the count column
    // on album tracks, artist top songs, search songs and playlist tracks.
    for index in 2..columns.len() {
        if let Some((value, has_nav)) = flex_column_text(row, index)
            && !has_nav
            && let Some(count) = play_count_from_text(&value, true)
        {
            return Some(count);
        }
    }
    // Video rows put the count in the subtitle column ("Video • Artist • 95M views").
    if let Some(subtitle) =
        row.pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text")
    {
        let linked = linked_segment_texts(subtitle);
        for segment in text_segments(subtitle) {
            if linked.contains(&segment) {
                continue;
            }
            if let Some(count) = play_count_from_text(&segment, false) {
                return Some(count);
            }
        }
    }
    None
}

fn segments_play_count(value: &Value) -> Option<PlayCount> {
    let linked = linked_segment_texts(value);
    for segment in text_segments(value) {
        if linked.contains(&segment) {
            continue;
        }
        if let Some(count) = play_count_from_text(&segment, false) {
            return Some(count);
        }
    }
    None
}

fn header_play_count(header: &Value) -> Option<PlayCount> {
    if let Some(subtitle) = header.get("subtitle")
        && let Some(count) = segments_play_count(subtitle)
    {
        return Some(count);
    }
    if let Some(second) = header.get("secondSubtitle") {
        let segments = text_segments(second);
        // Playlist headers put views first when they have three metadata parts
        // (views • song count • duration); ytmusicapi relies on the same shape.
        if segments.len() >= 3
            && let Some(count) = play_count_from_text(&segments[0], true)
        {
            return Some(count);
        }
        for segment in segments {
            if let Some(count) = play_count_from_text(&segment, false) {
                return Some(count);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Renderer helpers
// ---------------------------------------------------------------------------

fn renderer_key(value: &Value) -> Option<&str> {
    let object = value.as_object()?;
    object
        .keys()
        .find(|key| key.ends_with("Renderer") || key.ends_with("Continuation"))
        .map(String::as_str)
}

fn find_object<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key) {
                return Some(found);
            }
            for child in map.values() {
                if let Some(found) = find_object(child, key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(|item| find_object(item, key)),
        _ => None,
    }
}

fn find_all_objects<'a>(value: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key) {
                out.push(found);
            }
            for child in map.values() {
                find_all_objects(child, key, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                find_all_objects(item, key, out);
            }
        }
        _ => {}
    }
}

fn contains_icon_type(value: &Value, icon_type: &str) -> bool {
    let mut icons = Vec::new();
    find_all_objects(value, "iconType", &mut icons);
    icons.iter().any(|icon| icon.as_str() == Some(icon_type))
}

fn like_state_from(value: &Value) -> LikeState {
    let mut buttons = Vec::new();
    find_all_objects(value, "likeButtonRenderer", &mut buttons);
    for button in buttons {
        if let Some(status) = button.get("likeStatus").and_then(Value::as_str) {
            return match status {
                "LIKE" => LikeState::Liked,
                "DISLIKE" => LikeState::Disliked,
                "INDIFFERENT" => LikeState::Indifferent,
                _ => LikeState::Unknown,
            };
        }
    }
    LikeState::Unknown
}

fn menu_toggle_saved(value: &Value) -> bool {
    let mut toggles = Vec::new();
    find_all_objects(value, "toggleMenuServiceItemRenderer", &mut toggles);
    for toggle in toggles {
        let default_icon =
            toggle.pointer("/defaultIcon/iconType").and_then(Value::as_str).unwrap_or_default();
        let is_toggled = toggle.get("isToggled").and_then(Value::as_bool);
        if matches!(default_icon, "BOOKMARK" | "LIBRARY_SAVED" | "LIBRARY_REMOVE") {
            return true;
        }
        if matches!(default_icon, "BOOKMARK_BORDER" | "LIBRARY_ADD") && is_toggled == Some(true) {
            return true;
        }
    }
    false
}

fn header_toggle_saved(value: &Value) -> bool {
    let mut toggles = Vec::new();
    find_all_objects(value, "toggleButtonRenderer", &mut toggles);
    for toggle in toggles {
        let icon =
            toggle.pointer("/defaultIcon/iconType").and_then(Value::as_str).unwrap_or_default();
        if matches!(icon, "BOOKMARK" | "BOOKMARK_BORDER")
            && toggle.get("isToggled").and_then(Value::as_bool) == Some(true)
        {
            return true;
        }
    }
    menu_toggle_saved(value)
}

fn explicit_badge(value: &Value) -> bool {
    contains_icon_type(value, "MUSIC_EXPLICIT_BADGE")
}

// ---------------------------------------------------------------------------
// Media items and tracks
// ---------------------------------------------------------------------------

fn media_item_from_two_row(row: &Value) -> Option<MediaItem> {
    let title = trimmed_nonempty(text_at(row, "title"))?;
    let subtitle = row.get("subtitle").map(subtitle_text).unwrap_or_default().trim().to_owned();
    let mut nav = row.get("navigationEndpoint").map(nav_from_endpoint).unwrap_or_default();
    if nav.browse_id.is_none()
        && nav.watch_video.is_none()
        && nav.watch_playlist.is_none()
        && let Some(runs) = row.pointer("/title/runs").and_then(Value::as_array)
    {
        for run in runs {
            if let Some(endpoint) = run.get("navigationEndpoint") {
                merge_nav(&mut nav, nav_from_endpoint(endpoint));
            }
        }
    }
    if nav.watch_video.is_none() && nav.watch_playlist.is_none() {
        collect_navs(row, 0, &mut nav);
    }

    let kind = kind_from_page_type(nav.page_type.as_deref())
        .or_else(|| {
            let first = subtitle.split('•').next().unwrap_or("");
            kind_from_label(first)
        })
        .or_else(|| {
            if nav.watch_video.is_some() {
                Some(ItemKind::Song)
            } else if nav.watch_playlist.is_some() {
                Some(ItemKind::Mix)
            } else {
                None
            }
        })
        .unwrap_or(ItemKind::Category);

    let video_id = nav.watch_video.clone().or_else(|| episode_video_id(kind, &nav));
    let playlist_id = match kind {
        ItemKind::Playlist | ItemKind::Mix => nav
            .watch_playlist
            .clone()
            .or_else(|| nav.browse_id.clone())
            .map(|id| normalize_playlist_id(&id)),
        _ => None,
    };
    let browse_id = match kind {
        ItemKind::Album | ItemKind::Artist | ItemKind::Podcast | ItemKind::Category => {
            nav.browse_id.clone()
        }
        _ => None,
    };
    let id = video_id
        .clone()
        .or_else(|| playlist_id.clone())
        .or_else(|| browse_id.clone())
        .or_else(|| nav.browse_id.clone())?;
    // An album card's play button names the album's list: kept so that playing
    // the card starts the album, not one loose song.
    let playlist_id = playlist_id.or_else(|| {
        (kind == ItemKind::Album)
            .then(|| nav.watch_playlist.as_deref().map(normalize_playlist_id))
            .flatten()
    });

    let duration_secs = parse_clock(&subtitle);
    let play_count = row.get("subtitle").and_then(segments_play_count);
    let artwork = playlist_artwork(kind, &id, &title, find_artwork(row, 240));
    Some(MediaItem {
        id,
        title,
        subtitle,
        kind,
        artwork,
        duration_secs,
        video_id,
        browse_id,
        playlist_id,
        explicit: explicit_badge(row),
        play_count,
    })
}

fn responsive_columns(row: &Value) -> Vec<String> {
    let mut columns = Vec::new();
    if let Some(flex) = row.get("flexColumns").and_then(Value::as_array) {
        for column in flex {
            let text_value = column
                .get("musicResponsiveListItemFlexColumnRenderer")
                .and_then(|renderer| renderer.get("text"))
                .cloned()
                .unwrap_or(Value::Null);
            columns.push(text(&text_value));
        }
    }
    columns
}

fn responsive_fixed_text(row: &Value) -> Option<String> {
    let fixed = row.get("fixedColumns")?.as_array()?;
    for column in fixed {
        let text_value = column
            .get("musicResponsiveListItemFixedColumnRenderer")
            .and_then(|renderer| renderer.get("text"))?;
        let value = text(text_value);
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    None
}

fn responsive_subtitle_and_kind(row: &Value) -> (ItemKind, String) {
    let columns = responsive_columns(row);
    let subtitle_column = row
        .get("flexColumns")
        .and_then(Value::as_array)
        .and_then(|columns| columns.get(1))
        .and_then(|column| column.get("musicResponsiveListItemFlexColumnRenderer"))
        .and_then(|renderer| renderer.get("text"))
        .cloned()
        .unwrap_or(Value::Null);
    let segments = bullet_segments(&subtitle_column);
    let mut kind = None;
    let mut subtitle_parts = Vec::new();
    for segment in &segments {
        if kind.is_none()
            && let Some(parsed) = kind_from_label(&segment.text)
        {
            kind = Some(parsed);
            continue;
        }
        if is_metadata_noise(&segment.text) {
            continue;
        }
        if kind.is_none()
            && subtitle_parts.is_empty()
            && segments.len() > 1
            && kind_from_label(&segment.text).is_some()
        {
            continue;
        }
        subtitle_parts.push(segment.text.clone());
    }
    // Add a second column (album/plays) only when it is meaningful metadata.
    if let Some(second) = columns.get(2) {
        let trimmed = second.trim();
        if !trimmed.is_empty() && !is_metadata_noise(trimmed) && subtitle_parts.is_empty() {
            subtitle_parts.push(trimmed.to_owned());
        }
    }
    let kind = kind
        .or_else(|| {
            let nav = collect_row_nav(row);
            kind_from_page_type(nav.page_type.as_deref()).or_else(|| {
                if nav.watch_video.is_some() {
                    Some(ItemKind::Song)
                } else if nav.watch_playlist.is_some() {
                    Some(ItemKind::Mix)
                } else {
                    None
                }
            })
        })
        .unwrap_or(ItemKind::Category);
    (kind, subtitle_parts.join(" • "))
}

fn collect_row_nav(row: &Value) -> Nav {
    let mut nav = Nav::default();
    if let Some(runs) = row
        .pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs")
        .and_then(Value::as_array)
    {
        for run in runs {
            if let Some(endpoint) = run.get("navigationEndpoint") {
                merge_nav(&mut nav, nav_from_endpoint(endpoint));
            }
        }
    }
    if nav.browse_id.is_none()
        && nav.watch_video.is_none()
        && let Some(endpoint) = row.get("navigationEndpoint")
    {
        merge_nav(&mut nav, nav_from_endpoint(endpoint));
    }
    if nav.watch_video.is_none()
        && let Some(video_id) = row.pointer("/playlistItemData/videoId").and_then(Value::as_str)
    {
        nav.watch_video = Some(video_id.to_owned());
    }
    if nav.watch_video.is_none() {
        // Title run watchEndpoint is the canonical playable target.
        if let Some(runs) = row
            .pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs")
            .and_then(Value::as_array)
        {
            for run in runs {
                if let Some(endpoint) = run.get("navigationEndpoint") {
                    let candidate = nav_from_endpoint(endpoint);
                    if candidate.watch_video.is_some() {
                        nav.watch_video = candidate.watch_video;
                        break;
                    }
                }
            }
        }
    }
    nav
}

fn media_item_from_responsive(row: &Value) -> Option<MediaItem> {
    let title = trimmed_nonempty(text_at(
        &row["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"],
        "",
    ))
    .or_else(|| {
        let columns = responsive_columns(row);
        columns.first().and_then(|first| trimmed_nonempty(first.clone()))
    })?;
    let (kind, subtitle) = responsive_subtitle_and_kind(row);
    let nav = collect_row_nav(row);
    let video_id = nav.watch_video.clone().or_else(|| episode_video_id(kind, &nav));
    let playlist_id = match kind {
        ItemKind::Playlist | ItemKind::Mix => nav
            .watch_playlist
            .clone()
            .or_else(|| nav.browse_id.clone())
            .map(|id| normalize_playlist_id(&id)),
        _ => None,
    };
    let mut browse_id = match kind {
        ItemKind::Album | ItemKind::Artist | ItemKind::Podcast | ItemKind::Category => {
            nav.browse_id.clone()
        }
        _ => None,
    };
    let id = video_id
        .clone()
        .or_else(|| playlist_id.clone())
        .or_else(|| browse_id.clone())
        .or_else(|| nav.browse_id.clone())?;
    // An album card's play button names the album's list: kept so that playing
    // the card starts the album, not one loose song.
    let playlist_id = playlist_id.or_else(|| {
        (kind == ItemKind::Album)
            .then(|| nav.watch_playlist.as_deref().map(normalize_playlist_id))
            .flatten()
    });
    let mut subtitle = subtitle;
    if kind == ItemKind::Episode
        && let Some((show_id, name)) = show_link(row)
    {
        let rest = subtitle.split(" • ").filter(|part| *part != name).collect::<Vec<_>>();
        subtitle = rest.into_iter().chain([name.as_str()]).collect::<Vec<_>>().join(" • ");
        browse_id = Some(show_id);
    }
    let duration_secs = responsive_fixed_text(row)
        .and_then(|text| parse_clock(&text))
        .or_else(|| parse_clock(&subtitle));
    let play_count = responsive_play_count(row);
    let artwork = playlist_artwork(kind, &id, &title, find_artwork(row, 240));
    Some(MediaItem {
        id,
        title,
        subtitle,
        kind,
        artwork,
        duration_secs,
        video_id,
        browse_id,
        playlist_id,
        explicit: explicit_badge(row),
        play_count,
    })
}

/// The show an episode's row links to: its page id and name.
fn show_link(row: &Value) -> Option<(String, String)> {
    row.get("flexColumns")?.as_array()?.iter().find_map(|column| {
        let text = column.pointer("/musicResponsiveListItemFlexColumnRenderer/text")?;
        bullet_segments(text).into_iter().find_map(|segment| {
            let id = segment.nav.browse_id.filter(|id| id.starts_with("MPSP"))?;
            Some((id, segment.text))
        })
    })
}

fn row_artists(row: &Value) -> Vec<ArtistRef> {
    let subtitle_column = row
        .get("flexColumns")
        .and_then(Value::as_array)
        .and_then(|columns| columns.get(1))
        .and_then(|column| column.get("musicResponsiveListItemFlexColumnRenderer"))
        .and_then(|renderer| renderer.get("text"))
        .cloned()
        .unwrap_or(Value::Null);
    let segments = bullet_segments(&subtitle_column);
    let mut artists = Vec::new();
    for segment in segments {
        if kind_from_label(&segment.text).is_some() || is_metadata_noise(&segment.text) {
            continue;
        }
        let is_artist_nav = segment.nav.page_type.as_deref() == Some("MUSIC_PAGE_TYPE_ARTIST")
            || segment.nav.browse_id.as_deref().is_some_and(|id| id.starts_with("UC"));
        if is_artist_nav {
            artists.push(ArtistRef { id: segment.nav.browse_id, name: segment.text });
        } else if artists.is_empty()
            && segment.nav.watch_video.is_none()
            && segment.nav.page_type.is_none()
        {
            // Playlist rows often carry the artist as a plain run without navigation.
            for name in segment.text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                artists.push(ArtistRef { id: None, name: name.to_owned() });
            }
        }
    }
    artists
}

fn row_album(row: &Value) -> Option<AlbumRef> {
    for index in [1usize, 2] {
        let Some(text_value) = row
            .get("flexColumns")
            .and_then(Value::as_array)
            .and_then(|columns| columns.get(index))
            .and_then(|column| column.get("musicResponsiveListItemFlexColumnRenderer"))
            .and_then(|renderer| renderer.get("text"))
        else {
            continue;
        };
        for segment in bullet_segments(text_value) {
            if segment.nav.page_type.as_deref() == Some("MUSIC_PAGE_TYPE_ALBUM")
                || segment.nav.browse_id.as_deref().is_some_and(|id| id.starts_with("MPRE"))
            {
                return Some(AlbumRef { id: segment.nav.browse_id, title: segment.text });
            }
        }
    }
    None
}

fn find_music_video_type(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => {
            if let Some(raw) = map.get("musicVideoType").and_then(Value::as_str) {
                return Some(raw);
            }
            map.values().find_map(find_music_video_type)
        }
        Value::Array(items) => items.iter().find_map(find_music_video_type),
        _ => None,
    }
}

fn row_music_video_type(row: &Value) -> Option<VideoType> {
    let mapped = music_video_type(find_music_video_type(row)?);
    (mapped != VideoType::Unknown).then_some(mapped)
}

fn row_is_video(row: &Value) -> bool {
    if let Some(video_type) = row_music_video_type(row) {
        // F417: UGC is a music video; PRIVATELY_OWNED_TRACK is an uploaded track.
        return video_type == VideoType::MusicVideo;
    }
    let subtitle_column = row
        .get("flexColumns")
        .and_then(Value::as_array)
        .and_then(|columns| columns.get(1))
        .and_then(|column| column.get("musicResponsiveListItemFlexColumnRenderer"))
        .and_then(|renderer| renderer.get("text"))
        .cloned()
        .unwrap_or(Value::Null);
    let segments = bullet_segments(&subtitle_column);
    segments.iter().any(|segment| kind_from_label(&segment.text) == Some(ItemKind::Video))
}

/// Extracts the per-entry playlist id of one row.
///
/// YouTube Music exposes it in `playlistItemData.playlistSetVideoId`, in the
/// row menu's `playlistEditEndpoint` action, and on the play button's
/// `watchEndpoint.playlistSetVideoId`. The row menu value is preferred when it
/// names this video, because it is what the Music web client itself sends.
fn row_set_video_id(row: &Value, video_id: &str) -> Option<String> {
    let non_empty = |value: Option<&str>| {
        value.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned)
    };
    if let Some(id) =
        non_empty(row.pointer("/playlistItemData/playlistSetVideoId").and_then(Value::as_str))
    {
        return Some(id);
    }
    let mut endpoints = Vec::new();
    find_all_objects(row, "playlistEditEndpoint", &mut endpoints);
    for endpoint in endpoints {
        let Some(actions) = endpoint.get("actions").and_then(Value::as_array) else {
            continue;
        };
        for action in actions {
            let action_name = action.get("action").and_then(Value::as_str);
            let removed = action.get("removedVideoId").and_then(Value::as_str);
            let matches_remove = action_name == Some("ACTION_REMOVE_VIDEO")
                || action_name == Some("ACTION_REMOVE_VIDEO_BY_VIDEO_ID");
            if matches_remove
                && removed.is_none_or(|removed| removed == video_id)
                && let Some(id) = non_empty(action.get("setVideoId").and_then(Value::as_str))
            {
                return Some(id);
            }
        }
    }
    if let Some(id) = non_empty(
        row.pointer("/navigationEndpoint/watchEndpoint/playlistSetVideoId").and_then(Value::as_str),
    ) {
        return Some(id);
    }
    if let Some(id) = non_empty(row.pointer("/playlistSetVideoId").and_then(Value::as_str)) {
        return Some(id);
    }
    let mut watches = Vec::new();
    find_all_objects(row, "watchEndpoint", &mut watches);
    watches.into_iter().find_map(|watch| {
        let listed = watch.get("videoId").and_then(Value::as_str);
        if listed.is_some_and(|listed| listed != video_id) {
            return None;
        }
        non_empty(watch.get("playlistSetVideoId").and_then(Value::as_str))
    })
}

fn track_from_responsive(
    row: &Value,
    fallback_artwork: Option<&Artwork>,
    fallback_album: Option<&AlbumRef>,
    fallback_artists: &[ArtistRef],
) -> Option<Track> {
    let title = trimmed_nonempty(responsive_columns(row).into_iter().next().unwrap_or_default())?;
    let nav = collect_row_nav(row);
    let video_id = nav.watch_video.clone()?;
    let mut artists = row_artists(row);
    if artists.is_empty() {
        artists = fallback_artists.to_vec();
    }
    let album = row_album(row).or_else(|| fallback_album.cloned());
    let duration_secs = responsive_fixed_text(row).and_then(|text| parse_clock(&text));
    let artwork = find_artwork(row, 240).or_else(|| fallback_artwork.cloned());
    let like = like_state_from(row);
    let in_library = menu_toggle_saved(row);
    let set_video_id = row_set_video_id(row, &video_id);
    let play_count = responsive_play_count(row);
    Some(Track {
        video_id,
        title,
        artists,
        album,
        duration_secs,
        artwork,
        explicit: explicit_badge(row),
        is_video: row_is_video(row),
        like,
        in_library,
        set_video_id,
        play_count,
    })
}

fn track_from_playlist_panel(renderer: &Value) -> Option<Track> {
    let title = trimmed_nonempty(text_at(renderer, "title"))?;
    let video_id = field_str(renderer, "videoId").or_else(|| {
        renderer
            .pointer("/navigationEndpoint/watchEndpoint/videoId")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })?;
    let byline = renderer.get("longBylineText").or_else(|| renderer.get("shortBylineText"));
    let mut artists = Vec::new();
    let mut album = None;
    if let Some(byline) = byline {
        for segment in bullet_segments(byline) {
            if segment.nav.page_type.as_deref() == Some("MUSIC_PAGE_TYPE_ALBUM")
                || segment.nav.browse_id.as_deref().is_some_and(|id| id.starts_with("MPRE"))
            {
                album = Some(AlbumRef { id: segment.nav.browse_id, title: segment.text });
            } else if segment.nav.page_type.as_deref() == Some("MUSIC_PAGE_TYPE_ARTIST")
                || segment.nav.browse_id.as_deref().is_some_and(|id| id.starts_with("UC"))
                || artists.is_empty()
            {
                for (at, name) in
                    segment.text.split(',').map(str::trim).filter(|s| !s.is_empty()).enumerate()
                {
                    artists.push(ArtistRef {
                        // A run's link belongs to the first name in it.
                        id: if at == 0 { segment.nav.browse_id.clone() } else { None },
                        name: name.to_owned(),
                    });
                }
            }
        }
    }
    let duration_secs = renderer.get("lengthText").map(text).and_then(|text| parse_clock(&text));
    Some(Track {
        video_id,
        title,
        artists,
        album,
        duration_secs,
        artwork: find_artwork(renderer, 240),
        explicit: explicit_badge(renderer),
        is_video: row_music_video_type(renderer) == Some(VideoType::MusicVideo),
        like: like_state_from(renderer),
        in_library: menu_toggle_saved(renderer),
        set_video_id: renderer
            .get("playlistSetVideoId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        play_count: None,
    })
}

// ---------------------------------------------------------------------------
// Continuations and shelf sections
// ---------------------------------------------------------------------------

fn continuation_from(value: &Value) -> Option<String> {
    if let Some(array) = value.get("continuations").and_then(Value::as_array) {
        for entry in array {
            for key in
                ["nextContinuationData", "reloadContinuationData", "nextRadioContinuationData"]
            {
                if let Some(token) =
                    entry.pointer(&format!("/{key}/continuation")).and_then(Value::as_str)
                    && !token.is_empty()
                {
                    return Some(token.to_owned());
                }
            }
        }
    }
    if let Some(token) = value
        .pointer("/continuationEndpoint/continuationCommand/token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    {
        return Some(token.to_owned());
    }
    if let Some(token) = value
        .pointer("/continuationEndpoint/commandExecutorCommand/commands")
        .and_then(Value::as_array)
        .and_then(|commands| {
            commands.iter().find_map(|command| {
                let request =
                    command.pointer("/continuationCommand/request").and_then(Value::as_str);
                let token =
                    command.pointer("/continuationCommand/token").and_then(Value::as_str)?;
                if request == Some("CONTINUATION_REQUEST_TYPE_BROWSE") || request.is_none() {
                    Some(token.to_owned())
                } else {
                    None
                }
            })
        })
    {
        return Some(token);
    }
    None
}

fn continuation_in_contents(contents: &Value) -> Option<String> {
    let array = contents.as_array()?;
    for item in array.iter().rev() {
        if let Some(token) = continuation_from(item) {
            return Some(token);
        }
        if let Some(renderer) = item.get("continuationItemRenderer")
            && let Some(token) = continuation_from(renderer)
        {
            return Some(token);
        }
    }
    None
}

fn is_known_ignored_renderer(key: &str) -> bool {
    matches!(
        key,
        "messageRenderer"
            | "continuationItemRenderer"
            | "musicTastebuilderShelfRenderer"
            | "chipCloudRenderer"
            | "musicPlayButtonRenderer"
            | "buttonRenderer"
            | "musicDescriptionShelfRenderer"
    )
}

fn parse_shelf_items(contents: &Value, parser: &mut Parser) -> Vec<MediaItem> {
    let mut items = Vec::new();
    let Some(array) = contents.as_array() else {
        return items;
    };
    for entry in array {
        let Some(key) = renderer_key(entry) else {
            continue;
        };
        let inner = entry.get(key).unwrap_or(entry);
        match key {
            "musicResponsiveListItemRenderer" | "musicMultiRowListItemRenderer" => {
                if let Some(item) = media_item_from_responsive(inner) {
                    items.push(item);
                }
            }
            "musicTwoRowItemRenderer" => {
                if let Some(item) = media_item_from_two_row(inner) {
                    items.push(item);
                }
            }
            key if is_known_ignored_renderer(key) => {}
            key => parser.skip(key),
        }
    }
    items
}

fn shelf_from_carousel(renderer: &Value, parser: &mut Parser) -> Option<Shelf> {
    let header = renderer
        .get("header")
        .and_then(|header| header.get("musicCarouselShelfBasicHeaderRenderer"));
    let title = header.map(|header| text_at(header, "title")).unwrap_or_default();
    let subtitle = header.map(|header| text_at(header, "subtitle")).and_then(trimmed_nonempty);
    let items = parse_shelf_items(renderer.get("contents").unwrap_or(&Value::Null), parser);
    let continuation = continuation_from(renderer)
        .or_else(|| renderer.get("contents").and_then(continuation_in_contents))
        .map(PageToken::new);
    if items.is_empty() && continuation.is_none() {
        return None;
    }
    Some(Shelf { title, subtitle, items, continuation })
}

fn shelf_from_music_shelf(renderer: &Value, parser: &mut Parser) -> Option<Shelf> {
    let title = trimmed_nonempty(text_at(renderer, "title")).unwrap_or_default();
    let subtitle = renderer.get("subtitle").map(text).and_then(trimmed_nonempty);
    let items = parse_shelf_items(renderer.get("contents").unwrap_or(&Value::Null), parser);
    let continuation = continuation_from(renderer)
        .or_else(|| renderer.get("contents").and_then(continuation_in_contents))
        .map(PageToken::new);
    if items.is_empty() && continuation.is_none() {
        return None;
    }
    Some(Shelf { title, subtitle, items, continuation })
}

fn shelf_from_card(renderer: &Value, parser: &mut Parser) -> Option<Shelf> {
    let mut items = Vec::new();
    let card_item = media_item_from_card(renderer);
    let artist_context = card_item
        .as_ref()
        .filter(|item| item.kind == ItemKind::Artist)
        .map(|item| item.title.clone());
    if let Some(card_item) = card_item {
        items.push(card_item);
    }
    let mut children = parse_shelf_items(renderer.get("contents").unwrap_or(&Value::Null), parser);
    if let Some(artist) = artist_context {
        for child in &mut children {
            if matches!(
                child.kind,
                ItemKind::Song | ItemKind::Video | ItemKind::Upload | ItemKind::Episode
            ) && child.subtitle.trim().is_empty()
            {
                child.subtitle = artist.clone();
            }
        }
    }
    items.extend(children);
    if items.is_empty() {
        return None;
    }
    Some(Shelf {
        title: "Top result".to_owned(),
        subtitle: None,
        items,
        continuation: continuation_from(renderer).map(PageToken::new),
    })
}

fn media_item_from_card(card: &Value) -> Option<MediaItem> {
    let title = trimmed_nonempty(text_at(card, "title"))?;
    let subtitle = card.get("subtitle").map(subtitle_text).unwrap_or_default().trim().to_owned();
    let mut nav = card.get("onTap").map(nav_from_endpoint).unwrap_or_default();
    if nav.watch_video.is_none()
        && nav.browse_id.is_none()
        && let Some(runs) = card.pointer("/title/runs").and_then(Value::as_array)
    {
        for run in runs {
            if let Some(endpoint) = run.get("navigationEndpoint") {
                merge_nav(&mut nav, nav_from_endpoint(endpoint));
            }
        }
    }
    let kind = kind_from_page_type(nav.page_type.as_deref())
        .or_else(|| kind_from_label(subtitle.split('•').next().unwrap_or("")))
        .or_else(|| if nav.watch_video.is_some() { Some(ItemKind::Video) } else { None })
        .unwrap_or(ItemKind::Category);
    let video_id = nav.watch_video.clone().or_else(|| episode_video_id(kind, &nav));
    let playlist_id = match kind {
        ItemKind::Playlist | ItemKind::Mix => nav
            .watch_playlist
            .clone()
            .or_else(|| nav.browse_id.clone())
            .map(|id| normalize_playlist_id(&id)),
        _ => None,
    };
    let browse_id = match kind {
        ItemKind::Album | ItemKind::Artist | ItemKind::Podcast | ItemKind::Category => {
            nav.browse_id.clone()
        }
        _ => None,
    };
    let id = video_id
        .clone()
        .or_else(|| playlist_id.clone())
        .or_else(|| browse_id.clone())
        .or_else(|| nav.browse_id.clone())?;
    // An album card's play button names the album's list: kept so that playing
    // the card starts the album, not one loose song.
    let playlist_id = playlist_id.or_else(|| {
        (kind == ItemKind::Album)
            .then(|| nav.watch_playlist.as_deref().map(normalize_playlist_id))
            .flatten()
    });
    let duration_secs = parse_clock(&subtitle);
    let play_count = card.get("subtitle").and_then(segments_play_count);
    let artwork = playlist_artwork(kind, &id, &title, find_artwork(card, 240));
    Some(MediaItem {
        id,
        title,
        subtitle,
        kind,
        artwork,
        duration_secs,
        video_id,
        browse_id,
        playlist_id,
        explicit: explicit_badge(card),
        play_count,
    })
}

fn parse_shelf_sections(
    sections: &[Value],
    parser: &mut Parser,
    top_continuation: Option<String>,
) -> (Vec<Shelf>, Option<PageToken>) {
    let mut shelves = Vec::new();
    let mut pending_items: Vec<MediaItem> = Vec::new();
    let mut continuation = top_continuation;

    let flush_pending = |pending: &mut Vec<MediaItem>, shelves: &mut Vec<Shelf>| {
        if !pending.is_empty() {
            shelves.push(Shelf {
                title: String::new(),
                subtitle: None,
                items: std::mem::take(pending),
                continuation: None,
            });
        }
    };

    for section in sections {
        let Some(key) = renderer_key(section) else {
            continue;
        };
        let inner = section.get(key).unwrap_or(section);
        match key {
            "musicCarouselShelfRenderer" => {
                flush_pending(&mut pending_items, &mut shelves);
                if let Some(shelf) = shelf_from_carousel(inner, parser) {
                    shelves.push(shelf);
                }
            }
            "musicShelfRenderer" | "musicPlaylistShelfRenderer" => {
                flush_pending(&mut pending_items, &mut shelves);
                if let Some(shelf) = shelf_from_music_shelf(inner, parser) {
                    shelves.push(shelf);
                }
            }
            "musicCardShelfRenderer" => {
                flush_pending(&mut pending_items, &mut shelves);
                if let Some(shelf) = shelf_from_card(inner, parser) {
                    shelves.push(shelf);
                }
            }
            "itemSectionRenderer" => {
                let contents = inner.get("contents").unwrap_or(&Value::Null);
                let mut had_shelf = false;
                if let Some(array) = contents.as_array() {
                    for entry in array {
                        let Some(entry_key) = renderer_key(entry) else {
                            continue;
                        };
                        let entry_inner = entry.get(entry_key).unwrap_or(entry);
                        match entry_key {
                            "musicShelfRenderer" | "musicPlaylistShelfRenderer" => {
                                flush_pending(&mut pending_items, &mut shelves);
                                had_shelf = true;
                                if let Some(shelf) = shelf_from_music_shelf(entry_inner, parser) {
                                    shelves.push(shelf);
                                }
                            }
                            "musicCarouselShelfRenderer" => {
                                flush_pending(&mut pending_items, &mut shelves);
                                had_shelf = true;
                                if let Some(shelf) = shelf_from_carousel(entry_inner, parser) {
                                    shelves.push(shelf);
                                }
                            }
                            "gridRenderer" => {
                                flush_pending(&mut pending_items, &mut shelves);
                                had_shelf = true;
                                if let Some(shelf) = shelf_from_grid(entry_inner, parser) {
                                    shelves.push(shelf);
                                }
                            }
                            "musicCardShelfRenderer" => {
                                flush_pending(&mut pending_items, &mut shelves);
                                had_shelf = true;
                                if let Some(shelf) = shelf_from_card(entry_inner, parser) {
                                    shelves.push(shelf);
                                }
                            }
                            "musicResponsiveListItemRenderer" | "musicMultiRowListItemRenderer" => {
                                if let Some(item) = media_item_from_responsive(entry_inner) {
                                    pending_items.push(item);
                                }
                            }
                            "musicTwoRowItemRenderer" => {
                                if let Some(item) = media_item_from_two_row(entry_inner) {
                                    pending_items.push(item);
                                }
                            }
                            "messageRenderer" | "continuationItemRenderer" => {}
                            entry_key if is_known_ignored_renderer(entry_key) => {}
                            entry_key => parser.skip(entry_key),
                        }
                    }
                }
                if !had_shelf && let Some(token) = continuation_in_contents(contents) {
                    continuation = continuation.or(Some(token));
                }
            }
            "gridRenderer" => {
                flush_pending(&mut pending_items, &mut shelves);
                if let Some(shelf) = shelf_from_grid(inner, parser) {
                    shelves.push(shelf);
                }
            }
            "musicResponsiveListItemRenderer" | "musicMultiRowListItemRenderer" => {
                if let Some(item) = media_item_from_responsive(inner) {
                    pending_items.push(item);
                }
            }
            "musicTwoRowItemRenderer" => {
                if let Some(item) = media_item_from_two_row(inner) {
                    pending_items.push(item);
                }
            }
            "continuationItemRenderer" => {
                if let Some(token) = continuation_from(inner) {
                    continuation = continuation.or(Some(token));
                }
            }
            key if is_known_ignored_renderer(key) => {}
            key => parser.skip(key),
        }
    }
    flush_pending(&mut pending_items, &mut shelves);
    (shelves, continuation.map(PageToken::new))
}

fn shelf_from_grid(renderer: &Value, parser: &mut Parser) -> Option<Shelf> {
    let title = renderer.pointer("/header/gridHeaderRenderer/title").map(text).unwrap_or_default();
    let items = parse_shelf_items(renderer.get("items").unwrap_or(&Value::Null), parser);
    let continuation = continuation_from(renderer).map(PageToken::new);
    if items.is_empty() && continuation.is_none() {
        return None;
    }
    Some(Shelf { title, subtitle: None, items, continuation })
}

/// Finds the first `sectionListRenderer` in a response's content tree.
fn find_section_list(value: &Value) -> Option<&Value> {
    if let Some(section) = value.get("sectionListRenderer") {
        return Some(section);
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if matches!(
                    key.as_str(),
                    "responseContext" | "header" | "microformat" | "background"
                ) {
                    continue;
                }
                if let Some(found) = find_section_list(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_section_list),
        _ => None,
    }
}

/// Finds the first `sectionListRenderer` inside a named tab container.
fn find_section_list_in_contents(value: &Value) -> Option<&Value> {
    let contents = value.get("contents")?;
    find_section_list(contents)
}

fn continuation_response_items(value: &Value) -> Option<(&Value, Option<String>)> {
    if let Some(actions) = value.get("onResponseReceivedActions").and_then(Value::as_array) {
        for action in actions {
            if let Some(items) = action.pointer("/appendContinuationItemsAction/continuationItems")
            {
                return Some((items, None));
            }
        }
    }
    if let Some(contents) = value.get("continuationContents") {
        if let Some(section) = contents.get("sectionListContinuation") {
            let items = section.get("contents")?;
            return Some((items, continuation_from(section)));
        }
        if let Some(shelf) = contents.get("musicShelfContinuation") {
            let items = shelf.get("contents")?;
            return Some((items, continuation_from(shelf)));
        }
        if let Some(shelf) = contents.get("musicPlaylistShelfContinuation") {
            let items = shelf.get("contents")?;
            return Some((items, continuation_from(shelf)));
        }
        if let Some(grid) = contents.get("gridContinuation") {
            let items = grid.get("items")?;
            return Some((items, continuation_from(grid)));
        }
        if let Some(section) = contents.get("itemSectionContinuation") {
            let items = section.get("contents")?;
            return Some((items, continuation_from(section)));
        }
    }
    None
}

fn parse_shelves_response(value: &Value, parser: &mut Parser) -> (Vec<Shelf>, Option<PageToken>) {
    if let Some((items, continuation)) = continuation_response_items(value) {
        let array = items.as_array().cloned().unwrap_or_default();
        let (shelves, mut next) = parse_shelf_sections(&array, parser, continuation);
        if next.is_none() {
            next = continuation_in_contents(items).map(PageToken::new);
        }
        return (shelves, next);
    }
    if let Some(section_list) = find_section_list_in_contents(value) {
        let sections =
            section_list.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
        let top_continuation = continuation_from(section_list).or_else(|| {
            continuation_in_contents(section_list.get("contents").unwrap_or(&Value::Null))
        });
        return parse_shelf_sections(&sections, parser, top_continuation);
    }
    // A continuation response can also be a bare list of items.
    if let Some(contents) = value.get("continuationContents")
        && let Some(items) = contents
            .as_object()
            .and_then(|object| object.values().next())
            .and_then(|inner| inner.get("contents"))
            .and_then(Value::as_array)
    {
        let top = continuation_in_contents(&Value::Array(items.clone()));
        return parse_shelf_sections(items, parser, top);
    }
    (Vec::new(), None)
}

// ---------------------------------------------------------------------------
// Page parsers
// ---------------------------------------------------------------------------

pub(crate) fn parse_home(value: &Value) -> ParseOutcome<HomePage> {
    let mut parser = Parser::new();
    let (shelves, continuation) = parse_shelves_response(value, &mut parser);
    parser.finish(HomePage { shelves, continuation })
}

pub(crate) fn parse_search(
    value: &Value,
    query: &str,
    filter: SearchFilter,
) -> ParseOutcome<SearchPage> {
    let mut parser = Parser::new();
    let (shelves, continuation) = parse_shelves_response(value, &mut parser);
    parser.finish(SearchPage { query: query.to_owned(), filter, shelves, continuation })
}

pub(crate) fn parse_artist(value: &Value, artist_id: &str) -> ParseOutcome<ArtistPage> {
    let mut parser = Parser::new();
    let header = value
        .get("header")
        .and_then(|header| {
            header
                .get("musicImmersiveHeaderRenderer")
                .or_else(|| header.get("musicVisualHeaderRenderer"))
                .or_else(|| header.get("musicResponsiveHeaderRenderer"))
        })
        .or_else(|| find_object(value, "musicImmersiveHeaderRenderer"))
        .or_else(|| find_object(value, "musicVisualHeaderRenderer"))
        .or_else(|| find_object(value, "musicResponsiveHeaderRenderer"));
    let name = header
        .map(|header| text_at(header, "title"))
        .and_then(trimmed_nonempty)
        .unwrap_or_else(|| artist_id.to_owned());
    let description = header
        .and_then(|header| header.get("description"))
        .and_then(|description| trimmed_nonempty(text(description)));
    let artwork = value
        .pointer("/microformat/microformatDataRenderer/thumbnail/thumbnails")
        .and_then(|thumbnails| best_square_thumbnail(thumbnails, 512))
        .or_else(|| header.and_then(|header| find_square_artwork(header, 512)))
        .or_else(|| header.and_then(|header| find_artwork(header, 512)));
    let subscribers = header
        .and_then(|header| header.pointer("/subscriptionButton/subscribeButtonRenderer"))
        .and_then(|button| {
            let long = trimmed_nonempty(text_at(button, "longSubscriberCountText"));
            long.or_else(|| trimmed_nonempty(text_at(button, "subscriberCountText")))
        });

    let mut top_tracks = Vec::new();
    let mut albums = Vec::new();
    let mut singles = Vec::new();
    let mut related = Vec::new();
    let mut continuation = None;

    let sections = find_section_list_in_contents(value)
        .and_then(|section_list| section_list.get("contents"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let fallback_artists = vec![ArtistRef { id: Some(artist_id.to_owned()), name: name.clone() }];

    for section in &sections {
        let Some(key) = renderer_key(section) else {
            continue;
        };
        let inner = section.get(key).unwrap_or(section);
        match key {
            "musicShelfRenderer" => {
                let title = text_at(inner, "title").to_ascii_lowercase();
                let is_track_shelf = title.contains("song")
                    || title.contains("popular")
                    || title.contains("top")
                    || top_tracks.is_empty();
                if let Some(contents) = inner.get("contents").and_then(Value::as_array) {
                    for entry in contents {
                        let Some(entry_key) = renderer_key(entry) else {
                            continue;
                        };
                        let entry_inner = entry.get(entry_key).unwrap_or(entry);
                        match entry_key {
                            "musicResponsiveListItemRenderer" | "musicMultiRowListItemRenderer"
                                if is_track_shelf =>
                            {
                                if let Some(track) = track_from_responsive(
                                    entry_inner,
                                    artwork.as_ref(),
                                    None,
                                    &fallback_artists,
                                ) {
                                    top_tracks.push(track);
                                }
                            }
                            "musicTwoRowItemRenderer" => {
                                if let Some(item) = media_item_from_two_row(entry_inner) {
                                    albums.push(item);
                                }
                            }
                            "continuationItemRenderer" => {
                                continuation =
                                    continuation.or_else(|| continuation_from(entry_inner));
                            }
                            key if is_known_ignored_renderer(key) => {}
                            key if key != "musicResponsiveListItemRenderer" => parser.skip(key),
                            _ => {}
                        }
                    }
                }
                if is_track_shelf && continuation.is_none() {
                    continuation = continuation_from(inner)
                        .or_else(|| inner.get("contents").and_then(continuation_in_contents));
                }
            }
            "musicCarouselShelfRenderer" => {
                let title = inner
                    .pointer("/header/musicCarouselShelfBasicHeaderRenderer/title")
                    .map(text)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let items =
                    parse_shelf_items(inner.get("contents").unwrap_or(&Value::Null), &mut parser);
                if title.contains("single") || title.contains("ep") {
                    singles.extend(items);
                } else if title.contains("related")
                    || title.contains("similar")
                    || title.contains("also like")
                {
                    related.extend(items);
                } else if title.contains("album") {
                    albums.extend(items);
                }
            }
            "musicTastebuilderShelfRenderer" | "messageRenderer" | "continuationItemRenderer" => {}
            key if is_known_ignored_renderer(key) => {}
            key => parser.skip(key),
        }
    }
    if let Some(section_list) = find_section_list_in_contents(value)
        && continuation.is_none()
    {
        continuation = continuation_from(section_list);
    }

    parser.finish(ArtistPage {
        id: artist_id.to_owned(),
        name,
        description,
        artwork,
        subscribers,
        top_tracks,
        albums,
        singles,
        related,
        continuation: continuation.map(PageToken::new),
    })
}

fn header_artists(header: &Value) -> Vec<ArtistRef> {
    let mut artists = Vec::new();
    for key in ["straplineTextOne", "straplineTextTwo", "subtitle"] {
        let Some(value) = header.get(key) else {
            continue;
        };
        let segments = bullet_segments(value);
        for segment in segments {
            if segment.nav.page_type.as_deref() == Some("MUSIC_PAGE_TYPE_ARTIST")
                || segment.nav.browse_id.as_deref().is_some_and(|id| id.starts_with("UC"))
            {
                artists.push(ArtistRef { id: segment.nav.browse_id, name: segment.text });
            }
        }
        if artists.is_empty() && key == "straplineTextOne" {
            let plain = text(value);
            for name in plain.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                artists.push(ArtistRef { id: None, name: name.to_owned() });
            }
        }
        if !artists.is_empty() {
            break;
        }
    }
    artists
}

fn header_description(header: &Value) -> Option<String> {
    let description = header.get("description")?;
    if let Some(shelf) = description.get("musicDescriptionShelfRenderer") {
        return trimmed_nonempty(text_at(shelf, "description"));
    }
    trimmed_nonempty(text(description))
}

fn secondary_sections(value: &Value) -> Vec<Value> {
    value
        .pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn secondary_continuation(value: &Value) -> Option<String> {
    value
        .pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer")
        .and_then(continuation_from)
}

fn collect_track_sections(
    sections: &[Value],
    parser: &mut Parser,
    fallback_artwork: Option<&Artwork>,
    fallback_album: Option<&AlbumRef>,
    fallback_artists: &[ArtistRef],
) -> (Vec<Track>, Option<String>) {
    let mut tracks = Vec::new();
    let mut continuation = None;
    for section in sections {
        let Some(key) = renderer_key(section) else {
            continue;
        };
        let inner = section.get(key).unwrap_or(section);
        match key {
            "musicShelfRenderer" | "musicPlaylistShelfRenderer" => {
                if let Some(contents) = inner.get("contents").and_then(Value::as_array) {
                    for entry in contents {
                        let Some(entry_key) = renderer_key(entry) else {
                            continue;
                        };
                        let entry_inner = entry.get(entry_key).unwrap_or(entry);
                        match entry_key {
                            "musicMultiRowListItemRenderer" => {
                                tracks.extend(podcast::episode(
                                    entry_inner,
                                    parser,
                                    fallback_artwork,
                                    fallback_artists,
                                ));
                            }
                            "musicResponsiveListItemRenderer" => {
                                if let Some(track) = track_from_responsive(
                                    entry_inner,
                                    fallback_artwork,
                                    fallback_album,
                                    fallback_artists,
                                ) {
                                    tracks.push(track);
                                }
                            }
                            "continuationItemRenderer" => {
                                continuation =
                                    continuation.or_else(|| continuation_from(entry_inner));
                            }
                            key if is_known_ignored_renderer(key) => {}
                            key => parser.skip(key),
                        }
                    }
                }
                if continuation.is_none() {
                    continuation = continuation_from(inner)
                        .or_else(|| inner.get("contents").and_then(continuation_in_contents));
                }
            }
            "musicCarouselShelfRenderer"
            | "musicTastebuilderShelfRenderer"
            | "messageRenderer"
            | "continuationItemRenderer" => {}
            key if is_known_ignored_renderer(key) => {}
            key => parser.skip(key),
        }
    }
    (tracks, continuation)
}

/// Rows of one playlist-related shelf. `playlist_shelf` is true only for the
/// playlist's own `musicPlaylistShelfRenderer` (or a playlist continuation):
/// its continuation cursor belongs to the playlist. A recommended-songs
/// `musicShelfRenderer` is parsed separately and its continuation ignored.
fn playlist_shelf_rows(
    inner: &Value,
    parser: &mut Parser,
    fallback_artwork: Option<&Artwork>,
    fallback_artists: &[ArtistRef],
    playlist_shelf: bool,
) -> (Vec<Track>, Option<String>) {
    let mut tracks = Vec::new();
    let mut continuation = None;
    if let Some(contents) = inner.get("contents").and_then(Value::as_array) {
        for entry in contents {
            let Some(entry_key) = renderer_key(entry) else {
                continue;
            };
            let entry_inner = entry.get(entry_key).unwrap_or(entry);
            match entry_key {
                "musicMultiRowListItemRenderer" => {
                    tracks.extend(podcast::episode(
                        entry_inner,
                        parser,
                        fallback_artwork,
                        fallback_artists,
                    ));
                }
                "musicResponsiveListItemRenderer" => {
                    if let Some(track) =
                        track_from_responsive(entry_inner, fallback_artwork, None, fallback_artists)
                    {
                        tracks.push(track);
                    }
                }
                "continuationItemRenderer" => {
                    if playlist_shelf {
                        continuation = continuation.or_else(|| continuation_from(entry_inner));
                    }
                }
                key if is_known_ignored_renderer(key) => {}
                key => parser.skip(key),
            }
        }
    }
    if playlist_shelf && continuation.is_none() {
        continuation = continuation_from(inner)
            .or_else(|| inner.get("contents").and_then(continuation_in_contents));
    }
    (tracks, continuation)
}

fn collect_playlist_sections(
    sections: &[Value],
    parser: &mut Parser,
    fallback_artwork: Option<&Artwork>,
    fallback_artists: &[ArtistRef],
) -> (Vec<Track>, Vec<Track>, Option<String>) {
    let mut tracks = Vec::new();
    let mut recommendations = Vec::new();
    let mut continuation = None;
    for section in sections {
        let Some(key) = renderer_key(section) else {
            continue;
        };
        let inner = section.get(key).unwrap_or(section);
        match key {
            "musicPlaylistShelfRenderer" => {
                let (rows, next) =
                    playlist_shelf_rows(inner, parser, fallback_artwork, fallback_artists, true);
                tracks.extend(rows);
                if continuation.is_none() {
                    continuation = next;
                }
            }
            "musicShelfRenderer" => {
                let (rows, _) =
                    playlist_shelf_rows(inner, parser, fallback_artwork, fallback_artists, false);
                recommendations.extend(rows);
            }
            "musicCarouselShelfRenderer"
            | "musicTastebuilderShelfRenderer"
            | "messageRenderer"
            | "continuationItemRenderer" => {}
            key if is_known_ignored_renderer(key) => {}
            key => parser.skip(key),
        }
    }
    (tracks, recommendations, continuation)
}

pub(crate) fn parse_album(value: &Value, album_id: &str) -> ParseOutcome<AlbumPage> {
    let mut parser = Parser::new();
    let header = find_object(value, "musicResponsiveHeaderRenderer")
        .or_else(|| find_object(value, "musicDetailHeaderRenderer"));
    let title = header
        .map(|header| text_at(header, "title"))
        .and_then(trimmed_nonempty)
        .unwrap_or_else(|| album_id.to_owned());
    let subtitle = header.map(|header| text_at(header, "subtitle")).unwrap_or_default();
    let year = parse_year(&subtitle);
    let artists = header.map(header_artists).unwrap_or_default();
    let description = header.and_then(header_description);
    let artwork = header.and_then(|header| find_artwork(header, 512));
    let second_subtitle =
        header.map(|header| text_at(header, "secondSubtitle")).unwrap_or_default();
    let track_count = parse_track_count(&second_subtitle);
    let duration_secs = parse_duration_words(&second_subtitle);
    let like = header.map(like_state_from).unwrap_or(LikeState::Unknown);
    let in_library = header.is_some_and(header_toggle_saved);
    let play_count = header.and_then(header_play_count);

    let album_ref = AlbumRef { id: Some(album_id.to_owned()), title: title.clone() };
    let sections = secondary_sections(value);
    let (tracks, continuation) = collect_track_sections(
        &sections,
        &mut parser,
        artwork.as_ref(),
        Some(&album_ref),
        &artists,
    );
    let continuation = continuation.or_else(|| secondary_continuation(value)).map(PageToken::new);
    let track_count = if track_count == 0 { tracks.len() as u32 } else { track_count };

    parser.finish(AlbumPage {
        id: album_id.to_owned(),
        title,
        artists,
        year,
        description,
        artwork,
        track_count,
        duration_secs,
        like,
        in_library,
        tracks,
        continuation,
        play_count,
    })
}

pub(crate) fn parse_playlist(value: &Value, playlist_id: &str) -> ParseOutcome<PlaylistPage> {
    let mut parser = Parser::new();
    let header = find_object(value, "musicResponsiveHeaderRenderer")
        .or_else(|| find_object(value, "musicDetailHeaderRenderer"));
    let title = header
        .map(|header| text_at(header, "title"))
        .and_then(trimmed_nonempty)
        .unwrap_or_default();
    let subtitle = header.map(|header| text_at(header, "subtitle")).unwrap_or_default();
    let description = header.and_then(header_description);
    let author = header.and_then(|header| {
        trimmed_nonempty(text_at(header, "straplineTextOne"))
            .or_else(|| trimmed_nonempty(text_at(header, "ownerText")))
    });
    let artwork = header.and_then(|header| find_artwork(header, 512));
    let second_subtitle =
        header.map(|header| text_at(header, "secondSubtitle")).unwrap_or_default();
    let track_count = parse_track_count(&second_subtitle);
    let duration_secs = parse_duration_words(&second_subtitle);
    let like = header.map(like_state_from).unwrap_or(LikeState::Unknown);
    let in_library = header.is_some_and(header_toggle_saved);
    let play_count = header.and_then(header_play_count);
    let normalized_id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
    let editable = normalized_id != "LM"
        && !normalized_id.starts_with("RD")
        && (header.is_some_and(is_editable_header)
            || value.get("contents").is_some_and(contains_playlist_edit_endpoint)
            || find_object(value, "musicEditablePlaylistDetailHeaderRenderer").is_some());
    let _ = subtitle;

    let fallback_artists = header.map(header_artists).unwrap_or_default();
    let sections = secondary_sections(value);
    let (tracks, recommendations, continuation) =
        collect_playlist_sections(&sections, &mut parser, artwork.as_ref(), &fallback_artists);
    let continuation = continuation.or_else(|| secondary_continuation(value)).map(PageToken::new);
    let track_count = if track_count == 0 { tracks.len() as u32 } else { track_count };

    let podcast = podcast::details(&mut parser, String::new());
    let artwork = if podcast.is_none() {
        playlist_artwork(ItemKind::Playlist, normalized_id, &title, artwork)
    } else {
        artwork
    };
    parser.finish(PlaylistPage {
        podcast,
        id: playlist_id.to_owned(),
        title,
        description,
        author,
        artwork,
        track_count,
        duration_secs,
        like,
        in_library,
        editable,
        tracks,
        continuation,
        play_count,
        recommendations,
    })
}

pub(crate) fn parse_playlist_continuation(
    value: &Value,
    playlist_id: &str,
) -> ParseOutcome<PlaylistPage> {
    let mut parser = Parser::new();
    let mut tracks = Vec::new();
    let mut recommendations = Vec::new();
    let mut continuation = None;
    let mut containers: Vec<&Value> = Vec::new();
    let mut recommended_sections: Vec<&Value> = Vec::new();
    if let Some(contents) = value.get("continuationContents") {
        if let Some(shelf) = contents.get("musicPlaylistShelfContinuation") {
            containers.push(shelf);
        } else if let Some(shelf) = contents.get("musicShelfContinuation") {
            // Older podcast continuations use this shape; playlist own shelves
            // are `musicPlaylistShelfContinuation`.
            containers.push(shelf);
        } else if let Some(section) = contents.get("sectionListContinuation") {
            if let Some(items) = section.get("contents").and_then(Value::as_array) {
                for item in items {
                    if let Some(renderer) = item.get("musicPlaylistShelfRenderer") {
                        containers.push(renderer);
                    } else if let Some(renderer) = item.get("musicShelfRenderer") {
                        // A recommended-songs shelf is never part of the playlist.
                        recommended_sections.push(renderer);
                    }
                }
            }
            continuation = continuation_from(section);
        }
    }
    if containers.is_empty()
        && let Some((items, _)) = continuation_response_items(value)
        && let Some(array) = items.as_array()
    {
        for item in array {
            let Some(key) = renderer_key(item) else {
                continue;
            };
            let inner = item.get(key).unwrap_or(item);
            if key == "musicMultiRowListItemRenderer" {
                tracks.extend(podcast::episode(inner, &mut parser, None, &[]));
            } else if key == "musicResponsiveListItemRenderer" {
                if let Some(track) = track_from_responsive(inner, None, None, &[]) {
                    tracks.push(track);
                }
            } else if key == "continuationItemRenderer" {
                continuation = continuation.or_else(|| continuation_from(inner));
            } else if !is_known_ignored_renderer(key) {
                parser.skip(key);
            }
        }
        continuation = continuation.or_else(|| continuation_in_contents(items));
    }
    for container in containers {
        let (rows, next) = playlist_shelf_rows(container, &mut parser, None, &[], true);
        tracks.extend(rows);
        if continuation.is_none() {
            continuation = next;
        }
    }
    for section in recommended_sections {
        let (rows, _) = playlist_shelf_rows(section, &mut parser, None, &[], false);
        recommendations.extend(rows);
    }
    let podcast = podcast::details(&mut parser, String::new());
    parser.finish(PlaylistPage {
        podcast,
        id: playlist_id.to_owned(),
        title: String::new(),
        description: None,
        author: None,
        artwork: None,
        track_count: tracks.len() as u32,
        duration_secs: 0,
        like: LikeState::Unknown,
        in_library: false,
        editable: false,
        tracks,
        continuation: continuation.map(PageToken::new),
        play_count: None,
        recommendations,
    })
}

fn contains_playlist_edit_endpoint(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if map.contains_key("playlistEditEndpoint") {
                return true;
            }
            map.values().any(contains_playlist_edit_endpoint)
        }
        Value::Array(items) => items.iter().any(contains_playlist_edit_endpoint),
        _ => false,
    }
}

fn is_editable_header(header: &Value) -> bool {
    if header.get("editable").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if contains_playlist_edit_endpoint(header) {
        return true;
    }
    let text = header.to_string().to_ascii_lowercase();
    text.contains("edit playlist") || text.contains("delete playlist")
}

pub(crate) fn parse_library(value: &Value, section: LibrarySection) -> ParseOutcome<LibraryPage> {
    let mut parser = Parser::new();
    let (shelves, continuation) = parse_shelves_response(value, &mut parser);
    let track_section = matches!(section, LibrarySection::Songs | LibrarySection::Uploads);
    let mut tracks = Vec::new();
    let mut items = Vec::new();
    let mut continuation = continuation;
    let mut continuation_from_shelf = None;

    for shelf in &shelves {
        if shelf.continuation.is_some() && continuation_from_shelf.is_none() {
            continuation_from_shelf = shelf.continuation.clone();
        }
    }
    // Re-parse the shelves as tracks for track sections; MediaItems do not carry
    // like/library state. This is cheap and keeps the generic shelf parser shared.
    if track_section {
        if let Some(section_list) = find_section_list_in_contents(value) {
            let sections =
                section_list.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
            let (parsed_tracks, next) =
                collect_track_sections(&sections, &mut parser, None, None, &[]);
            tracks = parsed_tracks;
            continuation = continuation.or_else(|| next.map(PageToken::new));
        }
    } else {
        for shelf in shelves {
            items.extend(shelf.items);
        }
    }
    if continuation.is_none() {
        continuation = continuation_from_shelf;
    }

    parser.finish(LibraryPage { section, items, tracks, continuation })
}

pub(crate) fn parse_history(value: &Value) -> ParseOutcome<HistoryPage> {
    let mut parser = Parser::new();
    let mut groups = Vec::new();
    let mut continuation = None;
    let sections = find_section_list_in_contents(value)
        .and_then(|section_list| {
            continuation = continuation_from(section_list);
            section_list.get("contents").and_then(Value::as_array)
        })
        .cloned()
        .unwrap_or_default();
    for section in &sections {
        let Some(key) = renderer_key(section) else {
            continue;
        };
        let inner = section.get(key).unwrap_or(section);
        match key {
            "musicShelfRenderer" | "musicPlaylistShelfRenderer" => {
                let title = trimmed_nonempty(text_at(inner, "title"))
                    .unwrap_or_else(|| "History".to_owned());
                let mut tracks = Vec::new();
                if let Some(contents) = inner.get("contents").and_then(Value::as_array) {
                    for entry in contents {
                        let Some(entry_key) = renderer_key(entry) else {
                            continue;
                        };
                        let entry_inner = entry.get(entry_key).unwrap_or(entry);
                        match entry_key {
                            "musicResponsiveListItemRenderer" | "musicMultiRowListItemRenderer" => {
                                if let Some(track) =
                                    track_from_responsive(entry_inner, None, None, &[])
                                {
                                    tracks.push(track);
                                }
                            }
                            "continuationItemRenderer" => {
                                continuation =
                                    continuation.or_else(|| continuation_from(entry_inner));
                            }
                            key if is_known_ignored_renderer(key) => {}
                            key => parser.skip(key),
                        }
                    }
                }
                if !tracks.is_empty() {
                    groups.push(HistoryGroup { title, tracks });
                }
                continuation = continuation
                    .or_else(|| continuation_from(inner))
                    .or_else(|| inner.get("contents").and_then(continuation_in_contents));
            }
            "messageRenderer" | "musicTastebuilderShelfRenderer" | "continuationItemRenderer" => {}
            key if is_known_ignored_renderer(key) => {}
            key => parser.skip(key),
        }
    }
    // A flat itemSection of rows with no shelf title still yields one group.
    if groups.is_empty() {
        let mut tracks = Vec::new();
        for section in &sections {
            let Some(key) = renderer_key(section) else {
                continue;
            };
            if key == "itemSectionRenderer" {
                let inner = section.get(key).unwrap_or(section);
                if let Some(contents) = inner.get("contents").and_then(Value::as_array) {
                    for entry in contents {
                        let Some(entry_key) = renderer_key(entry) else {
                            continue;
                        };
                        if entry_key == "musicResponsiveListItemRenderer" {
                            let entry_inner = entry.get(entry_key).unwrap_or(entry);
                            if let Some(track) = track_from_responsive(entry_inner, None, None, &[])
                            {
                                tracks.push(track);
                            }
                        }
                    }
                }
            }
        }
        if !tracks.is_empty() {
            groups.push(HistoryGroup { title: "History".to_owned(), tracks });
        }
    }
    parser.finish(HistoryPage { groups, continuation: continuation.map(PageToken::new) })
}

/// Extracts the radio/mix playlist id YouTube Music advertises for a single
/// video (`automixPreviewVideoRenderer` → `watchPlaylistEndpoint.playlistId`,
/// or the "Start mix" menu item). The first `next` response only carries the
/// selected video and this preview; the page then loads the radio queue with a
/// second `next` request for that playlist id.
pub(crate) fn radio_playlist_id(value: &Value) -> Option<String> {
    let mut automix = Vec::new();
    find_all_objects(value, "automixPreviewVideoRenderer", &mut automix);
    for renderer in automix {
        if let Some(id) = renderer
            .pointer("/content/automixPlaylistVideoRenderer/navigationEndpoint/watchPlaylistEndpoint/playlistId")
            .and_then(Value::as_str)
            .filter(|id| id.starts_with("RDAMVM") && id.len() > "RDAMVM".len())
        {
            return Some(id.to_owned());
        }
    }
    let mut panels = Vec::new();
    find_all_objects(value, "playlistPanelVideoRenderer", &mut panels);
    for renderer in panels {
        let Some(items) = renderer.pointer("/menu/menuRenderer/items").and_then(Value::as_array)
        else {
            continue;
        };
        for item in items {
            if let Some(id) = item
                .pointer("/menuNavigationItemRenderer/navigationEndpoint/watchEndpoint/playlistId")
                .and_then(Value::as_str)
                .filter(|id| id.starts_with("RDAMVM") && id.len() > "RDAMVM".len())
            {
                return Some(id.to_owned());
            }
        }
    }
    None
}

/// The album version (`ATV`) YouTube Music offers beside a video entry.
fn album_version(wrapper: &Value, primary: &Value) -> Option<Track> {
    let is_album =
        |renderer: &Value| find_music_video_type(renderer) == Some("MUSIC_VIDEO_TYPE_ATV");
    if is_album(primary) {
        return None;
    }
    wrapper
        .get("counterpart")
        .and_then(Value::as_array)?
        .iter()
        .take(4)
        .filter_map(|other| other.pointer("/counterpartRenderer/playlistPanelVideoRenderer"))
        .filter(|other| is_album(other))
        .find_map(track_from_playlist_panel)
}

pub(crate) fn parse_queue(value: &Value, video_id: Option<&str>) -> ParseOutcome<QueuePage> {
    let mut parser = Parser::new();
    let mut album_versions = Vec::new();
    let panel = value
        .pointer("/continuationContents/playlistPanelContinuation")
        .or_else(|| find_object(value, "playlistPanelRenderer"));
    let mut entries: Vec<(Track, bool)> = Vec::new();
    if let Some(panel) = panel
        && let Some(contents) = panel.get("contents").and_then(Value::as_array)
    {
        for entry in contents {
            let Some(key) = renderer_key(entry) else {
                continue;
            };
            let inner = entry.get(key).unwrap_or(entry);
            match key {
                "playlistPanelVideoRenderer" => {
                    let selected = inner.get("selected").and_then(Value::as_bool) == Some(true);
                    if let Some(track) = track_from_playlist_panel(inner) {
                        entries.push((track, selected));
                    }
                }
                "playlistPanelVideoWrapperRenderer" => {
                    let primary = inner
                        .get("primaryRenderer")
                        .and_then(|primary| primary.get("playlistPanelVideoRenderer"));
                    if let Some(primary) = primary {
                        // The selection mark stays on the primary entry.
                        let selected =
                            primary.get("selected").and_then(Value::as_bool) == Some(true);
                        if let Some(track) = track_from_playlist_panel(primary) {
                            if let Some(album) = album_version(inner, primary) {
                                album_versions.push((track.video_id.clone(), album));
                            }
                            entries.push((track, selected));
                        }
                    }
                }
                "automixPreviewVideoRenderer" => {}
                key if is_known_ignored_renderer(key) => {}
                key => parser.skip(key),
            }
        }
    }
    let current =
        entries.iter().find(|(_, selected)| *selected).map(|(track, _)| track.clone()).or_else(
            || {
                if video_id.is_some() && entries.len() == 1 {
                    entries.first().map(|(track, _)| track.clone())
                } else {
                    None
                }
            },
        );
    let up_next = entries
        .into_iter()
        .filter(|(_, selected)| !*selected)
        .map(|(track, selected)| QueueEntry { track, selected, source: None })
        .collect();
    let continuation = panel
        .and_then(|panel| {
            continuation_from(panel)
                .or_else(|| panel.get("contents").and_then(continuation_in_contents))
        })
        .or_else(|| continuation_from(value))
        .map(PageToken::new);
    let mut panels = Vec::new();
    find_all_objects(value, "playlistPanelVideoRenderer", &mut panels);
    let episodes = panels
        .iter()
        .filter(|panel| row_music_video_type(panel) == Some(VideoType::PodcastEpisode))
        .filter_map(|panel| panel.get("videoId").and_then(Value::as_str).map(str::to_owned))
        .take(256)
        .collect();
    let own_uploads = panels
        .into_iter()
        .filter(|panel| row_music_video_type(panel) == Some(VideoType::MusicUploaded))
        .filter_map(|panel| panel.get("videoId").and_then(Value::as_str).map(str::to_owned))
        .take(256)
        .collect();
    parser.finish(QueuePage {
        current,
        up_next,
        continuation,
        album_versions,
        own_uploads,
        episodes,
        recommendations: Vec::new(),
    })
}

pub(crate) fn parse_lyrics_link(value: &Value, video_id: &str) -> ParseOutcome<Option<LyricsLink>> {
    let parser = Parser::new();
    let mut tabs = Vec::new();
    find_all_objects(value, "tabRenderer", &mut tabs);
    for tab in tabs {
        let Some(browse_id) = tab
            .pointer("/endpoint/browseEndpoint/browseId")
            .and_then(Value::as_str)
            .filter(|id| id.starts_with("MPLY"))
        else {
            continue;
        };
        let title = tab
            .get("title")
            .map(text)
            .and_then(trimmed_nonempty)
            .or_else(|| {
                tab.pointer("/endpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
                    .and_then(Value::as_str)
                    .map(|_| "Lyrics".to_owned())
            });
        return parser.finish(Some(LyricsLink {
            video_id: video_id.to_owned(),
            browse_id: browse_id.to_owned(),
            title,
        }));
    }
    // Fallback: any browseEndpoint with an MPLY id anywhere in the response.
    let mut browse = Vec::new();
    find_all_objects(value, "browseEndpoint", &mut browse);
    for endpoint in browse {
        if let Some(browse_id) =
            endpoint.get("browseId").and_then(Value::as_str).filter(|id| id.starts_with("MPLY"))
        {
            return parser.finish(Some(LyricsLink {
                video_id: video_id.to_owned(),
                browse_id: browse_id.to_owned(),
                title: Some("Lyrics".to_owned()),
            }));
        }
    }
    parser.finish(None)
}

fn valid_channel_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 3
        || trimmed.len() > 128
        || !trimmed.starts_with("UC")
        || !trimmed.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn collect_browse_ids<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(id) = map.get("browseId").and_then(Value::as_str) {
                out.push(id);
            }
            for child in map.values() {
                collect_browse_ids(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_browse_ids(item, out);
            }
        }
        _ => {}
    }
}

fn channel_id_under(value: Option<&Value>) -> Option<String> {
    let mut ids = Vec::new();
    collect_browse_ids(value?, &mut ids);
    ids.into_iter().find_map(valid_channel_id)
}

fn account_channel_id(header: &Value) -> Option<String> {
    // Only fields that belong to the active account header may identify the
    // signed-in channel. Never fall back to scanning the whole header, which can
    // contain endpoints for linked/recommended channels or the account switcher.
    channel_id_under(header.get("channelHandle"))
        .or_else(|| channel_id_under(header.get("accountPhoto")))
        .or_else(|| channel_id_under(header.get("accountByline")))
}

/// The identity id of a signed-in response; absent when the response does not
/// say it was answered for a signed-in identity.
pub(crate) fn account_datasync_id(value: &Value) -> Option<String> {
    let id = value.pointer("/responseContext/mainAppWebResponseContext/datasyncId")?.as_str()?;
    trimmed_nonempty(id.to_owned()).filter(|id| !id.trim_matches('|').is_empty())
}

/// Names (never values) of the account-menu fields present in a response, for
/// safe diagnostics when a real account menu shape is first seen.
pub(crate) fn account_menu_field_names(value: &Value) -> Vec<&'static str> {
    let mut names = Vec::new();
    let header = find_object(value, "activeAccountHeaderRenderer");
    if header.is_some() {
        names.push("activeAccountHeaderRenderer");
    }
    if let Some(header) = header {
        if header.get("accountName").is_some() {
            names.push("accountName");
        }
        if header.get("channelHandle").is_some() {
            names.push("channelHandle");
        }
        if trimmed_nonempty(text_at(header, "channelHandle")).is_some() {
            names.push("channelHandle.text");
        }
        if header
            .pointer("/channelHandle/runs/0/navigationEndpoint/browseEndpoint/browseId")
            .is_some()
        {
            names.push("channelHandle.navigationEndpoint.browseEndpoint.browseId");
        }
        if channel_id_under(header.get("channelHandle")).is_some() {
            names.push("channelHandle.browseEndpoint.browseId");
        }
        if header.get("accountPhoto").is_some() {
            names.push("accountPhoto");
        }
        if header.get("accountPhoto").and_then(|photo| best_thumbnail(photo, 128)).is_some() {
            names.push("accountPhoto.thumbnails");
        }
        if channel_id_under(header.get("accountPhoto")).is_some() {
            names.push("accountPhoto.browseEndpoint.browseId");
        }
        if header.get("accountByline").is_some() {
            names.push("accountByline");
        }
    }
    if account_datasync_id(value).is_some() {
        names.push("responseContext.datasyncId");
    }
    let mut items = Vec::new();
    find_all_objects(value, "accountItemRenderer", &mut items);
    if !items.is_empty() {
        names.push("accountItemRenderer");
    }
    let mut menus = Vec::new();
    find_all_objects(value, "multiPageMenuRenderer", &mut menus);
    if !menus.is_empty() {
        names.push("multiPageMenuRenderer");
    }
    let mut links = Vec::new();
    find_all_objects(value, "compactLinkRenderer", &mut links);
    if !links.is_empty() {
        names.push("compactLinkRenderer");
    }
    names
}

/// Records only the field names present in an account menu response.
pub(crate) fn log_account_menu_fields(value: &Value) {
    let names = account_menu_field_names(value);
    if names.is_empty() {
        ytm_log::info!("account menu fields present: none");
    } else {
        ytm_log::info!("account menu fields present: {}", names.join(", "));
    }
}

pub(crate) fn parse_account(value: &Value) -> Option<AccountProfile> {
    let header = find_object(value, "activeAccountHeaderRenderer");
    let name = header.and_then(|header| trimmed_nonempty(text_at(header, "accountName"))).or_else(
        || {
            let mut items = Vec::new();
            find_all_objects(value, "accountItemRenderer", &mut items);
            items.into_iter().find_map(|item| trimmed_nonempty(text_at(item, "accountName")))
        },
    )?;
    let handle = header.and_then(|header| trimmed_nonempty(text_at(header, "channelHandle")));
    let channel_id = header.and_then(account_channel_id);
    let avatar = header.and_then(|header| {
        header
            .get("accountPhoto")
            .and_then(|photo| best_thumbnail(photo, 128))
            .or_else(|| find_artwork(header, 128))
    });
    let membership = music_premium_in_menu(value);
    let is_premium = membership == Some(true);
    let datasync_id = account_datasync_id(value);
    Some(AccountProfile {
        name,
        handle,
        channel_id,
        datasync_id,
        avatar,
        is_premium,
        membership_unknown: membership.is_none(),
    })
}

/// Whether the menu says member (`Some(true)`), offers to upgrade
/// (`Some(false)`) or says neither.
fn music_premium_in_menu(menu: &Value) -> Option<bool> {
    let mut menus = Vec::new();
    find_all_objects(menu, "multiPageMenuRenderer", &mut menus);
    if menus.is_empty() {
        return None;
    }
    let mut headers = Vec::new();
    find_all_objects(menu, "activeAccountHeaderRenderer", &mut headers);
    if headers.is_empty() {
        return None;
    }
    let mut links = Vec::new();
    find_all_objects(menu, "compactLinkRenderer", &mut links);
    let icon = |icon: &str| {
        links
            .iter()
            .any(|link| link.pointer("/icon/iconType").and_then(Value::as_str) == Some(icon))
    };
    let mut browse = Vec::new();
    find_all_objects(menu, "browseEndpoint", &mut browse);
    let page = |id: &str, path: &str| {
        browse.iter().any(|endpoint| {
            endpoint.get("browseId").and_then(Value::as_str) == Some(id)
                || endpoint
                    .get("canonicalBaseUrl")
                    .and_then(Value::as_str)
                    .is_some_and(|url| url.starts_with(path))
        }) || {
            let mut urls = Vec::new();
            find_all_objects(menu, "url", &mut urls);
            urls.iter().any(|url| url.as_str().is_some_and(|url| url.contains(path)))
        }
    };
    let upgrade = icon("UNLIMITED") || page("SPunlimited", "/music_premium");
    let member = icon("MONETIZATION_ON") || page("SPmemberships", "/paid_memberships");
    (upgrade || member).then_some(!upgrade)
}

/// Finds the album's `OLAK…` playlist id in an album browse response.
pub(crate) fn album_playlist_id(value: &Value) -> Option<String> {
    let header = find_object(value, "musicResponsiveHeaderRenderer")
        .or_else(|| find_object(value, "musicDetailHeaderRenderer"));
    if let Some(header) = header {
        let mut endpoints = Vec::new();
        find_all_objects(header, "watchPlaylistEndpoint", &mut endpoints);
        for endpoint in endpoints {
            if let Some(id) = endpoint.get("playlistId").and_then(Value::as_str)
                && id.starts_with("OLAK")
            {
                return Some(id.to_owned());
            }
        }
    }
    let mut endpoints = Vec::new();
    find_all_objects(value, "watchPlaylistEndpoint", &mut endpoints);
    endpoints
        .iter()
        .filter_map(|endpoint| endpoint.get("playlistId").and_then(Value::as_str))
        .find(|id| id.starts_with("OLAK"))
        .map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LibraryToggle {
    pub saved: bool,
    pub add: String,
    pub remove: String,
}

/// Finds the Save-to-library feedback tokens in a `next` panel menu.
pub(crate) fn find_library_toggle(value: &Value, video_id: &str) -> Option<LibraryToggle> {
    let mut renderers = Vec::new();
    find_all_objects(value, "playlistPanelVideoRenderer", &mut renderers);
    for renderer in renderers {
        if renderer.get("videoId").and_then(Value::as_str) == Some(video_id)
            && let Some(menu) = renderer.get("menu")
        {
            let inner = menu.get("menuRenderer").unwrap_or(menu);
            if let Some(toggle) = toggle_from_menu(inner) {
                return Some(toggle);
            }
        }
    }
    // Do not fall back to an arbitrary menu: a menu belonging to another track or
    // entity carries a different feedback token and would modify the wrong item.
    None
}

fn toggle_from_menu(menu: &Value) -> Option<LibraryToggle> {
    for item in menu.get("items").and_then(Value::as_array).into_iter().flatten() {
        let Some(toggle) = item.get("toggleMenuServiceItemRenderer") else {
            continue;
        };
        let token = |key: &str| -> Option<String> {
            toggle
                .pointer(&format!("/{key}/feedbackEndpoint/feedbackToken"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let (Some(default), Some(toggled)) =
            (token("defaultServiceEndpoint"), token("toggledServiceEndpoint"))
        else {
            continue;
        };
        let default_icon =
            toggle.pointer("/defaultIcon/iconType").and_then(Value::as_str).unwrap_or_default();
        let saved = match default_icon {
            "BOOKMARK_BORDER" | "LIBRARY_ADD" => {
                toggle.get("isToggled").and_then(Value::as_bool) == Some(true)
            }
            "BOOKMARK" | "LIBRARY_SAVED" | "LIBRARY_REMOVE" => true,
            _ => continue,
        };
        return Some(LibraryToggle { saved, add: default, remove: toggled });
    }
    None
}

pub(crate) fn find_feedback_processed(value: &Value) -> bool {
    value.pointer("/feedbackResponses/0/isProcessed").and_then(Value::as_bool) == Some(true)
}

fn explore_link_from_renderer(renderer: &Value) -> Option<ExploreLink> {
    let title = trimmed_nonempty(text_at(renderer, "buttonText"))?;
    let endpoint = renderer.pointer("/clickCommand/browseEndpoint")?;
    let browse_id = field_str(endpoint, "browseId")?;
    let params = field_str(endpoint, "params").filter(|value| !value.trim().is_empty());
    let color = renderer
        .pointer("/solid/leftStripeColor")
        .and_then(Value::as_u64)
        .map(|value| value as u32);
    Some(ExploreLink { title, browse_id, params, color })
}

fn collect_explore_links(items: &[Value], out: &mut Vec<ExploreLink>) {
    for item in items {
        if let Some(renderer) = item.get("musicNavigationButtonRenderer")
            && let Some(link) = explore_link_from_renderer(renderer)
        {
            out.push(link);
        }
    }
}

/// Parses the Explore landing page and its detail pages (New releases, Charts,
/// Moods & genres, mood/genre category). Shelves and cards reuse the home/card
/// parsers; navigation buttons become [`ExploreLink`]s. Unknown sections are
/// skipped and counted without failing the page.
pub(crate) fn parse_explore(value: &Value, browse_id: &str) -> ParseOutcome<ExplorePage> {
    let mut parser = Parser::new();
    let sections = find_section_list_in_contents(value)
        .and_then(|list| list.get("contents"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut navigation = Vec::new();
    let mut categories = Vec::new();
    for section in &sections {
        let Some(key) = renderer_key(section) else {
            continue;
        };
        let inner = section.get(key).unwrap_or(section);
        match key {
            "gridRenderer" => {
                if let Some(items) = inner.get("items").and_then(Value::as_array) {
                    let mut links = Vec::new();
                    collect_explore_links(items, &mut links);
                    if links.is_empty() {
                        continue;
                    }
                    if browse_id == "FEmusic_explore" && navigation.is_empty() {
                        navigation.extend(links);
                    } else {
                        categories.extend(links);
                    }
                }
            }
            "musicCarouselShelfRenderer" => {
                if let Some(items) = inner.get("contents").and_then(Value::as_array) {
                    collect_explore_links(items, &mut categories);
                }
            }
            _ => {}
        }
    }
    let (shelves, continuation) = parse_shelf_sections(&sections, &mut parser, None);
    let fallback_title = match browse_id {
        "FEmusic_explore" => "Explore",
        "FEmusic_new_releases" => "New releases",
        "FEmusic_charts" => "Charts",
        "FEmusic_moods_and_genres" => "Moods & genres",
        _ => "Explore",
    };
    let title = value
        .pointer("/header/musicHeaderRenderer/title")
        .map(text)
        .and_then(trimmed_nonempty)
        .unwrap_or_else(|| fallback_title.to_owned());
    parser.finish(ExplorePage { title, navigation, categories, shelves, continuation })
}

/// Parses the Charts browse response, reusing the Explore shelf parser. Only
/// shelves with at least one playable video item are kept; item order (chart
/// rank) is preserved. Unknown shapes yield an empty list, never an error.
pub(crate) fn parse_charts(value: &Value) -> ParseOutcome<Vec<Shelf>> {
    let outcome = parse_explore(value, "FEmusic_charts");
    let shelves = outcome
        .value
        .shelves
        .into_iter()
        .filter(|shelf| shelf.items.iter().any(|item| item.video_id.is_some()))
        .collect();
    ParseOutcome { value: shelves, stats: outcome.stats }
}

/// Finds the Related tab browse id in a `next` response. Tolerant of any
/// missing or changed shape.
pub(crate) fn related_tab_id(value: &Value) -> Option<String> {
    let mut tabs = Vec::new();
    find_all_objects(value, "tabRenderer", &mut tabs);
    for tab in tabs {
        let Some(browse_id) = tab
            .pointer("/endpoint/browseEndpoint/browseId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let page_type = tab
            .pointer("/endpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
            .and_then(Value::as_str);
        if browse_id.starts_with("MPTR") || page_type == Some("MUSIC_PAGE_TYPE_TRACK_RELATED") {
            return Some(browse_id.to_owned());
        }
    }
    None
}

/// Parses a Related browse response into playable items: only entries with a
/// video id, deduplicated in order, excluding the seed track, capped at 50.
/// Unknown shapes yield an empty list, never an error.
pub(crate) fn parse_related(value: &Value, video_id: &str) -> ParseOutcome<Vec<MediaItem>> {
    let mut parser = Parser::new();
    let (shelves, _) = parse_shelves_response(value, &mut parser);
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    'outer: for shelf in shelves {
        for item in shelf.items {
            if items.len() >= 50 {
                break 'outer;
            }
            let Some(candidate) = item.video_id.as_deref() else {
                continue;
            };
            if candidate.is_empty() || candidate == video_id {
                continue;
            }
            if seen.insert(candidate.to_owned()) {
                items.push(item);
            }
        }
    }
    parser.finish(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_html_parses_escaped_and_falls_back() {
        let html = r#"ytcfg.set({"INNERTUBE_API_KEY":"AIzaTESTKEY123456789","INNERTUBE_CLIENT_VERSION":"1.2026","VISITOR_DATA":"Cgt2aXNpdG9y"})"#;
        let parsed = parse_bootstrap_html(html).expect("bootstrap");
        assert_eq!(parsed.api_key, "AIzaTESTKEY123456789");
        assert_eq!(parsed.client_version, "1.2026");
        assert_eq!(parsed.visitor_data, "Cgt2aXNpdG9y");
        assert!(parse_bootstrap_html("<html></html>").is_err());
    }

    #[test]
    fn durations_clocks_years_and_counts_parse_defensively() {
        assert_eq!(parse_clock("3:40"), Some(220));
        assert_eq!(parse_clock("1:00:23"), Some(3623));
        assert_eq!(parse_clock("Live"), None);
        assert_eq!(parse_duration_words("10 songs • 38 minutes"), 2280);
        assert_eq!(parse_duration_words("49 songs • 3 hours, 8 minutes"), 11280);
        assert_eq!(parse_track_count("49 songs"), 49);
        assert_eq!(parse_track_count("1 track"), 1);
        assert_eq!(parse_track_count("4 hours, 2 minutes"), 0);
        assert_eq!(parse_year("Album • 1994"), Some(1994));
        assert_eq!(parse_year("Album"), None);
    }

    fn row_json(title: &str, subtitle: Value, extra_columns: Vec<Value>) -> Value {
        let mut columns = vec![
            serde_json::json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                {"text": title, "navigationEndpoint": {"watchEndpoint": {"videoId": "v1"}}}
            ]}}}),
            serde_json::json!({"musicResponsiveListItemFlexColumnRenderer": {"text": subtitle}}),
        ];
        columns.extend(extra_columns);
        serde_json::json!({
            "musicResponsiveListItemRenderer": {
                "flexColumns": columns,
                "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "3:40"}]}}}]
            }
        })
    }

    fn text_column(text: &str) -> Value {
        serde_json::json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": text}]}}})
    }

    #[test]
    fn live_album_rows_carry_play_counts_and_missing_column_is_none() {
        let value: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/album.json")).unwrap();
        let page = parse_album(&value, "MPREb_JCxqCCAndci").value;
        assert!(page.play_count.is_none(), "live album header has no album-level count");
        let first = page.tracks[0].play_count.as_ref().expect("first track count");
        assert_eq!(first.text, "26M plays");
        assert_eq!(first.value, Some(26_000_000));
        let second = page.tracks[1].play_count.as_ref().expect("second track count");
        assert_eq!(second.text, "2.6B plays");
        assert_eq!(second.value, Some(2_600_000_000));

        // SYNTHETIC: album row with an empty count column keeps no count.
        let without = row_json(
            "No Count",
            serde_json::json!({"runs": []}),
            vec![serde_json::json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {}}})],
        );
        let value = serde_json::json!({
            "header": {"musicResponsiveHeaderRenderer": {
                "title": {"runs": [{"text": "Synthetic Album"}]},
                "subtitle": {"runs": [{"text": "Album"}, {"text": " • "}, {"text": "2026"}]},
                "secondSubtitle": {"runs": [{"text": "1 song"}, {"text": " • "}, {"text": "3 minutes"}]}
            }},
            "contents": {"twoColumnBrowseResultsRenderer": {"secondaryContents": {"sectionListRenderer": {"contents": [
                {"musicShelfRenderer": {"contents": [without]}}
            ]}}}}
        });
        let page = parse_album(&value, "MPREb_synthetic").value;
        assert_eq!(page.tracks.len(), 1);
        assert!(page.tracks[0].play_count.is_none());
    }

    #[test]
    fn non_english_count_labels_keep_text_and_parse_only_when_safe() {
        let cases = [
            ("1,2 Mio. Aufrufe", Some(1_200_000)),
            ("2,6 Mrd. Aufrufe", Some(2_600_000_000)),
            ("3406万回視聴", Some(34_060_000)),
            ("17억회", Some(1_700_000_000)),
            ("1 234 vues", Some(1_234)),
            ("1,2 mil visualizações", Some(1_200)),
            ("1,234 views", Some(1_234)),
            ("1.2K plays", Some(1_200)),
        ];
        for (text, value) in cases {
            let parsed = play_count_from_text(text, false)
                .unwrap_or_else(|| panic!("{text:?} should be recognized as a count"));
            assert_eq!(parsed.text, text, "display text must be kept verbatim");
            assert_eq!(parsed.value, value, "{text:?}");
        }
        // SYNTHETIC non-English dedicated column is recognized by position.
        let row = row_json(
            "Nicht Englisch",
            serde_json::json!({"runs": []}),
            vec![text_column("1,2 Mio. Aufrufe")],
        );
        let track = track_from_responsive(&row["musicResponsiveListItemRenderer"], None, None, &[])
            .expect("track");
        assert_eq!(track.play_count.as_ref().unwrap().text, "1,2 Mio. Aufrufe");
        assert_eq!(track.play_count.as_ref().unwrap().value, Some(1_200_000));

        // Ambiguous labels keep their text but never guess a number.
        let ambiguous = play_count_from_text("1,2 Foo", true).expect("structural count label");
        assert_eq!(ambiguous.text, "1,2 Foo");
        assert_eq!(ambiguous.value, None);
        for not_a_count in ["2Pac", "2024", "50 Cent", "10 songs", "3:40", "Album", "1994"] {
            assert!(
                play_count_from_text(not_a_count, false).is_none(),
                "{not_a_count:?} must not be treated as a count"
            );
        }
    }

    #[test]
    fn live_search_song_and_video_rows_carry_counts() {
        let value: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/search.json")).unwrap();
        let page = parse_search(&value, "mariah carey", SearchFilter::All).value;
        let items: Vec<&MediaItem> = page.shelves.iter().flat_map(|shelf| &shelf.items).collect();
        let song = items
            .iter()
            .find(|item| {
                item.kind == ItemKind::Song && item.title == "All I Want for Christmas Is You"
            })
            .expect("song result");
        let count = song.play_count.as_ref().expect("song play count");
        assert_eq!(count.text, "2.6B plays");
        assert_eq!(count.value, Some(2_600_000_000));

        let video = items
            .iter()
            .find(|item| item.kind == ItemKind::Video && item.title.contains("SuperFestive"))
            .expect("video result");
        let count = video.play_count.as_ref().expect("video view count");
        assert_eq!(count.text, "238M views");
        assert_eq!(count.value, Some(238_000_000));

        let playlist_with_songs = items
            .iter()
            .find(|item| item.title == "Never-Ending Christmas")
            .expect("playlist result");
        assert!(
            playlist_with_songs.play_count.is_none(),
            "a song count in a playlist subtitle is not a play count"
        );
    }

    #[test]
    fn live_artist_top_songs_carry_play_counts() {
        let value: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/artist.json")).unwrap();
        let artist = parse_artist(&value, "UCfixture").value;
        let count = artist.top_tracks[0].play_count.as_ref().expect("top song count");
        assert_eq!(count.text, "2.6B plays");
        assert_eq!(count.value, Some(2_600_000_000));
    }

    #[test]
    fn playlist_header_views_and_album_header_count_are_read_when_present() {
        // SYNTHETIC: playlist header views sit first in secondSubtitle (views • songs • duration).
        let playlist = serde_json::json!({
            "header": {"musicResponsiveHeaderRenderer": {
                "title": {"runs": [{"text": "Synthetic Playlist"}]},
                "subtitle": {"runs": [{"text": "Playlist"}, {"text": " • "}, {"text": "2026"}]},
                "secondSubtitle": {"runs": [
                    {"text": "12M views"}, {"text": " • "},
                    {"text": "49 songs"}, {"text": " • "},
                    {"text": "3 hours, 8 minutes"}
                ]}
            }},
            "contents": {"twoColumnBrowseResultsRenderer": {"secondaryContents": {"sectionListRenderer": {"contents": []}}}}
        });
        let page = parse_playlist(&playlist, "PLsynthetic").value;
        let count = page.play_count.as_ref().expect("playlist views");
        assert_eq!(count.text, "12M views");
        assert_eq!(count.value, Some(12_000_000));

        // SYNTHETIC: an album header count appears after the year in subtitle.
        let album = serde_json::json!({
            "header": {"musicResponsiveHeaderRenderer": {
                "title": {"runs": [{"text": "Synthetic Album"}]},
                "subtitle": {"runs": [
                    {"text": "Album"}, {"text": " • "}, {"text": "2026"},
                    {"text": " • "}, {"text": "5.5M plays"}
                ]},
                "secondSubtitle": {"runs": [{"text": "1 song"}, {"text": " • "}, {"text": "3 minutes"}]}
            }},
            "contents": {"twoColumnBrowseResultsRenderer": {"secondaryContents": {"sectionListRenderer": {"contents": []}}}}
        });
        let page = parse_album(&album, "MPREb_synthetic").value;
        let count = page.play_count.as_ref().expect("album header count");
        assert_eq!(count.text, "5.5M plays");
        assert_eq!(count.value, Some(5_500_000));

        let live_playlist: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/playlist.json")).unwrap();
        assert!(parse_playlist(&live_playlist, "PLlive").value.play_count.is_none());
    }

    #[test]
    fn unknown_renderer_is_skipped_and_counted_without_losing_known_items() {
        let row = serde_json::json!({
            "musicResponsiveListItemRenderer": {
                "flexColumns": [
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Track"}]}}},
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Song"}, {"text": " • "}, {"text": "Artist"}]}}}
                ],
                "playlistItemData": {"videoId": "v1"},
                "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": {"simpleText": "3:40"}}}]
            }
        });
        let shelf = serde_json::json!({
            "musicShelfRenderer": {"title": {"simpleText": "Songs"}, "contents": [row]}
        });
        let value = serde_json::json!({
            "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                {"mysteryRenderer": {"title": {"simpleText": "???"}}},
                shelf
            ]}}}}]}}
        });
        let outcome = parse_home(&value);
        assert_eq!(outcome.value.shelves.len(), 1);
        assert_eq!(outcome.value.shelves[0].items[0].title, "Track");
        assert_eq!(outcome.stats.skipped.get("mysteryRenderer"), Some(&1));
    }

    #[test]
    fn library_toggle_is_not_taken_from_a_different_tracks_menu() {
        let menu = serde_json::json!({
            "menuRenderer": {"items": [
                {"toggleMenuServiceItemRenderer": {
                    "defaultIcon": {"iconType": "BOOKMARK_BORDER"},
                    "isToggled": false,
                    "defaultServiceEndpoint": {"feedbackEndpoint": {"feedbackToken": "WRONG_ADD"}},
                    "toggledServiceEndpoint": {"feedbackEndpoint": {"feedbackToken": "WRONG_REMOVE"}}
                }}
            ]}
        });
        let renderer = serde_json::json!({
            "playlistPanelVideoRenderer": {
                "title": {"runs": [{"text": "Other Track"}]},
                "videoId": "other-video",
                "longBylineText": {"runs": [{"text": "Other Artist"}]},
                "menu": menu
            }
        });
        let panel = serde_json::json!({"contents": [renderer]});
        let queue = serde_json::json!({"content": {"playlistPanelRenderer": panel}});
        let tab = serde_json::json!({"content": {"musicQueueRenderer": queue}});
        let tabs = serde_json::json!({"tabs": [{"tabRenderer": tab}]});
        let value = serde_json::json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {"watchNextTabbedResultsRenderer": tabs}
                }
            }
        });
        assert!(
            find_library_toggle(&value, "requested-video").is_none(),
            "must not return another track's feedback token"
        );
        let found = find_library_toggle(&value, "other-video").expect("matching toggle");
        assert_eq!(found.add, "WRONG_ADD");
        assert_eq!(found.remove, "WRONG_REMOVE");
    }

    #[test]
    fn a_playlist_track_without_an_album_is_not_given_the_playlist_title_as_its_album() {
        let header = serde_json::json!({
            "musicResponsiveHeaderRenderer": {
                "title": {"runs": [{"text": "My Playlist"}]},
                "secondSubtitle": {"runs": [{"text": "1 song • 4 minutes"}]}
            }
        });
        let row = serde_json::json!({
            "musicResponsiveListItemRenderer": {
                "flexColumns": [
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Track Title", "navigationEndpoint": {"watchEndpoint": {"videoId": "v1"}}}]}}},
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                        {"text": "Artist Name", "navigationEndpoint": {"browseEndpoint": {"browseId": "UC1", "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ARTIST"}}}}}
                    ]}}},
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": []}}}
                ],
                "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "3:20"}]}}}]
            }
        });
        let value = serde_json::json!({
            "header": header,
            "contents": {"twoColumnBrowseResultsRenderer": {"secondaryContents": {"sectionListRenderer": {"contents": [
                {"musicPlaylistShelfRenderer": {"contents": [row]}}
            ]}}}}
        });
        let page = parse_playlist(&value, "PLtest");
        assert_eq!(page.value.tracks.len(), 1);
        assert_eq!(page.value.tracks[0].title, "Track Title");
        assert_eq!(page.value.tracks[0].artists[0].name, "Artist Name");
        assert_eq!(page.value.tracks[0].duration_secs, Some(200));
        assert_eq!(page.value.tracks[0].album, None, "playlist title leaked into album");
    }

    #[test]
    fn playlist_recommended_songs_shelf_is_kept_out_of_playlist_tracks() {
        let row = |video: &str, title: &str, set: Option<&str>| {
            let mut data = serde_json::json!({"videoId": video});
            if let Some(set) = set {
                data["playlistSetVideoId"] = serde_json::json!(set);
            }
            serde_json::json!({
                "musicResponsiveListItemRenderer": {
                    "flexColumns": [
                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                            {"text": title, "navigationEndpoint": {"watchEndpoint": {"videoId": video}}}
                        ]}}},
                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                            {"text": "Artist Name"}
                        ]}}}
                    ],
                    "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "3:20"}]}}}],
                    "playlistItemData": data
                }
            })
        };
        let next_item = |token: &str| {
            serde_json::json!({"continuationItemRenderer": {
                "continuationEndpoint": {"continuationCommand": {"token": token}}
            }})
        };
        // SYNTHETIC: a playlist shelf plus YouTube Music's separate Recommended
        // songs shelf, which has no playlist setVideoId and its own cursor.
        let value = serde_json::json!({
            "header": {"musicResponsiveHeaderRenderer": {
                "title": {"runs": [{"text": "Synthetic Playlist"}]},
                "secondSubtitle": {"runs": [{"text": "2 songs"}]}
            }},
            "contents": {"twoColumnBrowseResultsRenderer": {"secondaryContents": {"sectionListRenderer": {"contents": [
                {"musicPlaylistShelfRenderer": {"contents": [
                    row("p1", "Playlist One", Some("SET_1")),
                    row("p2", "Playlist Two", Some("SET_2")),
                    next_item("PLAYLIST_NEXT")
                ]}},
                {"musicShelfRenderer": {
                    "title": {"simpleText": "Recommended songs"},
                    "contents": [
                        row("r1", "Recommended One", None),
                        next_item("RECOMMENDED_NEXT")
                    ]
                }}
            ]}}}}
        });
        let page = parse_playlist(&value, "PLsynthetic").value;
        let track_ids: Vec<&str> = page.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(track_ids, ["p1", "p2"]);
        assert_eq!(page.track_count, 2, "recommended songs must not be counted as tracks");
        assert_eq!(page.tracks[0].set_video_id.as_deref(), Some("SET_1"));
        assert_eq!(page.tracks[1].set_video_id.as_deref(), Some("SET_2"));
        assert_eq!(
            page.continuation.as_ref().map(PageToken::as_str),
            Some("PLAYLIST_NEXT"),
            "the recommended shelf's cursor is not the playlist's"
        );
        let rec_ids: Vec<&str> = page.recommendations.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(rec_ids, ["r1"]);
        assert_eq!(page.recommendations[0].set_video_id, None);

        // SYNTHETIC: a continuation with both shelves keeps them apart too.
        let continuation = serde_json::json!({
            "continuationContents": {"sectionListContinuation": {"contents": [
                {"musicPlaylistShelfRenderer": {"contents": [
                    row("p3", "Playlist Three", Some("SET_3")),
                    next_item("PLAYLIST_NEXT_2")
                ]}},
                {"musicShelfRenderer": {
                    "title": {"simpleText": "Recommended songs"},
                    "contents": [
                        row("r2", "Recommended Two", None),
                        next_item("RECOMMENDED_NEXT_2")
                    ]
                }}
            ]}}
        });
        let next = parse_playlist_continuation(&continuation, "PLsynthetic").value;
        let next_ids: Vec<&str> = next.tracks.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(next_ids, ["p3"]);
        assert_eq!(next.track_count, 1);
        assert_eq!(next.continuation.as_ref().map(PageToken::as_str), Some("PLAYLIST_NEXT_2"));
        let next_rec_ids: Vec<&str> =
            next.recommendations.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(next_rec_ids, ["r2"]);
    }

    #[test]
    fn malformed_rows_and_missing_fields_do_not_panic() {
        let bad_row = serde_json::json!({
            "musicResponsiveListItemRenderer": {"flexColumns": "bad"}
        });
        let empty_row = serde_json::json!({"musicResponsiveListItemRenderer": {}});
        let bad_shelf = serde_json::json!({
            "musicShelfRenderer": {"contents": [bad_row, empty_row]}
        });
        let nested = serde_json::json!({
            "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [bad_shelf]}}}}]}}
        });
        for value in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"contents": {"singleColumnBrowseResultsRenderer": {"tabs": []}}}),
            serde_json::json!({"contents": "wrong"}),
            nested,
        ] {
            let home = parse_home(&value);
            let _ = home.value.shelves.len();
            let _ = parse_search(&value, "q", SearchFilter::All);
            let _ = parse_album(&value, "MPREb_x");
            let _ = parse_playlist(&value, "PLx");
            let _ = parse_artist(&value, "UCx");
            let _ = parse_library(&value, LibrarySection::Songs);
            let _ = parse_history(&value);
            let _ = parse_queue(&value, Some("v"));
            let _ = parse_lyrics_link(&value, "v");
            let _ = parse_account(&value);
        }
    }

    #[test]
    fn f417_ugc_and_privately_owned_music_video_types_map_correctly() {
        let row = |video_type: &str| {
            serde_json::json!({
                "flexColumns": [
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Track"}]}}},
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist"}]}}}
                ],
                "playlistItemData": {"videoId": "vid1"},
                "navigationEndpoint": {
                    "watchEndpoint": {
                        "videoId": "vid1",
                        "watchEndpointMusicSupportedConfigs": {
                            "watchEndpointMusicConfig": {"musicVideoType": video_type}
                        }
                    }
                }
            })
        };
        let ugc = track_from_responsive(&row("MUSIC_VIDEO_TYPE_UGC"), None, None, &[])
            .expect("UGC track");
        assert!(ugc.is_video, "UGC must be a music video");
        let private =
            track_from_responsive(&row("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK"), None, None, &[])
                .expect("privately owned track");
        assert!(!private.is_video, "privately owned track is an upload, not a music video");
        let omv = track_from_responsive(&row("MUSIC_VIDEO_TYPE_OMV"), None, None, &[])
            .expect("OMV track");
        assert!(omv.is_video);
        let atv = track_from_responsive(&row("MUSIC_VIDEO_TYPE_ATV"), None, None, &[])
            .expect("ATV track");
        assert!(!atv.is_video);
    }

    #[test]
    fn a_real_album_card_opens_its_page_and_keeps_the_list_of_its_play_button() {
        let row = serde_json::json!({
            "title": {"runs": [{"text": "Discovery", "navigationEndpoint": {"browseEndpoint": {
                "browseId": "MPREb_real",
                "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}}
            }}}]},
            "subtitle": {"runs": [{"text": "Album"}, {"text": " • "}, {"text": "Daft Punk"}]},
            "navigationEndpoint": {"browseEndpoint": {
                "browseId": "MPREb_real",
                "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}}
            }},
            "thumbnailOverlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {
                "playNavigationEndpoint": {"watchEndpoint": {"videoId": "firstSong01", "playlistId": "OLAK5uy_real"}}
            }}}}
        });
        let item = media_item_from_two_row(&row).expect("item");
        assert_eq!(item.kind, ItemKind::Album);
        assert_eq!(item.browse_id.as_deref(), Some("MPREb_real"));
        assert_eq!(item.playlist_id.as_deref(), Some("OLAK5uy_real"));
        assert_eq!(item.video_id.as_deref(), Some("firstSong01"));
    }

    #[test]
    fn card_subtitle_separates_runs_that_lack_bullets() {
        let row = serde_json::json!({
            "musicTwoRowItemRenderer": {
                "title": {"runs": [{"text": "Presenting Daft Punk"}]},
                "subtitle": {"runs": [
                    {"text": "Playlist"},
                    {"text": "YouTube Music"},
                    {"text": "2,173 songs"}
                ]},
                "navigationEndpoint": {"browseEndpoint": {
                    "browseId": "VLPLtest",
                    "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_PLAYLIST"}}
                }}
            }
        });
        let item = media_item_from_two_row(&row["musicTwoRowItemRenderer"]).expect("item");
        assert_eq!(item.subtitle, "Playlist • YouTube Music • 2,173 songs");
        assert_eq!(item.kind, ItemKind::Playlist);

        // Explicit separators and spaced style runs keep their original text.
        let spaced = serde_json::json!({"runs": [{"text": "13.5M"}, {"text": " subscribers"}]});
        assert_eq!(subtitle_text(&spaced), "13.5M subscribers");
        let explicit = serde_json::json!({"runs": [
            {"text": "Artist"}, {"text": " • "}, {"text": "72.2M monthly audience"}
        ]});
        assert_eq!(subtitle_text(&explicit), "Artist • 72.2M monthly audience");
    }

    #[test]
    fn joiner_runs_stay_in_one_artist_field() {
        let row = serde_json::json!({
            "musicResponsiveListItemRenderer": {
                "flexColumns": [
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                        {"text": "Get Lucky", "navigationEndpoint": {"watchEndpoint": {"videoId": "v1"}}}
                    ]}}},
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                        {"text": "Song"}, {"text": " • "},
                        {"text": "Daft Punk", "navigationEndpoint": {"browseEndpoint": {"browseId": "UCdaft"}}},
                        {"text": " & "},
                        {"text": "Julian Casablancas", "navigationEndpoint": {"browseEndpoint": {"browseId": "UCjulian"}}}
                    ]}}}
                ],
                "navigationEndpoint": {"watchEndpoint": {"videoId": "v1"}}
            }
        });
        let item =
            media_item_from_responsive(&row["musicResponsiveListItemRenderer"]).expect("item");
        assert_eq!(item.subtitle, "Daft Punk & Julian Casablancas");
        assert_eq!(item.kind, ItemKind::Song);

        let segments = bullet_segments(&serde_json::json!({"runs": [
            {"text": "Daft Punk"}, {"text": ", "}, {"text": "Julian Casablancas"}
        ]}));
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "Daft Punk, Julian Casablancas");
    }

    #[test]
    fn artist_top_result_rows_inherit_card_artist() {
        let artist_card = serde_json::json!({
            "musicCardShelfRenderer": {
                "title": {"runs": [{"text": "Daft Punk", "navigationEndpoint": {"browseEndpoint": {
                    "browseId": "UCdaft",
                    "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ARTIST"}}
                }}}]},
                "subtitle": {"runs": [{"text": "Artist"}]},
                "onTap": {"browseEndpoint": {
                    "browseId": "UCdaft",
                    "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ARTIST"}}
                }},
                "contents": [
                    {"musicResponsiveListItemRenderer": {
                        "flexColumns": [
                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{
                                "text": "Get Lucky",
                                "navigationEndpoint": {"watchEndpoint": {"videoId": "v1"}}
                            }]}}},
                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                                {"text": "Song"}, {"text": " • "}, {"text": "4:08"}
                            ]}}}
                        ],
                        "playlistItemData": {"videoId": "v1"},
                        "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": {"simpleText": "4:08"}}}]
                    }},
                    {"musicResponsiveListItemRenderer": {
                        "flexColumns": [
                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{
                                "text": "Harder Better Faster Stronger",
                                "navigationEndpoint": {"watchEndpoint": {"videoId": "v2"}}
                            }]}}},
                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                                {"text": "Song"}, {"text": " • "},
                                {"text": "Daft Punk", "navigationEndpoint": {"browseEndpoint": {
                                    "browseId": "UCdaft",
                                    "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ARTIST"}}
                                }}}
                            ]}}}
                        ],
                        "playlistItemData": {"videoId": "v2"}
                    }}
                ]
            }
        });
        let value = serde_json::json!({
            "contents": {"tabbedSearchResultsRenderer": {"tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [artist_card]}}}}]}}
        });
        let page = parse_search(&value, "daft punk", SearchFilter::All);
        assert_eq!(page.value.shelves.len(), 1);
        let items = &page.value.shelves[0].items;
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].kind, ItemKind::Artist);
        assert_eq!(items[0].title, "Daft Punk");
        assert_eq!(items[1].title, "Get Lucky");
        assert_eq!(items[1].kind, ItemKind::Song);
        assert_eq!(items[1].subtitle, "Daft Punk");
        assert_eq!(items[1].duration_secs, Some(248));
        assert_eq!(items[2].subtitle, "Daft Punk");
    }

    #[test]
    fn live_artist_artwork_is_a_large_square_avatar() {
        let value: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/artist.json")).unwrap();
        let outcome = parse_artist(&value, "UCfixture");
        let artist = outcome.value;
        let art = artist.artwork.expect("artist artwork");
        let crate::ArtworkSource::Url { .. } = art.source else {
            panic!("expected remote artwork URL, got {:?}", art.source);
        };
        assert_eq!(art.width, art.height);
        assert!(
            art.width >= 512,
            "expected a >=512 square avatar, got {}x{}",
            art.width,
            art.height
        );
    }

    #[test]
    fn account_channel_id_is_parsed_from_every_sensible_header_place() {
        let header = |inner: Value| serde_json::json!({"activeAccountHeaderRenderer": inner});
        let from_later_run = header(serde_json::json!({
            "accountName": {"simpleText": "Listener"},
            "channelHandle": {"runs": [
                {"text": "@a"},
                {"text": "@b", "navigationEndpoint": {"browseEndpoint": {"browseId": "UCsecond"}}}
            ]}
        }));
        let profile = parse_account(&from_later_run).expect("profile");
        assert_eq!(profile.channel_id.as_deref(), Some("UCsecond"));

        let from_photo = header(serde_json::json!({
            "accountName": {"simpleText": "Listener"},
            "accountPhoto": {"runs": [{"navigationEndpoint": {"browseEndpoint": {"browseId": "UCphoto"}}}]}
        }));
        assert_eq!(parse_account(&from_photo).unwrap().channel_id.as_deref(), Some("UCphoto"));

        let from_byline = header(serde_json::json!({
            "accountName": {"simpleText": "Listener"},
            "accountByline": {"runs": [{"navigationEndpoint": {"browseEndpoint": {"browseId": "UCbyline"}}}]}
        }));
        assert_eq!(parse_account(&from_byline).unwrap().channel_id.as_deref(), Some("UCbyline"));

        let names = account_menu_field_names(&from_later_run);
        assert!(names.contains(&"channelHandle"));
        assert!(names.contains(&"channelHandle.browseEndpoint.browseId"));
        assert!(
            !names.iter().any(|name| name.contains("Listener") || name.contains("UC")),
            "{names:?}"
        );
    }

    #[test]
    fn account_without_a_handle_is_identified_by_the_response_datasync_id() {
        let menu = serde_json::json!({
            "responseContext": {"mainAppWebResponseContext": {"datasyncId": "BRAND||USER"}},
            "activeAccountHeaderRenderer": {"accountName": {"runs": [{"text": "Listener"}]}}
        });
        let profile = parse_account(&menu).expect("profile");
        assert_eq!(profile.handle, None);
        assert_eq!(profile.datasync_id.as_deref(), Some("BRAND||USER"));
        let names = account_menu_field_names(&menu);
        assert!(names.contains(&"responseContext.datasyncId"), "{names:?}");
        assert!(!names.iter().any(|name| name.contains("BRAND")), "{names:?}");

        let empty = serde_json::json!({
            "responseContext": {"mainAppWebResponseContext": {"datasyncId": "||"}},
            "activeAccountHeaderRenderer": {"accountName": {"simpleText": "Listener"}}
        });
        assert_eq!(parse_account(&empty).unwrap().datasync_id, None);
    }

    #[test]
    fn account_channel_id_ignores_non_active_header_browse_ids() {
        let header = |inner: Value| serde_json::json!({"activeAccountHeaderRenderer": inner});
        let other_channel_in_header = header(serde_json::json!({
            "accountName": {"simpleText": "Listener"},
            "navigationEndpoint": {"browseEndpoint": {"browseId": "UCrecommended"}},
            "button": {"navigationEndpoint": {"browseEndpoint": {"browseId": "UClinked"}}}
        }));
        let profile = parse_account(&other_channel_in_header).expect("profile");
        assert_eq!(
            profile.channel_id, None,
            "fallback must not pick a linked/recommended channel from elsewhere in the header"
        );
        let names = account_menu_field_names(&other_channel_in_header);
        assert!(!names.contains(&"header.browseEndpoint.browseId"), "{names:?}");
    }

    #[test]
    fn live_explore_fixture_parses_navigation_categories_and_shelves() {
        let value: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/explore.json")).unwrap();
        let page = parse_explore(&value, "FEmusic_explore").value;
        let nav: Vec<&str> = page.navigation.iter().map(|link| link.title.as_str()).collect();
        assert_eq!(nav, vec!["New releases", "Charts", "Moods & genres"]);
        assert_eq!(page.navigation[0].browse_id, "FEmusic_new_releases");
        assert_eq!(page.navigation[1].browse_id, "FEmusic_charts");
        assert_eq!(page.navigation[1].params.as_deref(), Some("sgYPRkVtdXNpY19leHBsb3Jl"));
        assert_eq!(page.navigation[2].browse_id, "FEmusic_moods_and_genres");
        assert!(
            page.categories.iter().any(|link| link.title == "Chill"
                && link.browse_id == "FEmusic_moods_and_genres_category"
                && link.params.as_deref() == Some("ggMPOg1uX1JOQWZFeDByc2Jm")
                && link.color.is_some()),
            "mood categories: {:?}",
            page.categories.first()
        );
        assert!(page.shelves.iter().any(|shelf| shelf.title == "New albums & singles"));
        assert!(page.shelves.iter().any(|shelf| shelf.title == "Trending"));
        assert!(page.shelves.iter().any(|shelf| shelf.title == "New music videos"));
        assert!(page.shelves.iter().any(|shelf| !shelf.items.is_empty()));
    }

    #[test]
    fn live_explore_detail_fixtures_parse() {
        let new_releases: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/live/explore_new_releases.json"
        ))
        .unwrap();
        let page = parse_explore(&new_releases, "FEmusic_new_releases").value;
        assert_eq!(page.title, "New releases");
        assert!(page.shelves.iter().any(|shelf| shelf.title == "Albums & singles"));
        assert!(page.shelves.iter().any(|shelf| shelf.title == "Music videos"));
        assert!(page.shelves.iter().any(|shelf| !shelf.items.is_empty()));
        // Card subtitles repaired at the parse source.
        let card = page
            .shelves
            .iter()
            .flat_map(|shelf| &shelf.items)
            .find(|item| !item.subtitle.is_empty())
            .expect("live new-release card");
        assert!(!card.subtitle.contains("PlaylistYouTube"), "subtitle: {}", card.subtitle);

        let charts: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/explore_charts.json"))
                .unwrap();
        let page = parse_explore(&charts, "FEmusic_charts").value;
        assert_eq!(page.title, "Charts");
        assert!(page.shelves.iter().any(|shelf| shelf.title == "Video charts"));
        assert!(page.shelves.iter().any(|shelf| shelf.title == "Top artists"));
        assert!(page.shelves.iter().any(|shelf| !shelf.items.is_empty()));

        let moods: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/explore_moods.json"))
                .unwrap();
        let page = parse_explore(&moods, "FEmusic_moods_and_genres").value;
        assert!(page.categories.iter().any(|link| link.title == "Chill"));
        assert!(page.categories.iter().any(|link| link.title == "Pop"));
        assert!(page.categories.iter().any(|link| link.title == "African"));
        assert!(page.categories.iter().all(|link| link.color.is_some()));

        let chill: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/live/explore_moods_chip.json"))
                .unwrap();
        let page = parse_explore(&chill, "FEmusic_moods_and_genres_category").value;
        assert!(page.shelves.len() >= 2, "chill shelves: {}", page.shelves.len());
        assert!(page.shelves.iter().any(|shelf| shelf.title == "Unwind + explore"));
        assert!(page.shelves.iter().any(|shelf| !shelf.items.is_empty()));
    }

    #[test]
    fn unknown_explore_sections_are_skipped_without_failing() {
        let value = serde_json::json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        { "musicCarouselShelfRenderer": {
                                            "header": { "musicCarouselShelfBasicHeaderRenderer": { "title": { "runs": [{ "text": "New albums" }] } } },
                                            "contents": [ { "musicTwoRowItemRenderer": {
                                                "title": { "runs": [{ "text": "Album One" }] },
                                                "subtitle": { "runs": [{ "text": "Album" }, { "text": " • " }, { "text": "Artist" }] },
                                                "navigationEndpoint": { "browseEndpoint": {
                                                    "browseId": "MPREb_1",
                                                    "browseEndpointContextSupportedConfigs": { "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" } }
                                                } }
                                            } } ]
                                        } },
                                        { "musicCarouselShelfRenderer": { "header": { "musicCarouselShelfBasicHeaderRenderer": {} }, "contents": [ { "futureRendererView": { "bad": true } } ] } },
                                        { "unknownRenderer": { "x": 1 } }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let outcome = parse_explore(&value, "FEmusic_explore");
        assert_eq!(outcome.value.shelves.len(), 1);
        assert_eq!(outcome.value.shelves[0].items[0].title, "Album One");
        assert!(outcome.stats.skipped.values().sum::<u64>() >= 1);
    }
    #[test]
    fn youtube_music_like_statuses_map_and_missing_is_unknown() {
        let value = serde_json::json!({
            "musicResponsiveHeaderRenderer": {
                "likeButtonRenderer": { "likeStatus": "DISLIKE" }
            }
        });
        assert_eq!(parse_album(&value, "MPREb_x").value.like, LikeState::Disliked);
        let value = serde_json::json!({
            "musicResponsiveHeaderRenderer": {
                "likeButtonRenderer": { "likeStatus": "LIKE" }
            }
        });
        assert_eq!(parse_album(&value, "MPREb_x").value.like, LikeState::Liked);
        let value = serde_json::json!({
            "musicResponsiveHeaderRenderer": {
                "likeButtonRenderer": { "likeStatus": "INDIFFERENT" }
            }
        });
        assert_eq!(parse_album(&value, "MPREb_x").value.like, LikeState::Indifferent);
        let missing = serde_json::json!({ "musicResponsiveHeaderRenderer": {} });
        assert_eq!(parse_album(&missing, "MPREb_x").value.like, LikeState::Unknown);
        let unknown = serde_json::json!({
            "musicResponsiveHeaderRenderer": {
                "likeButtonRenderer": { "likeStatus": "SOMETHING_ELSE" }
            }
        });
        assert_eq!(parse_album(&unknown, "MPREb_x").value.like, LikeState::Unknown);
        let playlist = serde_json::json!({
            "musicResponsiveHeaderRenderer": {
                "likeButtonRenderer": { "likeStatus": "DISLIKE" }
            }
        });
        assert_eq!(parse_playlist(&playlist, "PL_x").value.like, LikeState::Disliked);
        let playlist_missing = serde_json::json!({ "musicResponsiveHeaderRenderer": {} });
        assert_eq!(parse_playlist(&playlist_missing, "PL_x").value.like, LikeState::Unknown);
    }

    #[test]
    fn queue_names_the_users_own_uploads() {
        let entry = |id: &str, kind: &str| {
            serde_json::json!({"playlistPanelVideoRenderer": {
                "videoId": id,
                "title": {"runs": [{"text": id}]},
                "navigationEndpoint": {"watchEndpoint": {"watchEndpointMusicSupportedConfigs":
                    {"watchEndpointMusicConfig": {"musicVideoType": kind}}}}
            }})
        };
        let value = serde_json::json!({"playlistPanelRenderer": {"contents": [
            entry("mine", "MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK"),
            entry("public", "MUSIC_VIDEO_TYPE_ATV"),
        ]}});
        assert_eq!(parse_queue(&value, None).value.own_uploads, vec!["mine".to_owned()]);
    }

    #[test]
    fn queue_reports_the_album_version_beside_a_video() {
        fn panel(id: &str, kind: &str, selected: bool) -> Value {
            serde_json::json!({"playlistPanelVideoRenderer": {
                "videoId": id,
                "selected": selected,
                "title": {"runs": [{"text": id}]},
                "longBylineText": {"runs": [{"text": "Artist"}]},
                "navigationEndpoint": {"watchEndpoint": {
                    "videoId": id,
                    "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig":
                        {"musicVideoType": kind}}
                }}
            }})
        }
        fn pair(video: &str, album: &str, selected: bool) -> Value {
            serde_json::json!({"playlistPanelVideoWrapperRenderer": {
                "primaryRenderer": panel(video, "MUSIC_VIDEO_TYPE_OMV", selected),
                "counterpart": [{"counterpartRenderer":
                    panel(album, "MUSIC_VIDEO_TYPE_ATV", false)}]
            }})
        }
        let value = serde_json::json!({"playlistPanelRenderer": {"contents": [
            pair("video-one", "album-one", true),
            pair("video-two", "album-two", false),
            panel("video-three", "MUSIC_VIDEO_TYPE_OMV", false),
        ]}});
        let page = parse_queue(&value, None).value;
        assert_eq!(page.current.map(|track| track.video_id).as_deref(), Some("video-one"));
        let pairs: Vec<(String, String)> =
            page.album_versions.into_iter().map(|(id, album)| (id, album.video_id)).collect();
        assert_eq!(
            pairs,
            [("video-one".into(), "album-one".into()), ("video-two".into(), "album-two".into())]
        );
    }
}

#[cfg(test)]
mod grid_continuation_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_later_library_grid_page_keeps_its_playlists_and_cursor() {
        let value = json!({ "continuationContents": { "gridContinuation": {
            "items": [{ "musicTwoRowItemRenderer": {
                "title": { "runs": [{ "text": "Later list" }] },
                "subtitle": { "runs": [{ "text": "Playlist" }] },
                "navigationEndpoint": { "browseEndpoint": {
                    "browseId": "VLPLlater",
                    "browseEndpointContextSupportedConfigs": {
                        "browseEndpointContextMusicConfig": {
                            "pageType": "MUSIC_PAGE_TYPE_PLAYLIST"
                        }
                    }
                } }
            } }],
            "continuations": [{ "nextContinuationData": { "continuation": "next-page" } }]
        } } });
        let page = parse_library(&value, LibrarySection::Playlists).value;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].playlist_id.as_deref(), Some("PLlater"));
        assert_eq!(page.continuation.as_ref().map(PageToken::as_str), Some("next-page"));
    }

    #[test]
    fn playlist_set_video_ids_and_editable_flags_parse_defensively() {
        let row = |video: &str,
                   item_set: Option<&str>,
                   menu_set: Option<&str>,
                   watch_set: Option<&str>| {
            let mut item_data = serde_json::json!({"videoId": video});
            if let Some(set) = item_set {
                item_data["playlistSetVideoId"] = serde_json::json!(set);
            }
            let mut menu_items = Vec::new();
            if let Some(set) = menu_set {
                menu_items.push(serde_json::json!({"menuServiceItemRenderer": {
                    "serviceEndpoint": {"playlistEditEndpoint": {"actions": [{
                        "action": "ACTION_REMOVE_VIDEO",
                        "setVideoId": set,
                        "removedVideoId": video
                    }]}}
                }}));
            }
            let mut watch = serde_json::json!({"videoId": video});
            if let Some(set) = watch_set {
                watch["playlistSetVideoId"] = serde_json::json!(set);
            }
            serde_json::json!({
                "flexColumns": [
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                        {"text": video, "navigationEndpoint": {"watchEndpoint": watch}}
                    ]}}},
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist"}]}}}
                ],
                "playlistItemData": item_data,
                "menu": {"menuRenderer": {"items": menu_items}}
            })
        };
        assert_eq!(
            row_set_video_id(
                &row("v1", Some("FROM-DATA"), Some("FROM-MENU"), Some("FROM-WATCH")),
                "v1"
            ),
            Some("FROM-DATA".to_owned())
        );
        assert_eq!(
            row_set_video_id(&row("v1", None, Some("FROM-MENU"), Some("FROM-WATCH")), "v1"),
            Some("FROM-MENU".to_owned())
        );
        assert_eq!(
            row_set_video_id(&row("v1", None, None, Some("FROM-WATCH")), "v1"),
            Some("FROM-WATCH".to_owned())
        );
        assert_eq!(row_set_video_id(&row("v1", None, None, None), "v1"), None);

        // Two copies of the same song carry their own distinct entry ids.
        let duplicate_rows = serde_json::json!([
            {"musicResponsiveListItemRenderer": row("same", Some("SET-ONE"), None, None)},
            {"musicResponsiveListItemRenderer": row("same", Some("SET-TWO"), None, None)}
        ]);
        let value = serde_json::json!({
            "contents": {"twoColumnBrowseResultsRenderer": {"secondaryContents": {"sectionListRenderer": {"contents": [
                {"musicPlaylistShelfRenderer": {"contents": duplicate_rows}}
            ]}}}}
        });
        let page = parse_playlist(&value, "PLmine");
        assert_eq!(page.value.tracks[0].set_video_id.as_deref(), Some("SET-ONE"));
        assert_eq!(page.value.tracks[1].set_video_id.as_deref(), Some("SET-TWO"));

        // An owned playlist is editable, but liked songs and mixes never are.
        let editable = serde_json::json!({
            "contents": {"twoColumnBrowseResultsRenderer": {
                "musicEditablePlaylistDetailHeaderRenderer": {"editHeader": {}},
                "secondaryContents": {"sectionListRenderer": {"contents": []}}
            }}
        });
        assert!(parse_playlist(&editable, "PLmine").value.editable);
        assert!(parse_playlist(&editable, "VLPLmine").value.editable);
        assert!(!parse_playlist(&editable, "LM").value.editable);
        assert!(!parse_playlist(&editable, "RDAMVMx").value.editable);
    }

    #[test]
    fn synthetic_recap_thumbnail_shapes_and_hosts_are_read() {
        // SYNTHETIC: animated/foreground/background renderer with image sources.
        let row = serde_json::json!({
            "musicTwoRowItemRenderer": {
                "title": {"runs": [{"text": "2026 Recap"}]},
                "subtitle": {"runs": [{"text": "Playlist"}, {"text": " • "}, {"text": "Made for Demo Listener"}]},
                "thumbnailRenderer": {
                    "musicAnimatedThumbnailRenderer": {
                        "foregroundThumbnail": {"image": {"sources": [
                            {"url": "https://yt3.googleusercontent.com/recap=w544-h544", "width": 544, "height": 544}
                        ]}},
                        "backgroundThumbnail": {"image": {"sources": [
                            {"url": "https://www.gstatic.com/youtube/img/recap_bg=s512", "width": 512, "height": 512}
                        ]}}
                    }
                },
                "navigationEndpoint": {"watchPlaylistEndpoint": {"playlistId": "VLPLrecap2026"}}
            }
        });
        let item = media_item_from_two_row(&row["musicTwoRowItemRenderer"]).expect("item");
        let artwork = item.artwork.as_ref().expect("artwork");
        assert_eq!(artwork.url_str(), Some("https://yt3.googleusercontent.com/recap=w544-h544"));
        let fallback = artwork.fallback.as_deref().expect("playlist fallback");
        assert!(fallback.recap);

        // SYNTHETIC: protocol-relative gstatic address and a still cover
        // preferred over a moving preview.
        let row = serde_json::json!({
            "title": {"runs": [{"text": "Chill Mix"}]},
            "subtitle": {"runs": [{"text": "Playlist"}]},
            "thumbnailRenderer": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "//www.gstatic.com/youtube/img/cover.jpg", "width": 544, "height": 544}
            ]}}},
            "movingThumbnailRenderer": {"movingThumbnailDetails": {"thumbnails": [
                {"url": "https://i.ytimg.com/an_webp/abc/mqdefault_6s.webp", "width": 544, "height": 544}
            ]}},
            "navigationEndpoint": {"watchPlaylistEndpoint": {"playlistId": "VLPLchill"}}
        });
        let item = media_item_from_two_row(&row).expect("item");
        let artwork = item.artwork.as_ref().expect("artwork");
        assert_eq!(artwork.url_str(), Some("https://www.gstatic.com/youtube/img/cover.jpg"));
        let fallback = artwork.fallback.as_deref().expect("playlist fallback");
        assert!(!fallback.recap);
        assert_eq!(fallback.title, "Chill Mix");
    }

    #[test]
    fn playlists_without_a_cover_get_a_stable_fallback() {
        // SYNTHETIC: no thumbnail anywhere in a recap card.
        let row = serde_json::json!({
            "musicTwoRowItemRenderer": {
                "title": {"runs": [{"text": "June-August Recap '26"}]},
                "subtitle": {"runs": [{"text": "Playlist"}, {"text": " • "}, {"text": "Made for Demo Listener"}]},
                "navigationEndpoint": {"watchPlaylistEndpoint": {"playlistId": "VLPLrecap_jun"}}
            }
        });
        let item = media_item_from_two_row(&row["musicTwoRowItemRenderer"]).expect("item");
        assert_eq!(item.kind, ItemKind::Playlist);
        let artwork = item.artwork.as_ref().expect("fallback artwork");
        assert!(artwork.url_str().is_none());
        let fallback = artwork.fallback.as_deref().expect("cover fallback");
        assert!(fallback.recap);
        assert_eq!(fallback.title, "June-August Recap '26");
        assert_eq!(fallback.seed, CoverFallback::new("PLrecap_jun", "June-August Recap '26").seed);
        assert!(artwork.generated_seed().is_some());

        // SYNTHETIC: playlist page without a cover gets a fallback too.
        let page = serde_json::json!({
            "header": {"musicResponsiveHeaderRenderer": {
                "title": {"runs": [{"text": "September-November Recap"}]},
                "subtitle": {"runs": [{"text": "Playlist"}]}
            }},
            "contents": {"twoColumnBrowseResultsRenderer": {"secondaryContents": {"sectionListRenderer": {"contents": []}}}}
        });
        let parsed = parse_playlist(&page, "VLPLrecap_sep").value;
        let fallback = parsed
            .artwork
            .as_ref()
            .and_then(|artwork| artwork.fallback.as_deref())
            .expect("page fallback");
        assert!(fallback.recap);
        assert_eq!(fallback.title, "September-November Recap");
    }
}
