//! Offline thumbnail remap helpers (F177).
//!
//! YouTube Music caches thumbnails in the page's Cache API (`yt-player-local-img:<id>`)
//! and the original hook rewrote the current track's thumbnail URLs to `data:` URLs
//! with `caches.match()` + `FileReader.readAsDataURL` when the page reported it was
//! offline. The page-side cache lookup belonged to the earlier player host; this crate owns the
//! model half: turning cached image bytes into a `data:` URL and rewriting the artwork
//! references in [`Track`], [`MediaItem`] and the page models before the UI paints them.
//!
//! [`OfflineThumbnails`] is a small bounded in-memory map from thumbnail URL to its
//! already-encoded `data:` URL. It never performs I/O and never fetches anything, so a
//! caller without network can safely remap pages loaded from the home cache.

use std::collections::HashMap;

use crate::model::{
    AlbumPage, ArtistPage, Artwork, ArtworkSource, HistoryPage, HomePage, LibraryPage, MediaItem,
    PlaylistPage, QueuePage, SearchPage, Shelf, Track,
};

fn changed(flag: bool) -> usize {
    flag as usize
}

/// Default maximum number of cached thumbnails.
pub const DEFAULT_MAX_ENTRIES: usize = 256;
/// Default maximum total size of the encoded `data:` URLs (8 MiB).
pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Base64-encodes bytes with the standard alphabet and `=` padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(ALPHABET[(a >> 2) as usize] as char);
        out.push(ALPHABET[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(c & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Builds a `data:` URL from an image MIME type and the cached bytes.
///
/// A missing or non-`image/` type falls back to `application/octet-stream` so an
/// untrusted header can never inject arbitrary characters into the URL.
pub fn artwork_data_url(content_type: &str, bytes: &[u8]) -> String {
    let lowered = content_type.trim().to_ascii_lowercase();
    let mime = if lowered.starts_with("image/")
        && lowered
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'+' | b'-' | b'.'))
    {
        lowered
    } else {
        "application/octet-stream".to_owned()
    };
    format!("data:{mime};base64,{}", base64_encode(bytes))
}

/// A bounded URL → `data:` URL map for offline thumbnail remapping.
#[derive(Debug, Clone)]
pub struct OfflineThumbnails {
    entries: HashMap<String, String>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for OfflineThumbnails {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ENTRIES, DEFAULT_MAX_BYTES)
    }
}

impl OfflineThumbnails {
    /// Creates an empty cache with the given limits.
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self { entries: HashMap::new(), total_bytes: 0, max_entries, max_bytes }
    }

    /// How many thumbnails are cached.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total size of the cached `data:` URLs.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Drops every cached thumbnail.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    /// Caches `bytes` for `url` as a `data:` URL.
    ///
    /// Returns the data URL, or `None` when the encoded entry is larger than the whole
    /// cache or adding it would exceed `max_entries`/`max_bytes`. Re-caching the same URL
    /// replaces the old value.
    pub fn cache_thumbnail(
        &mut self,
        url: impl Into<String>,
        content_type: &str,
        bytes: &[u8],
    ) -> Option<String> {
        let url = url.into();
        if url.trim().is_empty() {
            return None;
        }
        let data_url = artwork_data_url(content_type, bytes);
        if data_url.len() > self.max_bytes {
            return None;
        }
        if let Some(previous_len) = self.entries.get(&url).map(String::len) {
            let without_previous = self.total_bytes.saturating_sub(previous_len);
            if without_previous + data_url.len() > self.max_bytes {
                return None;
            }
            self.total_bytes = without_previous + data_url.len();
            self.entries.insert(url, data_url.clone());
            return Some(data_url);
        }
        if self.entries.len() >= self.max_entries
            || self.total_bytes + data_url.len() > self.max_bytes
        {
            return None;
        }
        self.total_bytes += data_url.len();
        self.entries.insert(url, data_url.clone());
        Some(data_url)
    }

    /// The cached `data:` URL for `url`, when present.
    pub fn data_url(&self, url: &str) -> Option<&str> {
        self.entries.get(url).map(String::as_str)
    }

    /// Rewrites one artwork reference in place. Returns `true` when it changed.
    pub fn remap_artwork(&self, artwork: &mut Artwork) -> bool {
        let url = match &artwork.source {
            ArtworkSource::Url { url } => url.clone(),
            ArtworkSource::Generated { .. } => return false,
        };
        let Some(data) = self.entries.get(&url) else {
            return false;
        };
        artwork.source = ArtworkSource::Url { url: data.clone() };
        true
    }

    /// Rewrites a track's artwork. Returns `true` when it changed.
    pub fn remap_track(&self, track: &mut Track) -> bool {
        track.artwork.as_mut().is_some_and(|artwork| self.remap_artwork(artwork))
    }

    /// Rewrites a card's artwork. Returns `true` when it changed.
    pub fn remap_media_item(&self, item: &mut MediaItem) -> bool {
        item.artwork.as_mut().is_some_and(|artwork| self.remap_artwork(artwork))
    }

    fn remap_shelf(&self, shelf: &mut Shelf) -> usize {
        shelf.items.iter_mut().map(|item| changed(self.remap_media_item(item))).sum()
    }

    fn remap_tracks(&self, tracks: &mut [Track]) -> usize {
        tracks.iter_mut().map(|track| changed(self.remap_track(track))).sum()
    }

    /// Remaps every card on a home page. Returns how many artworks changed.
    pub fn remap_home_page(&self, page: &mut HomePage) -> usize {
        page.shelves.iter_mut().map(|shelf| self.remap_shelf(shelf)).sum()
    }

    /// Remaps every card on a search page. Returns how many artworks changed.
    pub fn remap_search_page(&self, page: &mut SearchPage) -> usize {
        page.shelves.iter_mut().map(|shelf| self.remap_shelf(shelf)).sum()
    }

    /// Remaps an artist page's artwork and every track/card on it.
    pub fn remap_artist_page(&self, page: &mut ArtistPage) -> usize {
        let mut count = changed(page.artwork.as_mut().is_some_and(|a| self.remap_artwork(a)));
        count += self.remap_tracks(&mut page.top_tracks);
        count += page.albums.iter_mut().map(|i| changed(self.remap_media_item(i))).sum::<usize>();
        count += page.singles.iter_mut().map(|i| changed(self.remap_media_item(i))).sum::<usize>();
        count += page.related.iter_mut().map(|i| changed(self.remap_media_item(i))).sum::<usize>();
        count
    }

    /// Remaps an album page's cover and every track.
    pub fn remap_album_page(&self, page: &mut AlbumPage) -> usize {
        let mut count = changed(page.artwork.as_mut().is_some_and(|a| self.remap_artwork(a)));
        count += self.remap_tracks(&mut page.tracks);
        count
    }

    /// Remaps a playlist page's cover and every track.
    pub fn remap_playlist_page(&self, page: &mut PlaylistPage) -> usize {
        let mut count = changed(page.artwork.as_mut().is_some_and(|a| self.remap_artwork(a)));
        count += self.remap_tracks(&mut page.tracks);
        count += self.remap_tracks(&mut page.recommendations);
        count
    }

    /// Remaps a library page's cards and tracks.
    pub fn remap_library_page(&self, page: &mut LibraryPage) -> usize {
        let mut count =
            page.items.iter_mut().map(|i| changed(self.remap_media_item(i))).sum::<usize>();
        count += self.remap_tracks(&mut page.tracks);
        count
    }

    /// Remaps a history page's tracks.
    pub fn remap_history_page(&self, page: &mut HistoryPage) -> usize {
        page.groups.iter_mut().map(|group| self.remap_tracks(&mut group.tracks)).sum()
    }

    /// Remaps a queue page's current/up-next tracks.
    pub fn remap_queue_page(&self, page: &mut QueuePage) -> usize {
        let mut count = changed(page.current.as_mut().is_some_and(|track| self.remap_track(track)));
        count += page
            .up_next
            .iter_mut()
            .map(|entry| changed(self.remap_track(&mut entry.track)))
            .sum::<usize>();
        count += self.remap_tracks(&mut page.recommendations);
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AlbumRef, ArtistRef, HistoryGroup, LikeState, PageToken, QueueEntry};

    fn track_with(artwork: Artwork) -> Track {
        Track {
            video_id: "v1".into(),
            title: "Song".into(),
            artists: vec![ArtistRef { id: None, name: "Artist".into() }],
            album: Some(AlbumRef { id: None, title: "Album".into() }),
            duration_secs: Some(120),
            artwork: Some(artwork),
            explicit: false,
            is_video: false,
            like: LikeState::Indifferent,
            in_library: false,
            set_video_id: None,
            play_count: None,
        }
    }

    #[test]
    fn base64_and_data_url_shapes_are_standard() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(&[0, 1, 2, 3]), "AAECAw==");
        assert_eq!(artwork_data_url("image/png", b"abc"), "data:image/png;base64,YWJj");
        // A hostile or missing content type cannot leak into the URL.
        assert_eq!(
            artwork_data_url("text/html\r\n", b"abc"),
            "data:application/octet-stream;base64,YWJj"
        );
        assert_eq!(artwork_data_url("IMAGE/JPEG", b"abc"), "data:image/jpeg;base64,YWJj");
    }

    #[test]
    fn f177_offline_remap_rewrites_only_cached_urls_to_data_urls() {
        let mut cache = OfflineThumbnails::new(4, 4096);
        let cached = cache
            .cache_thumbnail("https://i.ytimg.com/vi/v1/hq.jpg", "image/jpeg", b"jpeg-bytes")
            .expect("fits");
        assert_eq!(cached, "data:image/jpeg;base64,anBlZy1ieXRlcw==");
        assert_eq!(cache.len(), 1);
        assert!(cache.total_bytes() > 0);

        let mut art = Artwork::url("https://i.ytimg.com/vi/v1/hq.jpg", 240, 240);
        assert!(cache.remap_artwork(&mut art));
        assert_eq!(art.url_str(), Some(cached.as_str()));
        // Already a data URL: remapping again is a no-op.
        assert!(!cache.remap_artwork(&mut art));

        let mut uncached = Artwork::url("https://i.ytimg.com/vi/other/hq.jpg", 240, 240);
        assert!(!cache.remap_artwork(&mut uncached));
        assert_eq!(uncached.url_str(), Some("https://i.ytimg.com/vi/other/hq.jpg"));
        let mut generated = Artwork::generated(7, 240);
        assert!(!cache.remap_artwork(&mut generated));

        let mut track = track_with(Artwork::url("https://i.ytimg.com/vi/v1/hq.jpg", 240, 240));
        assert!(cache.remap_track(&mut track));
        assert!(
            track
                .artwork
                .as_ref()
                .unwrap()
                .url_str()
                .unwrap()
                .starts_with("data:image/jpeg;base64,")
        );

        let item = |id: &str, artwork: Artwork| MediaItem {
            id: id.into(),
            title: "Item".into(),
            subtitle: "Sub".into(),
            kind: crate::model::ItemKind::Song,
            artwork: Some(artwork),
            duration_secs: None,
            video_id: Some(id.into()),
            browse_id: None,
            playlist_id: None,
            explicit: false,
            play_count: None,
        };
        let mut home = HomePage {
            shelves: vec![Shelf {
                title: "Shelf".into(),
                subtitle: None,
                items: vec![
                    item("v1", Artwork::url("https://i.ytimg.com/vi/v1/hq.jpg", 240, 240)),
                    item("v2", Artwork::url("https://i.ytimg.com/vi/v2/hq.jpg", 240, 240)),
                ],
                continuation: None,
            }],
            continuation: Some(PageToken::new("next")),
        };
        assert_eq!(cache.remap_home_page(&mut home), 1);
        assert!(
            home.shelves[0].items[0]
                .artwork
                .as_ref()
                .unwrap()
                .url_str()
                .unwrap()
                .starts_with("data:")
        );
        assert!(
            home.shelves[0].items[1]
                .artwork
                .as_ref()
                .unwrap()
                .url_str()
                .unwrap()
                .starts_with("https://")
        );

        let mut queue = QueuePage {
            own_uploads: Vec::new(),
            episodes: Vec::new(),
            current: Some(track_with(Artwork::url("https://i.ytimg.com/vi/v1/hq.jpg", 240, 240))),
            up_next: vec![QueueEntry {
                track: track_with(Artwork::url("https://i.ytimg.com/vi/v1/hq.jpg", 240, 240)),
                selected: false,
                source: None,
            }],
            continuation: None,
            album_versions: Vec::new(),
            recommendations: Vec::new(),
        };
        assert_eq!(cache.remap_queue_page(&mut queue), 2);

        let mut history = HistoryPage {
            groups: vec![HistoryGroup {
                title: "Today".into(),
                tracks: vec![track_with(Artwork::url(
                    "https://i.ytimg.com/vi/v1/hq.jpg",
                    240,
                    240,
                ))],
            }],
            continuation: None,
        };
        assert_eq!(cache.remap_history_page(&mut history), 1);

        let mut library = LibraryPage {
            section: crate::model::LibrarySection::Playlists,
            items: vec![],
            tracks: vec![track_with(Artwork::url("https://i.ytimg.com/vi/v1/hq.jpg", 240, 240))],
            continuation: None,
        };
        assert_eq!(cache.remap_library_page(&mut library), 1);
    }

    #[test]
    fn cache_limits_are_bounded_and_replacement_updates_accounting() {
        let mut cache = OfflineThumbnails::new(1, 20);
        // data:image/png;base64, (22 chars) + payload exceeds 20 bytes.
        assert_eq!(cache.cache_thumbnail("https://x/1", "image/png", b"abc"), None);
        assert!(cache.is_empty());
        let mut cache = OfflineThumbnails::new(1, 64);
        assert!(cache.cache_thumbnail("https://x/1", "image/png", b"a").is_some());
        assert!(cache.cache_thumbnail("https://x/2", "image/png", b"b").is_none());
        let first_total = cache.total_bytes();
        // Re-caching the same URL replaces rather than growing the entry count.
        assert!(cache.cache_thumbnail("https://x/1", "image/jpeg", b"bb").is_some());
        assert_eq!(cache.len(), 1);
        assert_ne!(cache.total_bytes(), 0);
        assert!(cache.total_bytes() >= first_total);
        assert!(cache.data_url("https://x/1").unwrap().starts_with("data:image/jpeg;base64,"));
        assert_eq!(cache.data_url("https://x/2"), None);
        assert_eq!(cache.cache_thumbnail("", "image/png", b"a"), None);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }
}
