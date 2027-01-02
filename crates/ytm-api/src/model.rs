//! UI-neutral page models for every browsable surface.
//!
//! Page models are plain owned data (no lifetimes, no client handles). The UI can
//! cache a `HomePage` to disk and repaint it on the first frame before any network
//! answer arrives. Artwork is a URL for the real client or a generated seed for the
//! offline demo; the UI draws generated artwork itself so the demo needs no decoder
//! or network.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Where an image comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ArtworkSource {
    /// A remote image URL (the real client only emits YouTube image hosts here), or a
    /// `data:` URL after [`crate::offline::OfflineThumbnails`] inlined a cached thumbnail.
    Url {
        /// Absolute image URL.
        url: String,
    },
    /// A deterministic procedural artwork; the UI derives colours and shapes from
    /// `seed` and never performs I/O.
    Generated {
        /// Stable seed derived from the item id/title.
        seed: u64,
    },
}

/// Fallback cover data for a playlist or recap without a usable picture.
///
/// The UI draws it once into a cached texture: recaps get a red
/// gradient with the year or season from the title; other playlists get a
/// simpler gradient with their initials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverFallback {
    /// Stable seed derived from the playlist id (or title when id is empty).
    pub seed: u64,
    /// Playlist title as given by YouTube Music (never translated).
    pub title: String,
    /// Whether the title/id identifies a Recap playlist.
    #[serde(default)]
    pub recap: bool,
}

impl CoverFallback {
    /// Builds a fallback for a playlist with `id` and `title`.
    pub fn new(id: &str, title: &str) -> Self {
        let seed = cover_seed(if id.is_empty() { title } else { id });
        Self { seed, title: title.to_owned(), recap: is_recap_title(id, title) }
    }

    /// Builds a fallback from an existing stable seed and title.
    pub fn from_seed(seed: u64, title: impl Into<String>) -> Self {
        let title = title.into();
        let recap = is_recap_title("", &title);
        Self { seed, title, recap }
    }
}

fn cover_seed(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn is_recap_title(id: &str, title: &str) -> bool {
    if id.to_ascii_lowercase().contains("recap") {
        return true;
    }
    let lower = title.to_lowercase();
    const RECAP_WORDS: &[&str] = &[
        "recap",
        "rückblick",
        "rueckblick",
        "jahresrückblick",
        "zusammenfassung",
        "resumen",
        "resúmen",
        "résumé",
        "riepilogo",
        "retrospectiva",
        "recapitulación",
        "recapitulacion",
        "итоги",
        "пересказ",
        "обзор",
        "podsumowanie",
        "samenvatting",
        "opsummering",
        "oppsummering",
        "sammanfattning",
        "årsrecap",
        "kooste",
        "összefoglaló",
        "összefoglalo",
        "ملخص",
        "リキャップ",
        "ふりかえり",
        "年度总结",
        "年度回顧",
        "回顾",
        "회고",
    ];
    if RECAP_WORDS.iter().any(|word| lower.contains(word)) {
        return true;
    }
    // A bare year or year + season/month is a recap even when the localized
    // title has no recognizable "recap" word.
    let has_year = title_has_year(title);
    let has_period = lower.split(|c: char| !c.is_alphanumeric()).any(|token| {
        matches!(
            token,
            "january"
                | "february"
                | "march"
                | "april"
                | "may"
                | "june"
                | "july"
                | "august"
                | "september"
                | "october"
                | "november"
                | "december"
                | "winter"
                | "spring"
                | "summer"
                | "fall"
                | "autumn"
        )
    });
    has_year && (has_period || lower.split_whitespace().count() == 1)
}

fn title_has_year(title: &str) -> bool {
    let chars: Vec<char> = title.chars().collect();
    chars.windows(4).any(|window| {
        window.iter().all(char::is_ascii_digit)
            && window
                .iter()
                .collect::<String>()
                .parse::<u32>()
                .is_ok_and(|year| (1900..=2100).contains(&year))
    })
}

/// An artwork reference and its intended pixel size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artwork {
    /// Remote URL or generated seed.
    pub source: ArtworkSource,
    /// Intended pixel width.
    pub width: u32,
    /// Intended pixel height.
    pub height: u32,
    /// Fallback cover used when there is no picture or it cannot be decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Box<CoverFallback>>,
}

impl Artwork {
    /// Builds a remote URL artwork reference.
    pub fn url(url: impl Into<String>, width: u32, height: u32) -> Self {
        Self { source: ArtworkSource::Url { url: url.into() }, width, height, fallback: None }
    }

    /// Builds a deterministic generated artwork reference.
    pub fn generated(seed: u64, size: u32) -> Self {
        Self {
            source: ArtworkSource::Generated { seed },
            width: size,
            height: size,
            fallback: None,
        }
    }

    /// Builds a fallback cover artwork for a playlist without a picture.
    pub fn fallback(cover: CoverFallback) -> Self {
        Self {
            source: ArtworkSource::Generated { seed: cover.seed },
            width: 512,
            height: 512,
            fallback: Some(Box::new(cover)),
        }
    }

    /// Attaches a fallback cover to an existing artwork.
    pub fn with_fallback(mut self, cover: CoverFallback) -> Self {
        self.fallback = Some(Box::new(cover));
        self
    }

    /// The remote URL, when this is a URL artwork.
    pub fn url_str(&self) -> Option<&str> {
        match &self.source {
            ArtworkSource::Url { url } => Some(url),
            ArtworkSource::Generated { .. } => None,
        }
    }

    /// The generated seed, when this is generated artwork.
    pub fn generated_seed(&self) -> Option<u64> {
        match &self.source {
            ArtworkSource::Generated { seed } => Some(*seed),
            ArtworkSource::Url { .. } => None,
        }
    }
}

/// An opaque pagination cursor returned by a page.
///
/// Pass it back to the same read method to append the next page. Tokens are only
/// meaningful to the implementation that produced them; a token from another query
/// or another implementation yields [`crate::ApiError::InvalidArgument`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PageToken(String);

impl PageToken {
    /// Wraps a raw cursor. The real client treats this as opaque server data.
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// The raw cursor text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PageToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a card or row represents. It decides which screen a click opens and whether
/// it can be played directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ItemKind {
    /// A song / audio track.
    Song,
    /// A music video.
    Video,
    /// An album.
    Album,
    /// An artist / channel.
    Artist,
    /// A playlist.
    Playlist,
    /// A generated mix or radio.
    Mix,
    /// A podcast show.
    Podcast,
    /// A podcast episode.
    Episode,
    /// A user-uploaded track.
    Upload,
    /// A category / mood card that only navigates.
    Category,
}

impl ItemKind {
    /// Whether an item of this kind can be played as a single track.
    pub fn is_playable(self) -> bool {
        matches!(self, Self::Song | Self::Video | Self::Upload | Self::Episode)
    }
}

/// A localized play/view count label from a YouTube Music response.
///
/// `text` is the short label as YouTube Music sent it, kept verbatim for display
/// (localized and abbreviated, e.g. `"26M plays"`, `"1,234 views"`). `value` is
/// an approximate numeric value, filled only when the abbreviation is
/// unambiguous; an unparseable label is still kept with `value: None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayCount {
    /// Original short label for display.
    pub text: String,
    /// Parsed approximate count, when safe.
    #[serde(default)]
    pub value: Option<u64>,
}

impl PlayCount {
    /// Builds a count label from its display text and optional parsed value.
    pub fn new(text: impl Into<String>, value: Option<u64>) -> Self {
        Self { text: text.into(), value }
    }
}

/// A card or row on a shelf, search result or library page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaItem {
    /// Canonical YouTube id: video id for tracks, browse/playlist id otherwise.
    pub id: String,
    /// Display title.
    pub title: String,
    /// Secondary line: artists, album, track count, "Playlist", …
    pub subtitle: String,
    /// What the item is.
    pub kind: ItemKind,
    /// Cover artwork, when known.
    pub artwork: Option<Artwork>,
    /// Track length in seconds, when the item is playable.
    pub duration_secs: Option<u32>,
    /// Video id to play, when known.
    pub video_id: Option<String>,
    /// Browse id for the detail page, when known.
    pub browse_id: Option<String>,
    /// Playlist id for the detail page, when known.
    pub playlist_id: Option<String>,
    /// Whether the item carries an explicit badge.
    pub explicit: bool,
    /// Play/view count label, when the response carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<PlayCount>,
}

impl MediaItem {
    /// The video id to play, falling back to `id` for playable kinds.
    pub fn playable_video_id(&self) -> Option<&str> {
        if let Some(video_id) = self.video_id.as_deref() {
            return Some(video_id);
        }
        if self.kind.is_playable() { Some(self.id.as_str()) } else { None }
    }
}

/// A reference to an artist, used inline on tracks and albums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistRef {
    /// Channel / browse id, when known.
    pub id: Option<String>,
    /// Display name.
    pub name: String,
}

/// A reference to an album, used inline on tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumRef {
    /// Browse or playlist id, when known.
    pub id: Option<String>,
    /// Album title.
    pub title: String,
}

/// The signed-in user's rating of a track, album or playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LikeState {
    /// The response did not include a rating for this item.
    Unknown,
    /// Neither liked nor disliked.
    #[default]
    Indifferent,
    /// Liked.
    Liked,
    /// Disliked.
    Disliked,
}

/// One track in an album, playlist, library, history or queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    /// Video id used to play the track.
    pub video_id: String,
    /// Track title.
    pub title: String,
    /// Performing artists.
    pub artists: Vec<ArtistRef>,
    /// Album the track belongs to, when known.
    pub album: Option<AlbumRef>,
    /// Track length in seconds (`0` or `None` for live streams).
    pub duration_secs: Option<u32>,
    /// Cover artwork, when known.
    pub artwork: Option<Artwork>,
    /// Whether the track carries an explicit badge.
    pub explicit: bool,
    /// Whether the track is a music video (rather than audio-only).
    pub is_video: bool,
    /// The user's like state for the track.
    pub like: LikeState,
    /// Whether the track is saved to the user's library.
    pub in_library: bool,
    /// Per-entry id of this row inside a playlist (`playlistSetVideoId`), needed
    /// to remove or move exactly this entry, including duplicate songs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_video_id: Option<String>,
    /// Play/view count label, when the response carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<PlayCount>,
}

impl Track {
    /// Joins the artist names for a subtitle line.
    pub fn artist_names(&self) -> String {
        self.artists.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>().join(", ")
    }
}

pub use ytm_core::music_video_type;

/// A titled horizontal strip of cards or rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shelf {
    /// Shelf heading.
    pub title: String,
    /// Optional subheading.
    pub subtitle: Option<String>,
    /// Items in display order.
    pub items: Vec<MediaItem>,
    /// Cursor for more items in this shelf, when the API returns them separately.
    pub continuation: Option<PageToken>,
}

/// The home screen: a list of shelves plus an optional continuation for more shelves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomePage {
    /// Shelves in display order.
    pub shelves: Vec<Shelf>,
    /// Cursor for the next batch of shelves.
    pub continuation: Option<PageToken>,
}

/// A link or category button on an Explore page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExploreLink {
    /// Visible label.
    pub title: String,
    /// Public YouTube Music browse id (`FEmusic_*`).
    pub browse_id: String,
    /// Optional browse params token for category/FE pages.
    pub params: Option<String>,
    /// Optional left stripe colour (`0xAARRGGBB`) used by mood/genre buttons.
    pub color: Option<u32>,
}

/// The Explore landing page or one of its detail pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplorePage {
    /// Page heading, when the response carries one.
    pub title: String,
    /// Top-level navigation links (New releases, Charts, Moods & genres).
    pub navigation: Vec<ExploreLink>,
    /// Mood/genre category buttons (on Explore and Moods & genres pages).
    pub categories: Vec<ExploreLink>,
    /// Media shelves (new releases, charts, mood playlists, ...).
    pub shelves: Vec<Shelf>,
    /// Cursor for more sections, when the response carries one.
    pub continuation: Option<PageToken>,
}

/// Which result kinds a search asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SearchFilter {
    /// Everything.
    #[default]
    All,
    /// Audio tracks.
    Songs,
    /// Music videos.
    Videos,
    /// Albums.
    Albums,
    /// Artists / channels.
    Artists,
    /// Playlists.
    Playlists,
    /// Community playlists (YouTube Music's community-playlists search filter).
    CommunityPlaylists,
    /// Podcast shows.
    Podcasts,
    /// Podcast episodes.
    Episodes,
}

/// A search results page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchPage {
    /// The query that produced this page.
    pub query: String,
    /// The active filter.
    pub filter: SearchFilter,
    /// Result shelves (songs, albums, artists, …).
    pub shelves: Vec<Shelf>,
    /// Cursor for the next page of results.
    pub continuation: Option<PageToken>,
}

/// An artist / channel page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistPage {
    /// Channel / browse id.
    pub id: String,
    /// Artist display name.
    pub name: String,
    /// Biography or description, when present.
    pub description: Option<String>,
    /// Avatar / banner artwork.
    pub artwork: Option<Artwork>,
    /// Formatted subscriber line, when present.
    pub subscribers: Option<String>,
    /// Most-played tracks.
    pub top_tracks: Vec<Track>,
    /// Albums by the artist.
    pub albums: Vec<MediaItem>,
    /// Singles and EPs.
    pub singles: Vec<MediaItem>,
    /// Related artists.
    pub related: Vec<MediaItem>,
    /// Cursor for more top tracks, when available.
    pub continuation: Option<PageToken>,
}

/// An album page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumPage {
    /// Album browse / playlist id.
    pub id: String,
    /// Album title.
    pub title: String,
    /// Album artists.
    pub artists: Vec<ArtistRef>,
    /// Release year, when known.
    pub year: Option<u32>,
    /// Description / liner notes, when present.
    pub description: Option<String>,
    /// Cover artwork.
    pub artwork: Option<Artwork>,
    /// Total number of tracks on the album.
    pub track_count: u32,
    /// Total duration in seconds, when known.
    pub duration_secs: u32,
    /// Like state of the album.
    pub like: LikeState,
    /// Whether the album is saved to the library.
    pub in_library: bool,
    /// Tracks in album order.
    pub tracks: Vec<Track>,
    /// Cursor for more tracks, when available.
    pub continuation: Option<PageToken>,
    /// Album-level play/view count supplied by YouTube, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<PlayCount>,
}

impl AlbumPage {
    /// Count label for the album header.
    ///
    /// Uses YouTube's album-level count when supplied. Otherwise, when every
    /// track on the album is present and has a safely parsed count, shows the
    /// rounded sum as `"about 45M plays"`. Any missing part yields `None`.
    pub fn play_count_label(&self) -> Option<String> {
        if let Some(count) = &self.play_count {
            let trimmed = count.text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        if self.tracks.is_empty() || (self.tracks.len() as u32) < self.track_count {
            return None;
        }
        let mut total = 0u64;
        for track in &self.tracks {
            let value = track.play_count.as_ref()?.value?;
            total = total.checked_add(value)?;
        }
        Some(format!("about {} plays", compact_approx(total)))
    }
}

/// Formats an approximate count with a short magnitude suffix.
fn compact_approx(value: u64) -> String {
    let format_scaled = |scaled: f64| {
        let rounded = if scaled >= 10.0 { scaled.round() } else { (scaled * 10.0).round() / 10.0 };
        if rounded.fract() == 0.0 { format!("{}", rounded as u64) } else { format!("{rounded:.1}") }
    };
    let billions = value as f64 / 1_000_000_000.0;
    if billions >= 0.9995 {
        return format!("{}B", format_scaled(billions));
    }
    let millions = value as f64 / 1_000_000.0;
    if millions >= 0.9995 {
        return format!("{}M", format_scaled(millions));
    }
    let thousands = value as f64 / 1_000.0;
    if thousands >= 0.9995 {
        return format!("{}K", format_scaled(thousands));
    }
    value.to_string()
}

/// A playlist page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistPage {
    /// Playlist id.
    pub id: String,
    /// Playlist title.
    pub title: String,
    /// Description, when present.
    pub description: Option<String>,
    /// Owner / author display name, when present.
    pub author: Option<String>,
    /// Cover artwork.
    pub artwork: Option<Artwork>,
    /// Total number of tracks in the playlist.
    pub track_count: u32,
    /// Total duration in seconds, when known.
    pub duration_secs: u32,
    /// Like state of the playlist.
    pub like: LikeState,
    /// Whether the playlist is saved to the library.
    pub in_library: bool,
    /// Whether the signed-in user may edit this playlist.
    pub editable: bool,
    /// Tracks in playlist order (one page when paginated).
    pub tracks: Vec<Track>,
    /// Cursor for the next page of tracks.
    pub continuation: Option<PageToken>,
    /// Set when this is a podcast show (or a list of episodes).
    #[serde(default)]
    pub podcast: Option<Box<PodcastDetails>>,
    /// Playlist view count supplied by YouTube, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<PlayCount>,
    /// Songs from the playlist page's separate "Recommended songs" shelf.
    ///
    /// They are not playlist entries (they have no `set_video_id` and cannot be
    /// removed or reordered), so they are kept apart from [`Self::tracks`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommendations: Vec<Track>,
}

/// What a podcast page has beyond a playlist. The episodes are also the page's
/// [`PlaylistPage::tracks`], so playing and queueing work as for songs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodcastDetails {
    /// The show's list id (`PL…`), used to play and save it. Empty when unknown.
    pub playlist_id: String,
    /// Extra text for the episodes, matched by video id.
    pub episodes: Vec<EpisodeInfo>,
    /// Rows that could not be read and were left out.
    pub skipped: u32,
}

/// The episode details a track has no place for. Texts are as sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeInfo {
    /// Video id of the episode.
    pub video_id: String,
    /// Publication date ("Mar 5, 2024", "2d ago").
    pub date: Option<String>,
    /// Length or time left ("1 hr 25 min", "12 min left").
    pub length: Option<String>,
    /// Start of the episode description.
    pub description: Option<String>,
    /// How much was already played, 0 to 100.
    pub progress_percent: Option<u8>,
}

/// Which library tab is being shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LibrarySection {
    /// Liked / saved songs.
    #[default]
    Songs,
    /// Saved albums.
    Albums,
    /// Subscribed artists.
    Artists,
    /// Saved playlists.
    Playlists,
    /// User uploads.
    Uploads,
    /// Saved podcast shows.
    Podcasts,
}

/// A library page. Track-based sections fill [`LibraryPage::tracks`]; the rest fill
/// [`LibraryPage::items`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryPage {
    /// Active tab.
    pub section: LibrarySection,
    /// Album/artist/playlist/podcast cards for non-track sections.
    pub items: Vec<MediaItem>,
    /// Track rows for [`LibrarySection::Songs`] and [`LibrarySection::Uploads`].
    pub tracks: Vec<Track>,
    /// Cursor for the next page.
    pub continuation: Option<PageToken>,
}

/// One dated group on the history page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryGroup {
    /// Group heading ("Today", "Yesterday", …).
    pub title: String,
    /// Tracks listened to in this group, most recent first.
    pub tracks: Vec<Track>,
}

/// The listening history page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    /// Dated groups in display order.
    pub groups: Vec<HistoryGroup>,
    /// Cursor for the next page of groups.
    pub continuation: Option<PageToken>,
}

/// One entry in the queue / up-next list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    /// Track information.
    pub track: Track,
    /// Whether this entry is the one currently playing / selected.
    pub selected: bool,
    /// Where the entry came from ("Album", "Playlist", "Radio", …), when known.
    pub source: Option<String>,
}

/// [`QueueEntry::source`] of a song that autoplay added. Not shown as text:
/// the queue page lists these below its "Recommended for you" divider.
pub const AUTOPLAY_SOURCE: &str = "autoplay";

/// The queue / up-next view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuePage {
    /// The currently selected track, when there is one.
    pub current: Option<Track>,
    /// Upcoming entries in order.
    pub up_next: Vec<QueueEntry>,
    /// Cursor for the next page of up-next entries.
    pub continuation: Option<PageToken>,
    /// Entries that are videos for which an album version is offered: the
    /// entry's video id and that version.
    #[serde(default)]
    pub album_versions: Vec<(String, Track)>,
    /// Ids in this page that are the signed-in user's own uploads.
    #[serde(default)]
    pub own_uploads: Vec<String>,
    /// Ids in this page that the reply names as podcast episodes.
    #[serde(default)]
    pub episodes: Vec<String>,
    /// Recommended songs shown after the queue under an "Up next" separator.
    ///
    /// These are suggestions, not queue entries: they are not counted, moved,
    /// removed or played as part of [`Self::up_next`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommendations: Vec<Track>,
}

/// The link from a track to its lyrics page, when it has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsLink {
    /// Video id the lyrics belong to.
    pub video_id: String,
    /// Browse id of the lyrics page (`MPLY…` on the live API).
    pub browse_id: String,
    /// Optional display title.
    pub title: Option<String>,
}

/// The signed-in listener's profile. Contains no secret material.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountProfile {
    /// Display name.
    pub name: String,
    /// Channel handle, e.g. `@name`, when present.
    pub handle: Option<String>,
    /// Channel id, when known.
    pub channel_id: Option<String>,
    /// Opaque per-identity id the service puts on signed-in responses
    /// (`datasyncId`). Unique for personal accounts and brand channels, so it
    /// identifies an account that has neither a channel id nor a handle.
    #[serde(default)]
    pub datasync_id: Option<String>,
    /// Avatar artwork.
    pub avatar: Option<Artwork>,
    /// Whether YouTube Music reports a Premium membership.
    pub is_premium: bool,
    /// The answers so far did not say either way: `is_premium` is then not a
    /// "no".
    #[serde(default)]
    pub membership_unknown: bool,
}

impl std::fmt::Debug for AccountProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountProfile")
            .field("name", &self.name)
            .field("handle", &self.handle)
            .field("has_channel_id", &self.channel_id.is_some())
            .field("has_datasync_id", &self.datasync_id.is_some())
            .field("avatar", &self.avatar)
            .field("is_premium", &self.is_premium)
            .finish()
    }
}

/// The account state the UI draws in the title bar and settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "profile", rename_all = "camelCase")]
pub enum AccountState {
    /// No session.
    SignedOut,
    /// A live session with its profile.
    SignedIn(AccountProfile),
    /// A session existed but YouTube rejected it; the UI should prompt to sign in.
    Expired,
}

impl AccountProfile {
    /// The name of an answer that said "logged in" but whose menu could not be
    /// read.
    pub const MENU_UNREAD: &'static str = "Your account";

    /// Such an answer: membership unknown, identified only if it said so.
    pub fn menu_unread(datasync_id: Option<String>) -> Self {
        Self {
            name: Self::MENU_UNREAD.to_owned(),
            handle: None,
            channel_id: None,
            datasync_id,
            avatar: None,
            is_premium: false,
            membership_unknown: true,
        }
    }
}

impl AccountState {
    /// `true` only for a live signed-in session.
    pub fn is_signed_in(&self) -> bool {
        matches!(self, Self::SignedIn(_))
    }

    /// The profile when signed in.
    pub fn profile(&self) -> Option<&AccountProfile> {
        match self {
            Self::SignedIn(profile) => Some(profile),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::VideoType;

    #[test]
    fn page_models_round_trip_through_json() {
        let track = Track {
            video_id: "v1".into(),
            title: "Track".into(),
            artists: vec![ArtistRef { id: Some("a1".into()), name: "Artist".into() }],
            album: Some(AlbumRef { id: Some("al1".into()), title: "Album".into() }),
            duration_secs: Some(200),
            artwork: Some(Artwork::generated(42, 256)),
            explicit: false,
            is_video: true,
            like: LikeState::Liked,
            in_library: true,
            set_video_id: Some("set-1".into()),
            play_count: Some(PlayCount::new("2.6B plays", Some(2_600_000_000))),
        };
        assert_eq!(track.artist_names(), "Artist");
        let home = HomePage {
            shelves: vec![Shelf {
                title: "Shelf".into(),
                subtitle: None,
                items: vec![MediaItem {
                    id: "v1".into(),
                    title: "Track".into(),
                    subtitle: "Artist".into(),
                    kind: ItemKind::Song,
                    artwork: Some(Artwork::url("https://i.ytimg.com/x.jpg", 120, 120)),
                    duration_secs: Some(200),
                    video_id: Some("v1".into()),
                    browse_id: None,
                    playlist_id: None,
                    explicit: false,
                    play_count: None,
                }],
                continuation: Some(PageToken::new("shelf:1")),
            }],
            continuation: Some(PageToken::new("home:4")),
        };
        let json = serde_json::to_string(&home).unwrap();
        let back: HomePage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, home);
        assert_eq!(home.shelves[0].items[0].playable_video_id(), Some("v1"));
        assert_eq!(home.shelves[0].items[0].artwork.as_ref().unwrap().url_str().unwrap().len(), 25);
        assert_eq!(track.artwork.as_ref().unwrap().generated_seed(), Some(42));
        assert_eq!(PageToken::new("x").to_string(), "x");
    }

    fn track_with_count(value: Option<u64>) -> Track {
        Track {
            video_id: "v".into(),
            title: "Track".into(),
            artists: Vec::new(),
            album: None,
            duration_secs: Some(180),
            artwork: None,
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            play_count: value.map(|v| PlayCount::new(format!("{v} plays"), Some(v))),
            set_video_id: None,
        }
    }

    fn album_with(tracks: Vec<Track>, track_count: u32, header: Option<PlayCount>) -> AlbumPage {
        AlbumPage {
            id: "MPREb_1".into(),
            title: "Album".into(),
            artists: Vec::new(),
            year: Some(2026),
            description: None,
            artwork: None,
            track_count,
            duration_secs: 0,
            like: LikeState::Unknown,
            in_library: false,
            tracks,
            continuation: None,
            play_count: header,
        }
    }

    #[test]
    fn album_count_prefers_header_then_rounds_the_sum_of_all_tracks() {
        let header = PlayCount::new("12M plays", Some(12_000_000));
        let album = album_with(
            vec![track_with_count(Some(1_000)), track_with_count(Some(2_000))],
            2,
            Some(header),
        );
        assert_eq!(album.play_count_label().as_deref(), Some("12M plays"));

        let album = album_with(
            vec![track_with_count(Some(20_000_000)), track_with_count(Some(25_000_000))],
            2,
            None,
        );
        assert_eq!(album.play_count_label().as_deref(), Some("about 45M plays"));

        let album = album_with(
            vec![track_with_count(Some(2_600_000_000)), track_with_count(Some(165_700_000))],
            2,
            None,
        );
        assert_eq!(album.play_count_label().as_deref(), Some("about 2.8B plays"));

        let missing_value =
            Track { play_count: Some(PlayCount::new("1,2 Foo", None)), ..track_with_count(None) };
        let album = album_with(vec![track_with_count(Some(10_000_000)), missing_value], 2, None);
        assert_eq!(album.play_count_label(), None, "an unparseable part must hide the sum");

        let album =
            album_with(vec![track_with_count(Some(10_000_000)), track_with_count(None)], 2, None);
        assert_eq!(album.play_count_label(), None, "a missing part must hide the sum");

        let partial = album_with(vec![track_with_count(Some(10_000_000))], 2, None);
        assert_eq!(partial.play_count_label(), None, "partial albums must not sum");
    }

    #[test]
    fn old_page_json_without_play_count_fields_still_loads() {
        let old_album = serde_json::json!({
            "id": "MPREb_1",
            "title": "Album",
            "artists": [],
            "year": 2020,
            "description": null,
            "artwork": null,
            "track_count": 1,
            "duration_secs": 200,
            "like": "unknown",
            "in_library": false,
            "tracks": [{
                "video_id": "v1",
                "title": "Old Track",
                "artists": [],
                "album": null,
                "duration_secs": 200,
                "artwork": null,
                "explicit": false,
                "is_video": false,
                "like": "unknown",
                "in_library": false
            }],
            "continuation": null
        });
        let album: AlbumPage = serde_json::from_value(old_album).expect("old album loads");
        assert!(album.play_count.is_none());
        assert!(album.tracks[0].play_count.is_none());

        let old_playlist = serde_json::json!({
            "id": "PL1",
            "title": "Playlist",
            "description": null,
            "author": null,
            "artwork": null,
            "track_count": 0,
            "duration_secs": 0,
            "like": "unknown",
            "in_library": false,
            "editable": false,
            "tracks": [],
            "continuation": null
        });
        let playlist: PlaylistPage =
            serde_json::from_value(old_playlist).expect("old playlist loads");
        assert!(playlist.play_count.is_none());
    }

    #[test]
    fn cover_fallback_is_stable_and_recognizes_recaps() {
        let a = CoverFallback::new("PLrecap_2026", "2026 Recap");
        let b = CoverFallback::new("PLrecap_2026", "2026 Recap");
        let c = CoverFallback::new("PLrecap_jun", "June-August Recap '26");
        assert_eq!(a, b);
        assert_ne!(a.seed, c.seed);
        assert!(a.recap && c.recap);
        assert!(!CoverFallback::new("PLmix", "Mellow Pop Classics").recap);
        assert!(CoverFallback::new("PLx", "Rückblick 2026").recap);
        assert!(CoverFallback::new("PLx", "2026").recap);

        let art = Artwork::fallback(a.clone());
        assert!(art.url_str().is_none());
        assert!(art.generated_seed().is_some());
        assert_eq!(art.fallback.as_deref(), Some(&a));
    }

    #[test]
    fn old_artwork_json_without_fallback_still_loads() {
        let old = serde_json::json!({"kind": "url", "url": "https://i.ytimg.com/a.jpg"});
        let source: ArtworkSource = serde_json::from_value(old).expect("old source loads");
        let artwork: Artwork = serde_json::from_value(
            serde_json::json!({"source": source, "width": 120, "height": 120}),
        )
        .expect("old artwork loads");
        assert!(artwork.fallback.is_none());
        assert_eq!(artwork.url_str(), Some("https://i.ytimg.com/a.jpg"));
    }

    #[test]
    fn account_state_helpers_and_serialisation() {
        let profile = AccountProfile {
            name: "Listener".into(),
            handle: None,
            channel_id: None,
            datasync_id: None,
            avatar: None,
            is_premium: false,
            membership_unknown: false,
        };
        let signed_in = AccountState::SignedIn(profile.clone());
        assert!(signed_in.is_signed_in());
        assert_eq!(signed_in.profile(), Some(&profile));
        assert!(!AccountState::SignedOut.is_signed_in());
        assert!(AccountState::Expired.profile().is_none());

        let json = serde_json::to_string(&signed_in).unwrap();
        assert!(json.contains("\"state\":\"signedIn\""));
        assert_eq!(serde_json::from_str::<AccountState>(&json).unwrap(), signed_in);
    }

    #[test]
    fn account_profile_debug_redacts_the_channel_id() {
        let profile = AccountProfile {
            name: "Listener".into(),
            handle: Some("@listener".into()),
            channel_id: Some("UC_SYNTHETIC_CHANNEL".into()),
            datasync_id: None,
            avatar: None,
            is_premium: false,
            membership_unknown: false,
        };
        let debug = format!("{profile:?}");
        assert!(!debug.contains("UC_SYNTHETIC_CHANNEL"), "{debug}");
        assert!(debug.contains("has_channel_id: true"), "{debug}");
    }

    #[test]
    fn item_kind_playability() {
        assert!(ItemKind::Song.is_playable());
        assert!(ItemKind::Video.is_playable());
        assert!(ItemKind::Upload.is_playable());
        assert!(!ItemKind::Album.is_playable());
        assert!(!ItemKind::Playlist.is_playable());
        assert!(!ItemKind::Mix.is_playable());
    }

    #[test]
    fn music_video_type_maps_ugc_and_privately_owned_tracks() {
        assert_eq!(music_video_type("MUSIC_VIDEO_TYPE_ATV"), VideoType::MusicAudio);
        assert_eq!(music_video_type("ATV"), VideoType::MusicAudio);
        assert_eq!(music_video_type("MUSIC_VIDEO_TYPE_OMV"), VideoType::MusicVideo);
        assert_eq!(music_video_type("OMV"), VideoType::MusicVideo);
        assert_eq!(music_video_type("MUSIC_VIDEO_TYPE_UGC"), VideoType::MusicVideo);
        assert_eq!(music_video_type("ugc"), VideoType::MusicVideo);
        assert_eq!(
            music_video_type("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK"),
            VideoType::MusicUploaded
        );
        assert_eq!(music_video_type("privately_owned_track"), VideoType::MusicUploaded);
        assert_eq!(music_video_type("MUSIC_VIDEO_TYPE_PODCAST_EPISODE"), VideoType::PodcastEpisode);
        assert_eq!(music_video_type("something-else"), VideoType::Unknown);
    }
}
