//! Which artwork URLs a page or the current view model is about to draw.
//!
//! The controller and the shell hand these bounded request lists to
//! [`crate::images::ArtworkStore::prefetch`] so cover art is already fetched
//! (and usually decoded) before the first widget asks for it. Only URLs are
//! extracted here; validation, deduplication against memory/pending and the
//! network/disk pipeline live in `images`.

use std::collections::HashSet;

use ytm_api::{
    AlbumPage, ArtistPage, ExplorePage, HistoryPage, HomePage, LibraryPage, MediaItem,
    PlaylistPage, QueuePage, SearchPage, Track,
};

use crate::images::{ArtworkRequest, validate_artwork_url};
use crate::route::{ContentState, LoadState, LoadedPage};
use crate::view_model::{
    HomeCard, HomeVm, LibrarySidebarVm, SidebarPlaylist, SidebarView, ViewModel,
};

/// Card/cover grid artwork (cards are 96–190 points wide; 176 covers the
/// common 126–176 cards and shares a fetch bucket with wider ones).
pub const SIZE_CARD: [f32; 2] = [176.0, 176.0];
/// A normal track row cover (40 points).
pub const SIZE_ROW: [f32; 2] = [40.0, 40.0];
/// A compact song tile cover (48 points).
pub const SIZE_TILE: [f32; 2] = [48.0, 48.0];
/// A podcast episode row cover (60 points).
pub const SIZE_PODCAST_ROW: [f32; 2] = [60.0, 60.0];
/// An artist avatar/hero (112 points).
pub const SIZE_ARTIST: [f32; 2] = [112.0, 112.0];
/// The queue's now-playing cover (52 points).
pub const SIZE_QUEUE_NOW: [f32; 2] = [52.0, 52.0];
/// The player bar cover (40–50 points).
pub const SIZE_PLAYER: [f32; 2] = [50.0, 50.0];
/// A sidebar playlist row cover (46 points).
pub const SIZE_SIDEBAR_LIST: [f32; 2] = [46.0, 46.0];
/// A sidebar playlist tile cover (108 points).
pub const SIZE_SIDEBAR_TILE: [f32; 2] = [108.0, 108.0];
/// A curated Home card cover (about 164–190 points).
pub const SIZE_HOME_CARD: [f32; 2] = [176.0, 176.0];
/// A curated Home quick card cover (60 points).
pub const SIZE_HOME_QUICK: [f32; 2] = [60.0, 60.0];
/// One tile of a Home mosaic cover (about 58–90 points).
pub const SIZE_HOME_MOSAIC: [f32; 2] = [90.0, 90.0];
/// The artwork on a Home genre card (about 116–144 points).
pub const SIZE_HOME_GENRE: [f32; 2] = [140.0, 140.0];

/// Artwork URLs and likely display sizes for a loaded page, in display order,
/// capped at `limit`.
pub fn page_requests(page: &LoadedPage, limit: usize) -> Vec<ArtworkRequest> {
    let mut collector = Collector::new(limit);
    match page {
        LoadedPage::Home(page) => home_requests(page, &mut collector),
        LoadedPage::Explore(page) => explore_requests(page, &mut collector),
        LoadedPage::Search(page) => search_requests(page, &mut collector),
        LoadedPage::Artist(page) => artist_requests(page, &mut collector),
        LoadedPage::Album(page) => album_requests(page, &mut collector),
        LoadedPage::Playlist(page) => playlist_requests(page, &mut collector),
        LoadedPage::Library(page) => library_requests(page, &mut collector),
        LoadedPage::History(page) => history_requests(page, &mut collector),
        LoadedPage::Queue(page) => queue_requests(page, &mut collector),
        LoadedPage::Lyrics(_) => {}
    }
    collector.out
}

/// Artwork URLs for the current view model: sidebar playlists, the current
/// page's visible-first items, curated Home cards, focus playlists and the
/// playing track, capped at `limit`.
pub fn view_model_requests(
    vm: &ViewModel,
    sidebar_view: SidebarView,
    limit: usize,
) -> Vec<ArtworkRequest> {
    let mut collector = Collector::new(limit);
    let sidebar_size = match sidebar_view {
        SidebarView::Tiles => SIZE_SIDEBAR_TILE,
        SidebarView::List => SIZE_SIDEBAR_LIST,
    };
    // The visible sidebar rows first (bounded so a big library does not crowd
    // out the page), then the page itself.
    collector.capped(12, |collector| {
        sidebar_requests(&vm.library, sidebar_size, collector);
    });
    let on_home = matches!(vm.route, crate::route::Route::Home);
    if on_home {
        // Curated Home cards sit above the YouTube shelves.
        collector.capped(12, |collector| home_vm_requests(&vm.home, collector));
    }
    match &vm.content {
        ContentState::Home(LoadState::Ready(page)) => home_requests(page, &mut collector),
        ContentState::Explore(LoadState::Ready(page)) => explore_requests(page, &mut collector),
        ContentState::Search { load: LoadState::Ready(page), .. } => {
            search_requests(page, &mut collector)
        }
        ContentState::Artist { load: LoadState::Ready(page), .. } => {
            artist_requests(page, &mut collector)
        }
        ContentState::Album { load: LoadState::Ready(page), .. } => {
            album_requests(page, &mut collector)
        }
        ContentState::Playlist { load: LoadState::Ready(page), .. } => {
            playlist_requests(page, &mut collector)
        }
        ContentState::Library { load: LoadState::Ready(page), .. } => {
            library_requests(page, &mut collector)
        }
        ContentState::History(LoadState::Ready(page)) => history_requests(page, &mut collector),
        ContentState::Queue(LoadState::Ready(page)) => queue_requests(page, &mut collector),
        _ => {}
    }
    collector.capped(4, |collector| {
        for group in vm.focus.groups.iter() {
            for playlist in group.playlists.iter() {
                collector.add(playlist.artwork.as_ref(), sidebar_size);
            }
        }
    });
    if let Some(track) = vm.player.state.track.as_ref()
        && let Some(url) = track.best_thumbnail()
    {
        collector.add_url(url, SIZE_PLAYER);
    }
    collector.out
}

/// Artwork URLs for the sidebar playlist list (liked songs and playlists).
fn sidebar_requests(library: &LibrarySidebarVm, size: [f32; 2], collector: &mut Collector) {
    if let Some(liked) = &library.liked {
        collector.add(liked.artwork.as_ref(), size);
    }
    for playlist in library.playlists.iter() {
        collector.add(playlist.artwork.as_ref(), size);
    }
}

/// One sidebar playlist entry's artwork.
pub fn playlist_entry_request(
    playlist: &SidebarPlaylist,
    size: [f32; 2],
) -> Option<ArtworkRequest> {
    let url = playlist.artwork.as_ref()?.url_str()?;
    validate_artwork_url(url).ok()?;
    Some(ArtworkRequest::new(url, size))
}

struct Collector {
    seen: HashSet<(String, u32, u32)>,
    out: Vec<ArtworkRequest>,
    limit: usize,
}

impl Collector {
    fn new(limit: usize) -> Self {
        Self { seen: HashSet::new(), out: Vec::new(), limit }
    }

    fn add(&mut self, artwork: Option<&ytm_api::Artwork>, size: [f32; 2]) {
        let Some(url) = artwork.and_then(|art| art.url_str()) else {
            return;
        };
        self.add_url(url, size);
    }

    fn add_url(&mut self, url: &str, size: [f32; 2]) {
        if self.out.len() >= self.limit {
            return;
        }
        if validate_artwork_url(url).is_err() {
            return;
        }
        let key = (url.to_owned(), size[0].to_bits(), size[1].to_bits());
        if self.seen.insert(key) {
            self.out.push(ArtworkRequest::new(url, size));
        }
    }

    fn capped(&mut self, max: usize, add: impl FnOnce(&mut Self)) {
        let previous = self.limit;
        self.limit = previous.min(self.out.len().saturating_add(max));
        add(self);
        self.limit = previous;
    }

    fn add_item(&mut self, item: &MediaItem, size: [f32; 2]) {
        self.add(item.artwork.as_ref(), size);
    }

    fn add_tracks(&mut self, tracks: &[Track], size: [f32; 2]) {
        for track in tracks {
            self.add(track.artwork.as_ref(), size);
        }
    }
}

fn home_requests(home: &HomePage, collector: &mut Collector) {
    for shelf in &home.shelves {
        let quick = shelf.title.eq_ignore_ascii_case("Quick picks");
        let size = if quick { SIZE_TILE } else { SIZE_CARD };
        for item in &shelf.items {
            collector.add_item(item, size);
        }
    }
}

fn explore_requests(page: &ExplorePage, collector: &mut Collector) {
    for shelf in &page.shelves {
        for item in &shelf.items {
            collector.add_item(item, SIZE_CARD);
        }
    }
}

fn search_requests(page: &SearchPage, collector: &mut Collector) {
    for shelf in &page.shelves {
        for item in &shelf.items {
            let size = if item.kind.is_playable() { SIZE_ROW } else { SIZE_CARD };
            collector.add_item(item, size);
        }
    }
}

fn artist_requests(page: &ArtistPage, collector: &mut Collector) {
    collector.add(page.artwork.as_ref(), SIZE_ARTIST);
    collector.add_tracks(&page.top_tracks, SIZE_ROW);
    for item in page.albums.iter().chain(&page.singles).chain(&page.related) {
        collector.add_item(item, SIZE_CARD);
    }
}

fn album_requests(page: &AlbumPage, collector: &mut Collector) {
    collector.add(page.artwork.as_ref(), SIZE_CARD);
    collector.add_tracks(&page.tracks, SIZE_ROW);
}

fn playlist_requests(page: &PlaylistPage, collector: &mut Collector) {
    collector.add(page.artwork.as_ref(), SIZE_CARD);
    let row = if page.podcast.is_some() { SIZE_PODCAST_ROW } else { SIZE_ROW };
    collector.add_tracks(&page.tracks, row);
    collector.add_tracks(&page.recommendations, row);
}

fn library_requests(page: &LibraryPage, collector: &mut Collector) {
    for item in &page.items {
        collector.add_item(item, SIZE_CARD);
    }
    collector.add_tracks(&page.tracks, SIZE_ROW);
}

fn history_requests(page: &HistoryPage, collector: &mut Collector) {
    for group in &page.groups {
        collector.add_tracks(&group.tracks, SIZE_ROW);
    }
}

fn queue_requests(page: &QueuePage, collector: &mut Collector) {
    if let Some(current) = &page.current {
        collector.add(current.artwork.as_ref(), SIZE_QUEUE_NOW);
    }
    for entry in &page.up_next {
        collector.add(entry.track.artwork.as_ref(), SIZE_ROW);
    }
    collector.add_tracks(&page.recommendations, SIZE_ROW);
}

fn home_vm_requests(home: &HomeVm, collector: &mut Collector) {
    for card in home.quick.iter() {
        card_requests(card, SIZE_HOME_QUICK, collector);
    }
    for card in home.releases.iter() {
        card_requests(card, SIZE_HOME_CARD, collector);
    }
    for card in home.genres.iter() {
        card_requests(card, SIZE_HOME_GENRE, collector);
    }
    for card in home.discover.iter() {
        card_requests(card, SIZE_HOME_CARD, collector);
    }
}

fn card_requests(card: &HomeCard, size: [f32; 2], collector: &mut Collector) {
    let size = if card.covers.len() >= 4 { SIZE_HOME_MOSAIC } else { size };
    for cover in &card.covers {
        collector.add(Some(cover), size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_api::{Artwork, CoverFallback, ItemKind, LibrarySection, PlayCount};

    fn item(id: &str, url: &str, kind: ItemKind) -> MediaItem {
        MediaItem {
            id: id.to_owned(),
            title: id.to_owned(),
            subtitle: String::new(),
            kind,
            artwork: Some(Artwork::url(url, 544, 544)),
            duration_secs: None,
            video_id: None,
            browse_id: None,
            playlist_id: None,
            explicit: false,
            play_count: None::<PlayCount>,
        }
    }

    fn track(id: &str, url: &str) -> Track {
        Track {
            video_id: id.to_owned(),
            title: id.to_owned(),
            artists: Vec::new(),
            album: None,
            duration_secs: None,
            artwork: Some(Artwork::url(url, 544, 544)),
            explicit: false,
            is_video: false,
            like: ytm_api::LikeState::Unknown,
            in_library: false,
            set_video_id: None,
            play_count: None,
        }
    }

    #[test]
    fn page_requests_are_bounded_and_skip_generated_and_invalid_art() {
        let home = HomePage {
            shelves: vec![ytm_api::Shelf {
                title: "Quick picks".into(),
                subtitle: None,
                items: vec![
                    item("a", "https://i.ytimg.com/vi/a/hqdefault.jpg", ItemKind::Song),
                    item("b", "https://i.ytimg.com/vi/b/hqdefault.jpg", ItemKind::Song),
                    item("bad", "https://example.com/x.jpg", ItemKind::Song),
                ],
                continuation: None,
            }],
            continuation: None,
        };
        let requests = page_requests(&LoadedPage::Home(home), 2);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].size, SIZE_TILE);
        assert!(requests.iter().all(|r| r.url.contains("i.ytimg.com")));
    }

    #[test]
    fn playlist_requests_put_cover_first_and_use_small_track_sizes() {
        let playlist = PlaylistPage {
            id: "PL1".into(),
            title: "Mix".into(),
            description: None,
            author: None,
            artwork: Some(Artwork::url("https://i.ytimg.com/vi/cover/hqdefault.jpg", 544, 544)),
            track_count: 2,
            duration_secs: 0,
            like: ytm_api::LikeState::Unknown,
            in_library: false,
            editable: false,
            tracks: vec![
                track("t1", "https://i.ytimg.com/vi/t1/hqdefault.jpg"),
                track("t2", "https://i.ytimg.com/vi/t2/hqdefault.jpg"),
            ],
            continuation: None,
            podcast: None,
            play_count: None,
            recommendations: Vec::new(),
        };
        let requests = page_requests(&LoadedPage::Playlist(playlist), 8);
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].url, "https://i.ytimg.com/vi/cover/hqdefault.jpg");
        assert_eq!(requests[0].size, SIZE_CARD);
        assert_eq!(requests[1].size, SIZE_ROW);
    }

    #[test]
    fn library_cards_and_tracks_get_their_own_sizes_and_dedup_exact_requests() {
        let page = LibraryPage {
            section: LibrarySection::Playlists,
            items: vec![
                item("p1", "https://i.ytimg.com/vi/p1/hqdefault.jpg", ItemKind::Playlist),
                item("p1b", "https://i.ytimg.com/vi/p1/hqdefault.jpg", ItemKind::Playlist),
            ],
            tracks: Vec::new(),
            continuation: None,
        };
        let requests = page_requests(&LoadedPage::Library(page), 8);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].size, SIZE_CARD);
    }

    #[test]
    fn fallback_cover_generated_art_never_enters_prefetch() {
        let playlist = PlaylistPage {
            id: "PL2".into(),
            title: "Recap".into(),
            description: None,
            author: None,
            artwork: Some(Artwork::fallback(CoverFallback::new("PL2", "Recap"))),
            track_count: 0,
            duration_secs: 0,
            like: ytm_api::LikeState::Unknown,
            in_library: false,
            editable: false,
            tracks: Vec::new(),
            continuation: None,
            podcast: None,
            play_count: None,
            recommendations: Vec::new(),
        };
        assert!(page_requests(&LoadedPage::Playlist(playlist), 8).is_empty());
    }
}
