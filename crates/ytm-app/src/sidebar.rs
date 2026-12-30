//! The sidebar's list of the user's playlists: paged without bursts, kept per
//! account on this PC, and shared with the UI without copies.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use ytm_api::{ApiError, Artwork, ItemKind, LibraryPage, MediaItem, PageToken};
use ytm_ui::SidebarPlaylist;

/// The Liked songs playlist.
pub const LIKED_ID: &str = "LM";
/// No library is read further than this.
pub const MAX_PLAYLISTS: usize = 1000;
/// Pause between two library pages.
pub const PAGE_PAUSE: Duration = Duration::from_secs(1);
/// How old the list may get before a page visit reads it again.
pub const STALE_AFTER: Duration = Duration::from_secs(15 * 60);

/// The playlists read so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Library {
    /// The Liked songs entry, when the library names it.
    pub liked: Option<SidebarPlaylist>,
    /// Every other playlist, in library order.
    pub playlists: Vec<SidebarPlaylist>,
}

impl Library {
    /// Adds one page, skipping what is no playlist or already there.
    pub fn add(&mut self, items: Vec<MediaItem>) {
        for item in items {
            // A saved show has a page id and no list id of its own here.
            let show = (item.kind == ItemKind::Podcast && item.id.starts_with("MPSP"))
                .then(|| item.id.clone());
            let Some(raw) = item.playlist_id.or(show) else { continue };
            let id = raw.strip_prefix("VL").unwrap_or(&raw).to_owned();
            if id.is_empty() || self.playlists.len() >= MAX_PLAYLISTS {
                continue;
            }
            let playlist = SidebarPlaylist {
                count: song_count(&item.subtitle),
                title: item.title,
                artwork: item.artwork,
                id,
            };
            if playlist.id == LIKED_ID {
                self.liked = Some(playlist);
            } else if !self.playlists.iter().any(|known| known.id == playlist.id) {
                self.playlists.push(playlist);
            }
        }
    }
}

/// The number in "Playlist • Name • 2,173 songs" (or "tracks" in demo data).
fn song_count(subtitle: &str) -> Option<u32> {
    subtitle.split('•').map(str::trim).find_map(|part| {
        let number = part
            .strip_suffix(" songs")
            .or_else(|| part.strip_suffix(" song"))
            .or_else(|| part.strip_suffix(" tracks"))
            .or_else(|| part.strip_suffix(" track"))?;
        number.replace([',', '.'], "").parse().ok()
    })
}

/// Reads the library page by page. `pause` waits between two pages and `each`
/// receives the list so far; either returns false to end the read.
pub fn read_all(
    mut fetch: impl FnMut(Option<PageToken>) -> Result<LibraryPage, ApiError>,
    mut pause: impl FnMut() -> bool,
    mut each: impl FnMut(&Library, bool) -> bool,
) -> Result<(), ApiError> {
    let mut library = Library::default();
    let mut next = None;
    loop {
        let page = fetch(next.take())?;
        let before = library.playlists.len();
        library.add(page.items);
        next = page.continuation;
        if library.playlists.len() >= MAX_PLAYLISTS && next.is_some() {
            ytm_log::warn!("the sidebar stops at {MAX_PLAYLISTS} playlists");
            next = None;
        }
        // A page that adds nothing but promises more would be asked for ever.
        if library.playlists.len() == before {
            next = None;
        }
        if !each(&library, next.is_some()) || next.is_none() || !pause() {
            return Ok(());
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    liked: Option<Entry>,
    playlists: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    id: String,
    title: String,
    count: Option<u32>,
    cover: Option<String>,
}

impl From<&SidebarPlaylist> for Entry {
    fn from(playlist: &SidebarPlaylist) -> Self {
        Self {
            id: playlist.id.clone(),
            title: playlist.title.clone(),
            count: playlist.count,
            cover: playlist.artwork.as_ref().and_then(|a| a.url_str()).map(str::to_owned),
        }
    }
}

impl From<Entry> for SidebarPlaylist {
    fn from(entry: Entry) -> Self {
        Self {
            id: entry.id,
            title: entry.title,
            count: entry.count,
            artwork: entry.cover.map(|url| Artwork::url(url, 544, 544)),
        }
    }
}

fn file_name(account: &str) -> String {
    format!("{account}.json")
}

/// The list saved for `account`.
pub fn load(dir: &Path, account: &str) -> Option<Library> {
    let bytes = std::fs::read(dir.join(file_name(account))).ok()?;
    let saved: Saved = serde_json::from_slice(&bytes).ok()?;
    Some(Library {
        liked: saved.liked.map(Into::into),
        playlists: saved.playlists.into_iter().take(MAX_PLAYLISTS).map(Into::into).collect(),
    })
}

/// Saves the list for `account`.
pub fn save(dir: &Path, account: &str, library: &Library) {
    let saved = Saved {
        liked: library.liked.as_ref().map(Entry::from),
        playlists: library.playlists.iter().map(Entry::from).collect(),
    };
    let written = std::fs::create_dir_all(dir).map_err(|e| e.to_string()).and_then(|()| {
        let bytes = serde_json::to_vec(&saved).map_err(|e| e.to_string())?;
        ytm_store::atomic::write_atomic(&dir.join(file_name(account)), &bytes)
            .map_err(|e| e.to_string())
    });
    if let Err(error) = written {
        ytm_log::warn!("could not save the playlist list: {error}");
    }
}

/// Deletes every saved list but `keep`'s.
pub fn purge(dir: &Path, keep: Option<&str>) {
    let keep = keep.map(file_name);
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let ours = name.to_str().is_some_and(|name| name.ends_with(".json"));
        if ours && keep.as_deref().is_none_or(|keep| name != *keep) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What the controller remembers between reads.
#[derive(Default)]
pub struct State {
    /// The list shown.
    pub library: Library,
    /// `library.playlists`, rebuilt only when it changes.
    pub shared: Arc<[SidebarPlaylist]>,
    /// More pages are coming.
    pub has_more: bool,
    /// A read is running.
    pub reading: bool,
    /// Something changed while reading: read once more afterwards.
    pub again: bool,
    /// When the last complete read ended.
    pub read_at: Option<Instant>,
    /// The playlist of the playing queue.
    pub playing_id: Option<String>,
    /// Why the last read failed.
    pub failed: Option<ytm_ui::SidebarState>,
    /// Counts account changes, to drop older reads.
    pub epoch: u64,
    /// Counts changes of `shared`, so readers copy it only then.
    pub revision: u64,
}

impl State {
    /// Forgets the account's list.
    pub fn clear(&mut self) {
        let (epoch, revision) = (self.epoch + 1, self.revision + 1);
        *self = Self { epoch, revision, ..Self::default() };
    }

    /// Takes a newly read list. A partial one does not shrink what is shown.
    pub fn take(&mut self, library: &Library, has_more: bool) -> bool {
        self.has_more = has_more;
        self.failed = None;
        if has_more && library.playlists.len() < self.library.playlists.len() {
            return false;
        }
        if self.library == *library {
            return false;
        }
        self.library = library.clone();
        self.shared = library.playlists.clone().into();
        self.revision += 1;
        true
    }

    /// The view the sidebar draws.
    pub fn view(&self) -> ytm_ui::LibrarySidebarVm {
        let state = match &self.failed {
            Some(failed) => failed.clone(),
            None if self.read_at.is_some() || !self.shared.is_empty() => {
                ytm_ui::SidebarState::Ready
            }
            None => ytm_ui::SidebarState::Loading,
        };
        ytm_ui::LibrarySidebarVm {
            liked: self.library.liked.clone(),
            playlists: Arc::clone(&self.shared),
            state,
            has_more: self.has_more,
            playing_id: self.playing_id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_api::{ItemKind, LibrarySection};

    fn page(from: usize, count: usize, more: bool) -> LibraryPage {
        let items = (from..from + count)
            .map(|i| MediaItem {
                id: format!("VLPL{i}"),
                title: format!("List {i}"),
                subtitle: "Playlist • You • 1,234 songs".to_owned(),
                kind: ItemKind::Playlist,
                artwork: None,
                duration_secs: None,
                video_id: None,
                browse_id: None,
                playlist_id: Some(format!("VLPL{i}")),
                explicit: false,
                play_count: None,
            })
            .collect();
        LibraryPage {
            section: LibrarySection::Playlists,
            items,
            tracks: Vec::new(),
            continuation: more.then(|| PageToken::new("next")),
        }
    }

    #[test]
    fn pages_are_read_one_at_a_time_with_a_pause_up_to_the_bound() {
        let (mut fetched, mut paused, mut seen) = (0, 0, 0);
        read_all(
            |_| {
                fetched += 1;
                Ok(page((fetched - 1) * 300, 300, true))
            },
            || {
                paused += 1;
                true
            },
            |library, _| {
                seen = library.playlists.len();
                assert_eq!(library.playlists[0].count, Some(1234));
                assert_eq!(library.playlists[0].id, "PL0");
                true
            },
        )
        .unwrap();
        assert_eq!((fetched, paused, seen), (4, 3, MAX_PLAYLISTS));
    }

    #[test]
    fn a_saved_show_in_the_library_reply_is_a_tile() {
        let mut items = page(0, 1, false).items;
        items.push(MediaItem {
            id: "MPSPPLshow".to_owned(),
            kind: ItemKind::Podcast,
            playlist_id: None,
            browse_id: Some("MPSPPLshow".to_owned()),
            ..items[0].clone()
        });
        let mut library = Library::default();
        library.add(items);
        assert_eq!(library.playlists.last().map(|p| p.id.as_str()), Some("MPSPPLshow"));
    }

    #[test]
    fn five_hundred_playlists_are_shared_not_copied() {
        let mut library = Library::default();
        library.add(page(0, 500, false).items);
        let mut state = State::default();
        assert!(state.take(&library, false));
        let revision = state.revision;
        assert!(!state.take(&library, false));
        assert_eq!(state.revision, revision);
        let (first, second) = (state.view(), state.view());
        assert_eq!(first.playlists.len(), 500);
        assert!(Arc::ptr_eq(&first.playlists, &second.playlists));
    }

    #[test]
    fn a_stop_or_an_error_ends_the_read() {
        let mut fetched = 0;
        let stop = || false;
        read_all(
            |_| {
                fetched += 1;
                Ok(page(0, 500, true))
            },
            stop,
            |_, _| true,
        )
        .unwrap();
        assert_eq!(fetched, 1);
        assert!(read_all(|_| Err(ApiError::Offline), || true, |_, _| true).is_err());
    }

    #[test]
    fn each_account_has_its_own_file_and_others_are_purged() {
        let dir = std::env::temp_dir().join(format!("ytm-sidebar-{}", std::process::id()));
        let mut a = Library::default();
        a.add(page(0, 2, false).items);
        save(&dir, "aaa", &a);
        assert_eq!(load(&dir, "aaa"), Some(a.clone()));
        assert_eq!(load(&dir, "bbb"), None);
        purge(&dir, Some("bbb"));
        assert_eq!(load(&dir, "aaa"), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
