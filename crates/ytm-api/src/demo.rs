//! A complete in-memory [`MusicApi`] for building, testing and screenshotting the UI
//! offline.
//!
//! `DemoApi` needs no network, no account and no async runtime. Every response is
//! deterministic synthetic data: 32 tracks across 8 artists and 8 albums, 3
//! playlists, library sets, history groups, a 16-item queue and generated artwork
//! seeds. Pagination is real (opaque per-page tokens), cancellation is honoured, and
//! every write action validates its arguments and mutates the in-memory state so the
//! UI can exercise like / add-to-playlist / create / edit / library flows without a
//! server.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use crate::api::{
    ApiFuture, ConfirmDelete, CreatePlaylistRequest, DeletePlaylistRequest, LibraryTarget,
    LikeTarget, MusicApi, PlaylistEdit, PlaylistPrivacy, PlaylistSummary,
};
use crate::cancel::Cancellation;
use crate::error::ApiError;
use crate::model::{
    AccountProfile, AccountState, AlbumPage, AlbumRef, ArtistPage, ArtistRef, Artwork,
    CoverFallback, ExploreLink, ExplorePage, HistoryGroup, HistoryPage, HomePage, ItemKind,
    LibraryPage, LibrarySection, LikeState, LyricsLink, MediaItem, PageToken, PlayCount,
    PlaylistPage, QueueEntry, QueuePage, SearchFilter, SearchPage, Shelf, Track,
};

const TRACK_COUNT: usize = 32;
const HOME_PAGE_SIZE: usize = 4;
const SEARCH_PAGE_SIZE: usize = 8;
const PLAYLIST_PAGE_SIZE: usize = 10;
const LIBRARY_PAGE_SIZE: usize = 8;
const HISTORY_PAGE_SIZE: usize = 2;
const QUEUE_PAGE_SIZE: usize = 8;

const ARTIST_NAMES: [&str; 8] = [
    "Nova Vale",
    "Kite & Ember",
    "Lumen Coast",
    "Static Bloom",
    "Paper Satellites",
    "Marrow Street",
    "Velvet Arcade",
    "Northbound Choir",
];

const ALBUM_TITLES: [&str; 8] = [
    "Midnight Atlas",
    "Glass Harbour",
    "Slow Satellites",
    "Paper Lanterns",
    "Golden Static",
    "Low Tide Radio",
    "Neon Orchard",
    "Signal Fires",
];

const ADJECTIVES: [&str; 8] =
    ["Silver", "Quiet", "Electric", "Distant", "Golden", "Hollow", "Bright", "Wandering"];

const NOUNS: [&str; 8] =
    ["Horizons", "Signals", "Garden", "Highway", "Echoes", "Daylight", "Current", "Afterglow"];

const GENRES: [&str; 6] = ["Chill", "Focus", "Workout", "Commute", "Party", "Sleep"];

/// Deterministic FNV-1a seed for generated artwork.
fn seed_for(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Deterministic synthetic play/view count for offline demo tracks.
fn demo_play_count(index: usize, is_video: bool) -> PlayCount {
    let raw = 350_000u64 + ((index as u64 + 1) * 137_654_321) % 2_400_000_000;
    let (short, value) = if raw >= 999_500_000 {
        let scaled = (raw as f64 / 100_000_000.0).round() / 10.0;
        let text = if scaled.fract() == 0.0 {
            format!("{}B", scaled as u64)
        } else {
            format!("{scaled:.1}B")
        };
        (text, (scaled * 1_000_000_000.0).round() as u64)
    } else if raw >= 999_500 {
        let scaled = if raw >= 10_000_000 {
            (raw as f64 / 1_000_000.0).round()
        } else {
            (raw as f64 / 100_000.0).round() / 10.0
        };
        let text = if scaled.fract() == 0.0 {
            format!("{}M", scaled as u64)
        } else {
            format!("{scaled:.1}M")
        };
        (text, (scaled * 1_000_000.0).round() as u64)
    } else {
        let scaled = (raw as f64 / 1_000.0).round();
        (format!("{}K", scaled as u64), (scaled * 1_000.0) as u64)
    };
    let noun = if is_video { "views" } else { "plays" };
    PlayCount::new(format!("{short} {noun}"), Some(value))
}

#[derive(Clone)]
struct DemoTrack {
    video_id: String,
    title: String,
    artist_id: String,
    artist_name: String,
    album_id: String,
    album_title: String,
    duration_secs: u32,
    explicit: bool,
    is_video: bool,
    artwork: Artwork,
    play_count: PlayCount,
}

#[derive(Clone)]
struct DemoAlbum {
    id: String,
    title: String,
    artist_id: String,
    artist_name: String,
    year: u32,
    description: String,
    artwork: Artwork,
    track_ids: Vec<String>,
}

#[derive(Clone)]
struct DemoArtist {
    id: String,
    name: String,
    description: String,
    subscribers: String,
    artwork: Artwork,
    album_ids: Vec<String>,
    related_ids: Vec<String>,
}

#[derive(Clone)]
struct DemoPlaylistEntry {
    video_id: String,
    set_video_id: String,
}

#[derive(Clone)]
struct DemoPlaylist {
    id: String,
    title: String,
    description: String,
    author: String,
    privacy: PlaylistPrivacy,
    artwork: Option<Artwork>,
    entries: Vec<DemoPlaylistEntry>,
    editable: bool,
}

struct DemoState {
    account: AccountState,
    tracks: Vec<DemoTrack>,
    track_index: HashMap<String, usize>,
    albums: Vec<DemoAlbum>,
    artists: Vec<DemoArtist>,
    playlists: Vec<DemoPlaylist>,
    /// Community playlists returned by the community-playlists search filter.
    community_playlists: Vec<DemoPlaylist>,
    track_likes: HashMap<String, LikeState>,
    album_likes: HashMap<String, LikeState>,
    playlist_likes: HashMap<String, LikeState>,
    library_videos: BTreeSet<String>,
    library_albums: BTreeSet<String>,
    library_artists: BTreeSet<String>,
    library_playlists: BTreeSet<String>,
    uploads: Vec<String>,
    history: Vec<String>,
    queue: Vec<String>,
    next_playlist_number: u32,
    /// Counter for deterministic unique per-entry playlist ids.
    next_set_video_number: u64,
    /// Pages of an endless-style radio still served by `queue`; 0 is off.
    radio_pages: usize,
    radio_asked: usize,
}

impl DemoState {
    fn new(account: AccountState) -> Self {
        let mut tracks = Vec::with_capacity(TRACK_COUNT);
        let mut track_index = HashMap::new();
        let mut albums = Vec::new();
        let mut artists = Vec::new();

        for artist_idx in 0..8 {
            let id = format!("UCdemo_{:02}", artist_idx + 1);
            let name = ARTIST_NAMES[artist_idx].to_string();
            let related_ids = vec![
                format!("UCdemo_{:02}", (artist_idx + 1) % 8 + 1),
                format!("UCdemo_{:02}", (artist_idx + 2) % 8 + 1),
            ];
            let album_id = format!("MPREb_demo_{:02}", artist_idx + 1);
            let album_title = ALBUM_TITLES[artist_idx].to_string();
            let mut track_ids = Vec::new();
            for offset in 0..4 {
                let i = artist_idx * 4 + offset;
                let video_id = format!("demo_track_{:02}", i + 1);
                let title = format!("{} {}", ADJECTIVES[i % 8], NOUNS[(i / 8) % 8]);
                let track = DemoTrack {
                    video_id: video_id.clone(),
                    title,
                    artist_id: id.clone(),
                    artist_name: name.clone(),
                    album_id: album_id.clone(),
                    album_title: album_title.clone(),
                    duration_secs: 150 + ((i * 37) % 180) as u32,
                    explicit: i % 9 == 0,
                    is_video: i % 7 == 6,
                    artwork: Artwork::generated(seed_for(&video_id), 256),
                    play_count: demo_play_count(i, i % 7 == 6),
                };
                track_index.insert(video_id.clone(), tracks.len());
                track_ids.push(video_id);
                tracks.push(track);
            }
            let artwork = Artwork::generated(seed_for(&album_id), 512);
            albums.push(DemoAlbum {
                id: album_id.clone(),
                title: album_title,
                artist_id: id.clone(),
                artist_name: name.clone(),
                year: 2018 + artist_idx as u32 % 7,
                description: format!("A demo album by {name}."),
                artwork,
                track_ids: track_ids.clone(),
            });
            artists.push(DemoArtist {
                id,
                name: name.clone(),
                description: format!(
                    "{name} is a fictional artist generated by the offline DemoApi."
                ),
                subscribers: format!("{} subscribers", (artist_idx + 1) * 125_000),
                artwork: Artwork::generated(seed_for(&format!("artist:{artist_idx}")), 512),
                album_ids: vec![album_id],
                related_ids,
            });
        }

        let mut next_set_video_number = 1u64;
        let mut make_entry = |video_id: String| {
            let set_video_id = format!("SETDEMO{:016X}", next_set_video_number);
            next_set_video_number += 1;
            DemoPlaylistEntry { video_id, set_video_id }
        };
        let mut playlist =
            |id: &str, title: &str, description: &str, track_ids: Vec<String>, editable: bool| {
                let entries = track_ids.into_iter().map(&mut make_entry).collect();
                DemoPlaylist {
                    id: id.to_string(),
                    title: title.to_string(),
                    description: description.to_string(),
                    author: "Vyro Demo".to_string(),
                    privacy: PlaylistPrivacy::Public,
                    artwork: Some(Artwork::generated(seed_for(id), 512)),
                    entries,
                    editable,
                }
            };

        let all_ids: Vec<String> = tracks.iter().map(|t| t.video_id.clone()).collect();
        let mut playlists = vec![
            playlist(
                "PLdemo_roadtrip",
                "Road Trip Mix",
                "24 tracks for the open road.",
                all_ids[0..24].to_vec(),
                true,
            ),
            playlist(
                "PLdemo_evening",
                "Evening Wind-Down",
                "Slow songs for the end of the day.",
                all_ids[12..24].to_vec(),
                true,
            ),
            playlist(
                "PLdemo_discover",
                "Discover: Fresh Finds",
                "A read-only demo mix.",
                all_ids[20..32].to_vec(),
                false,
            ),
        ];
        let themes: [(&str, &str, &str); 6] = [
            ("deep focus", "Deep Focus", "deep focus music for long sessions"),
            ("work", "Work Flow", "focus work music without distractions"),
            ("study", "Study Beats", "study beats for reading and revision"),
            ("ambient", "Ambient Work", "ambient focus music for calm concentration"),
            ("instrumental", "Instrumental Focus", "instrumental focus music for deep work"),
            ("coding", "Coding Session", "coding music for programming flow"),
        ];
        let mut community_playlists = Vec::new();
        for (theme_index, (key, heading, description)) in themes.iter().enumerate() {
            for variant in 0..3 {
                let id = format!("PLdemo_community_{theme_index}_{variant}");
                let title = format!("{heading} {}", variant + 1);
                let start = (theme_index * 3 + variant) % 8;
                let count = 24 + variant * 12 + theme_index * 3;
                let ids: Vec<String> =
                    (0..count).map(|i| all_ids[(start + i) % all_ids.len()].clone()).collect();
                let mut entry =
                    playlist(&id, &title, &format!("{description} · {key}"), ids, false);
                entry.author = "Community".to_owned();
                community_playlists.push(entry);
            }
        }

        // Synthetic Recaps: no cover, so the UI draws its own fallback covers.
        for (id, title, range) in [
            ("PLrecap_2026", "2026 Recap", 0..12),
            ("PLrecap_sep_nov", "September-November Recap", 4..16),
            ("PLrecap_jun_aug", "June-August Recap '26", 8..20),
        ] {
            playlists.push(DemoPlaylist {
                id: id.to_owned(),
                title: title.to_owned(),
                description: format!("{title}: synthetic demo recap playlist."),
                author: "Made for Demo Listener".to_owned(),
                privacy: PlaylistPrivacy::Public,
                artwork: None,
                entries: all_ids[range].iter().cloned().map(&mut make_entry).collect(),
                editable: false,
            });
        }

        let mut track_likes = HashMap::new();
        for (idx, id) in all_ids.iter().enumerate() {
            if idx < 4 {
                track_likes.insert(id.clone(), LikeState::Liked);
            } else if idx == 5 {
                track_likes.insert(id.clone(), LikeState::Disliked);
            }
        }
        let mut album_likes = HashMap::new();
        album_likes.insert(albums[0].id.clone(), LikeState::Liked);
        let mut playlist_likes = HashMap::new();
        playlist_likes.insert("PLdemo_roadtrip".to_string(), LikeState::Liked);

        let library_videos: BTreeSet<String> = all_ids[0..20].iter().cloned().collect();
        let library_albums: BTreeSet<String> =
            albums.iter().take(6).map(|a| a.id.clone()).collect();
        let library_artists: BTreeSet<String> =
            artists.iter().take(6).map(|a| a.id.clone()).collect();
        let library_playlists: BTreeSet<String> = playlists.iter().map(|p| p.id.clone()).collect();
        let uploads: Vec<String> = all_ids[28..32].to_vec();
        let history: Vec<String> = all_ids[0..12].iter().rev().cloned().collect();
        let queue: Vec<String> = all_ids[0..16].to_vec();

        Self {
            account,
            tracks,
            track_index,
            albums,
            artists,
            playlists,
            community_playlists,
            track_likes,
            album_likes,
            playlist_likes,
            library_videos,
            library_albums,
            library_artists,
            library_playlists,
            uploads,
            history,
            queue,
            next_playlist_number: 1,
            next_set_video_number,
            radio_pages: 0,
            radio_asked: 0,
        }
    }

    fn require_signed_in(&self) -> Result<(), ApiError> {
        match &self.account {
            AccountState::SignedIn(_) => Ok(()),
            AccountState::SignedOut => Err(ApiError::NotSignedIn),
            AccountState::Expired => Err(ApiError::SessionExpired),
        }
    }

    fn track_model(&self, track: &DemoTrack) -> Track {
        let like = self.track_likes.get(&track.video_id).copied().unwrap_or_default();
        Track {
            video_id: track.video_id.clone(),
            title: track.title.clone(),
            artists: vec![ArtistRef {
                id: Some(track.artist_id.clone()),
                name: track.artist_name.clone(),
            }],
            album: Some(AlbumRef {
                id: Some(track.album_id.clone()),
                title: track.album_title.clone(),
            }),
            duration_secs: Some(track.duration_secs),
            artwork: Some(track.artwork.clone()),
            explicit: track.explicit,
            is_video: track.is_video,
            like,
            in_library: self.library_videos.contains(&track.video_id),
            set_video_id: None,
            play_count: Some(track.play_count.clone()),
        }
    }

    fn find_track(&self, video_id: &str) -> Option<&DemoTrack> {
        self.track_index.get(video_id).map(|idx| &self.tracks[*idx])
    }

    fn find_album(&self, album_id: &str) -> Option<&DemoAlbum> {
        self.albums.iter().find(|album| album.id == album_id)
    }

    fn find_artist(&self, artist_id: &str) -> Option<&DemoArtist> {
        self.artists.iter().find(|artist| artist.id == artist_id)
    }

    fn find_playlist(&self, playlist_id: &str) -> Option<&DemoPlaylist> {
        let id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        self.playlists
            .iter()
            .chain(self.community_playlists.iter())
            .find(|playlist| playlist.id == id)
    }

    fn find_playlist_index(&self, playlist_id: &str) -> Option<usize> {
        let id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        self.playlists.iter().position(|playlist| playlist.id == id)
    }

    fn next_set_video_id(&mut self, video_id: &str) -> String {
        let id = format!("SETDEMO{:016X}", self.next_set_video_number);
        self.next_set_video_number += 1;
        let _ = video_id;
        id
    }

    fn track_to_media(&self, track: &DemoTrack) -> MediaItem {
        MediaItem {
            id: track.video_id.clone(),
            title: track.title.clone(),
            subtitle: track.artist_name.clone(),
            kind: if track.is_video { ItemKind::Video } else { ItemKind::Song },
            artwork: Some(track.artwork.clone()),
            duration_secs: Some(track.duration_secs),
            video_id: Some(track.video_id.clone()),
            browse_id: None,
            playlist_id: None,
            explicit: track.explicit,
            play_count: Some(track.play_count.clone()),
        }
    }

    fn album_to_media(album: &DemoAlbum) -> MediaItem {
        MediaItem {
            id: album.id.clone(),
            title: album.title.clone(),
            subtitle: album.artist_name.clone(),
            kind: ItemKind::Album,
            artwork: Some(album.artwork.clone()),
            duration_secs: None,
            // As real album cards do: the video its play button starts.
            video_id: album.track_ids.first().cloned(),
            browse_id: Some(album.id.clone()),
            playlist_id: None,
            explicit: false,
            play_count: None,
        }
    }

    fn artist_to_media(artist: &DemoArtist) -> MediaItem {
        MediaItem {
            id: artist.id.clone(),
            title: artist.name.clone(),
            subtitle: "Artist".to_string(),
            kind: ItemKind::Artist,
            artwork: Some(artist.artwork.clone()),
            duration_secs: None,
            video_id: None,
            browse_id: Some(artist.id.clone()),
            playlist_id: None,
            explicit: false,
            play_count: None,
        }
    }

    fn playlist_to_media(&self, playlist: &DemoPlaylist, kind: ItemKind) -> MediaItem {
        let label = match kind {
            ItemKind::Mix => "Mix",
            _ => "Playlist",
        };
        let subtitle = if playlist.id.starts_with("PLrecap") {
            format!("{label} • {} • {} songs", playlist.author, playlist.entries.len())
        } else {
            format!("{label} • {} songs", playlist.entries.len())
        };
        let artwork = match &playlist.artwork {
            Some(artwork) => Some(artwork.clone()),
            None => Some(Artwork::fallback(CoverFallback::new(&playlist.id, &playlist.title))),
        };
        MediaItem {
            id: playlist.id.clone(),
            title: playlist.title.clone(),
            subtitle,
            kind,
            artwork,
            duration_secs: None,
            video_id: None,
            browse_id: None,
            playlist_id: Some(playlist.id.clone()),
            explicit: false,
            play_count: None,
        }
    }

    fn home_shelves(&self) -> Vec<Shelf> {
        let quick_picks: Vec<MediaItem> =
            self.tracks.iter().take(8).map(|t| self.track_to_media(t)).collect();
        let mixes: Vec<MediaItem> =
            self.playlists.iter().map(|p| self.playlist_to_media(p, ItemKind::Mix)).collect();
        let new_releases: Vec<MediaItem> = self.albums.iter().map(Self::album_to_media).collect();
        let artists: Vec<MediaItem> =
            self.artists.iter().take(6).map(Self::artist_to_media).collect();
        let genres: Vec<MediaItem> = GENRES
            .iter()
            .map(|genre| MediaItem {
                id: format!("genre:{}", genre.to_lowercase()),
                title: (*genre).to_string(),
                subtitle: "Mood & genre".to_string(),
                kind: ItemKind::Category,
                artwork: Some(Artwork::generated(seed_for(genre), 256)),
                duration_secs: None,
                video_id: None,
                browse_id: None,
                playlist_id: None,
                explicit: false,
                play_count: None,
            })
            .collect();
        let recaps: Vec<MediaItem> = self
            .playlists
            .iter()
            .filter(|playlist| playlist.id.starts_with("PLrecap"))
            .map(|playlist| self.playlist_to_media(playlist, ItemKind::Playlist))
            .collect();
        let listen_again: Vec<MediaItem> = self
            .albums
            .iter()
            .skip(4)
            .take(2)
            .map(Self::album_to_media)
            .chain(
                self.playlists
                    .iter()
                    .take(2)
                    .map(|p| self.playlist_to_media(p, ItemKind::Playlist)),
            )
            .collect();

        vec![
            Shelf {
                title: "Quick picks".to_string(),
                subtitle: Some("Songs chosen for this demo".to_string()),
                items: quick_picks,
                continuation: None,
            },
            Shelf {
                title: "Recaps".to_string(),
                subtitle: None,
                items: recaps,
                continuation: None,
            },
            Shelf {
                title: "Made for you".to_string(),
                subtitle: None,
                items: mixes,
                continuation: None,
            },
            Shelf {
                title: "New releases".to_string(),
                subtitle: None,
                items: new_releases,
                continuation: None,
            },
            Shelf {
                title: "Artists for you".to_string(),
                subtitle: None,
                items: artists,
                continuation: None,
            },
            Shelf {
                title: "Moods & genres".to_string(),
                subtitle: None,
                items: genres,
                continuation: None,
            },
            Shelf {
                title: "Listen again".to_string(),
                subtitle: None,
                items: listen_again,
                continuation: None,
            },
        ]
    }

    fn explore_page(&self) -> ExplorePage {
        let navigation = vec![
            ExploreLink {
                title: "New releases".to_owned(),
                browse_id: "FEmusic_new_releases".to_owned(),
                params: None,
                color: None,
            },
            ExploreLink {
                title: "Charts".to_owned(),
                browse_id: "FEmusic_charts".to_owned(),
                params: Some("sgYPRkVtdXNpY19leHBsb3Jl".to_owned()),
                color: None,
            },
            ExploreLink {
                title: "Moods & genres".to_owned(),
                browse_id: "FEmusic_moods_and_genres".to_owned(),
                params: None,
                color: None,
            },
        ];
        let categories = GENRES
            .iter()
            .enumerate()
            .map(|(index, genre)| ExploreLink {
                title: (*genre).to_owned(),
                browse_id: "FEmusic_moods_and_genres_category".to_owned(),
                params: Some(format!("demo_{}", genre.to_lowercase())),
                color: Some(0xFF44_0000u32.wrapping_add(index as u32 * 0x0011_2233)),
            })
            .collect();
        let new_releases: Vec<MediaItem> =
            self.albums.iter().take(8).map(Self::album_to_media).collect();
        let trending: Vec<MediaItem> =
            self.tracks.iter().take(8).map(|track| self.track_to_media(track)).collect();
        let videos: Vec<MediaItem> = self
            .playlists
            .iter()
            .take(8)
            .map(|p| self.playlist_to_media(p, ItemKind::Mix))
            .collect();
        ExplorePage {
            title: "Explore".to_owned(),
            navigation,
            categories,
            shelves: vec![
                Shelf {
                    title: "New albums & singles".to_owned(),
                    subtitle: None,
                    items: new_releases,
                    continuation: None,
                },
                Shelf {
                    title: "Trending".to_owned(),
                    subtitle: None,
                    items: trending,
                    continuation: None,
                },
                Shelf {
                    title: "New music videos".to_owned(),
                    subtitle: None,
                    items: videos,
                    continuation: None,
                },
            ],
            continuation: None,
        }
    }

    fn explore_detail_page(&self, browse_id: &str) -> ExplorePage {
        let albums: Vec<MediaItem> = self.albums.iter().take(8).map(Self::album_to_media).collect();
        let artists: Vec<MediaItem> =
            self.artists.iter().take(8).map(Self::artist_to_media).collect();
        let playlists: Vec<MediaItem> = self
            .playlists
            .iter()
            .take(8)
            .map(|p| self.playlist_to_media(p, ItemKind::Playlist))
            .collect();
        let mixes: Vec<MediaItem> = self
            .playlists
            .iter()
            .take(8)
            .map(|p| self.playlist_to_media(p, ItemKind::Mix))
            .collect();
        match browse_id {
            "FEmusic_new_releases" => ExplorePage {
                title: "New releases".to_owned(),
                navigation: Vec::new(),
                categories: Vec::new(),
                shelves: vec![
                    Shelf {
                        title: "Albums & singles".to_owned(),
                        subtitle: None,
                        items: albums,
                        continuation: None,
                    },
                    Shelf {
                        title: "Music videos".to_owned(),
                        subtitle: None,
                        items: mixes,
                        continuation: None,
                    },
                ],
                continuation: None,
            },
            "FEmusic_charts" => ExplorePage {
                title: "Charts".to_owned(),
                navigation: Vec::new(),
                categories: Vec::new(),
                shelves: vec![
                    Shelf {
                        title: "Video charts".to_owned(),
                        subtitle: None,
                        items: playlists,
                        continuation: None,
                    },
                    Shelf {
                        title: "Top artists".to_owned(),
                        subtitle: None,
                        items: artists,
                        continuation: None,
                    },
                ],
                continuation: None,
            },
            "FEmusic_moods_and_genres" => ExplorePage {
                title: "Moods & genres".to_owned(),
                navigation: Vec::new(),
                categories: GENRES
                    .iter()
                    .map(|genre| ExploreLink {
                        title: (*genre).to_owned(),
                        browse_id: "FEmusic_moods_and_genres_category".to_owned(),
                        params: Some(format!("demo_{}", genre.to_lowercase())),
                        color: Some(0xFF44_3344),
                    })
                    .collect(),
                shelves: Vec::new(),
                continuation: None,
            },
            "FEmusic_moods_and_genres_category" => ExplorePage {
                title: "Moods & genres".to_owned(),
                navigation: Vec::new(),
                categories: Vec::new(),
                shelves: vec![
                    Shelf {
                        title: "Unwind + explore".to_owned(),
                        subtitle: None,
                        items: mixes,
                        continuation: None,
                    },
                    Shelf {
                        title: "Chilled".to_owned(),
                        subtitle: None,
                        items: playlists,
                        continuation: None,
                    },
                ],
                continuation: None,
            },
            _ => ExplorePage {
                title: "Explore".to_owned(),
                navigation: Vec::new(),
                categories: Vec::new(),
                shelves: Vec::new(),
                continuation: None,
            },
        }
    }

    fn charts_shelves(&self) -> Vec<Shelf> {
        let top_songs: Vec<MediaItem> =
            self.tracks.iter().take(4).map(|track| self.track_to_media(track)).collect();
        let trending: Vec<MediaItem> =
            self.tracks.iter().skip(4).take(4).map(|track| self.track_to_media(track)).collect();
        vec![
            Shelf {
                title: "Top songs".to_string(),
                subtitle: None,
                items: top_songs,
                continuation: None,
            },
            Shelf {
                title: "Trending".to_string(),
                subtitle: None,
                items: trending,
                continuation: None,
            },
        ]
    }

    fn related_items(&self, video_id: &str) -> Result<Vec<MediaItem>, ApiError> {
        let Some(&seed_idx) = self.track_index.get(video_id) else {
            return Err(ApiError::NotFound(format!("track {video_id}")));
        };
        let total = self.tracks.len();
        let mut items = Vec::new();
        for offset in 1..total {
            if items.len() == 4 {
                break;
            }
            let track = &self.tracks[(seed_idx + offset) % total];
            if track.video_id == video_id || track.is_video {
                continue;
            }
            items.push(self.track_to_media(track));
        }
        Ok(items)
    }

    fn home_page(&self, page: Option<PageToken>) -> Result<HomePage, ApiError> {
        let shelves = self.home_shelves();
        let (start, end, next) = page_bounds(shelves.len(), page, "home", HOME_PAGE_SIZE)?;
        Ok(HomePage { shelves: shelves[start..end].to_vec(), continuation: next })
    }

    fn search_page(
        &self,
        query: &str,
        filter: SearchFilter,
        page: Option<PageToken>,
    ) -> Result<SearchPage, ApiError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err(ApiError::InvalidArgument("search query is empty".to_string()));
        }
        let needle = trimmed.to_lowercase();
        let matches = |haystack: &str| haystack.to_lowercase().contains(&needle);
        let mut items = Vec::new();

        if matches!(filter, SearchFilter::All | SearchFilter::Songs | SearchFilter::Videos) {
            for track in &self.tracks {
                if filter == SearchFilter::Songs && track.is_video {
                    continue;
                }
                if filter == SearchFilter::Videos && !track.is_video {
                    continue;
                }
                if matches(&track.title)
                    || matches(&track.artist_name)
                    || matches(&track.album_title)
                {
                    items.push(self.track_to_media(track));
                }
            }
        }
        if matches!(filter, SearchFilter::All | SearchFilter::Albums) {
            for album in &self.albums {
                if matches(&album.title) || matches(&album.artist_name) {
                    items.push(Self::album_to_media(album));
                }
            }
        }
        if matches!(filter, SearchFilter::All | SearchFilter::Artists) {
            for artist in &self.artists {
                if matches(&artist.name) {
                    items.push(Self::artist_to_media(artist));
                }
            }
        }
        if matches!(
            filter,
            SearchFilter::All | SearchFilter::Playlists | SearchFilter::CommunityPlaylists
        ) {
            let source = if filter == SearchFilter::CommunityPlaylists {
                &self.community_playlists
            } else {
                &self.playlists
            };
            for playlist in source {
                if matches(&playlist.title)
                    || matches(&playlist.description)
                    || matches(&playlist.author)
                {
                    items.push(self.playlist_to_media(playlist, ItemKind::Playlist));
                }
            }
        }

        let (start, end, next) = page_bounds(items.len(), page, "search", SEARCH_PAGE_SIZE)?;
        let page_items = items[start..end].to_vec();
        let shelves = if page_items.is_empty() {
            Vec::new()
        } else {
            let title = match filter {
                SearchFilter::All => "Top results",
                SearchFilter::Songs => "Songs",
                SearchFilter::Videos => "Videos",
                SearchFilter::Albums => "Albums",
                SearchFilter::Artists => "Artists",
                SearchFilter::Playlists => "Playlists",
                SearchFilter::CommunityPlaylists => "Community playlists",
                SearchFilter::Podcasts => "Podcasts",
                SearchFilter::Episodes => "Episodes",
            };
            vec![Shelf {
                title: title.to_string(),
                subtitle: None,
                items: page_items,
                continuation: next.clone(),
            }]
        };
        Ok(SearchPage { query: trimmed.to_string(), filter, shelves, continuation: next })
    }

    fn artist_page(&self, artist_id: &str) -> Result<ArtistPage, ApiError> {
        let artist = self
            .find_artist(artist_id)
            .ok_or_else(|| ApiError::NotFound(format!("artist {artist_id}")))?;
        let top_tracks: Vec<Track> = self
            .tracks
            .iter()
            .filter(|track| track.artist_id == artist.id)
            .map(|track| self.track_model(track))
            .collect();
        let albums: Vec<MediaItem> = artist
            .album_ids
            .iter()
            .filter_map(|id| self.find_album(id))
            .map(Self::album_to_media)
            .collect();
        let related: Vec<MediaItem> = artist
            .related_ids
            .iter()
            .filter_map(|id| self.find_artist(id))
            .map(Self::artist_to_media)
            .collect();
        Ok(ArtistPage {
            id: artist.id.clone(),
            name: artist.name.clone(),
            description: Some(artist.description.clone()),
            artwork: Some(artist.artwork.clone()),
            subscribers: Some(artist.subscribers.clone()),
            top_tracks,
            albums,
            singles: Vec::new(),
            related,
            continuation: None,
        })
    }

    fn album_page(&self, album_id: &str) -> Result<AlbumPage, ApiError> {
        let album = self
            .find_album(album_id)
            .ok_or_else(|| ApiError::NotFound(format!("album {album_id}")))?;
        let tracks: Vec<Track> = album
            .track_ids
            .iter()
            .filter_map(|id| self.find_track(id))
            .map(|track| self.track_model(track))
            .collect();
        let duration_secs =
            tracks.iter().map(|track| track.duration_secs.unwrap_or(0)).sum::<u32>();
        Ok(AlbumPage {
            id: album.id.clone(),
            title: album.title.clone(),
            artists: vec![ArtistRef {
                id: Some(album.artist_id.clone()),
                name: album.artist_name.clone(),
            }],
            year: Some(album.year),
            description: Some(album.description.clone()),
            artwork: Some(album.artwork.clone()),
            track_count: album.track_ids.len() as u32,
            duration_secs,
            like: self.album_likes.get(&album.id).copied().unwrap_or_default(),
            in_library: self.library_albums.contains(&album.id),
            tracks,
            continuation: None,
            play_count: None,
        })
    }

    fn playlist_page(
        &self,
        playlist_id: &str,
        page: Option<PageToken>,
    ) -> Result<PlaylistPage, ApiError> {
        let playlist = self
            .find_playlist(playlist_id)
            .ok_or_else(|| ApiError::NotFound(format!("playlist {playlist_id}")))?;
        let tag = format!("playlist:{}", playlist.id);
        let (start, end, next) =
            page_bounds(playlist.entries.len(), page, &tag, PLAYLIST_PAGE_SIZE)?;
        let tracks: Vec<Track> = playlist.entries[start..end]
            .iter()
            .filter_map(|entry| {
                let mut track = self.track_model(self.find_track(&entry.video_id)?);
                track.set_video_id = Some(entry.set_video_id.clone());
                Some(track)
            })
            .collect();
        let duration_secs = playlist
            .entries
            .iter()
            .filter_map(|entry| self.find_track(&entry.video_id))
            .map(|track| track.duration_secs)
            .sum();
        let artwork = match &playlist.artwork {
            Some(artwork) => Some(artwork.clone()),
            None => Some(Artwork::fallback(CoverFallback::new(&playlist.id, &playlist.title))),
        };
        Ok(PlaylistPage {
            id: playlist.id.clone(),
            title: playlist.title.clone(),
            description: Some(playlist.description.clone()),
            author: Some(playlist.author.clone()),
            artwork,
            track_count: playlist.entries.len() as u32,
            duration_secs,
            like: self.playlist_likes.get(&playlist.id).copied().unwrap_or_default(),
            in_library: self.library_playlists.contains(&playlist.id),
            editable: playlist.editable,
            tracks,
            continuation: next,
            podcast: None,
            play_count: None,
            recommendations: Vec::new(),
        })
    }

    fn library_page(
        &self,
        section: LibrarySection,
        page: Option<PageToken>,
    ) -> Result<LibraryPage, ApiError> {
        self.require_signed_in()?;
        let tag = match section {
            LibrarySection::Songs => "library:songs",
            LibrarySection::Albums => "library:albums",
            LibrarySection::Artists => "library:artists",
            LibrarySection::Playlists => "library:playlists",
            LibrarySection::Uploads => "library:uploads",
            LibrarySection::Podcasts => "library:podcasts",
        };
        match section {
            LibrarySection::Songs | LibrarySection::Uploads => {
                let ids: Vec<String> = if section == LibrarySection::Songs {
                    self.tracks
                        .iter()
                        .map(|t| t.video_id.clone())
                        .filter(|id| self.library_videos.contains(id))
                        .collect()
                } else {
                    self.uploads.clone()
                };
                let (start, end, next) = page_bounds(ids.len(), page, tag, LIBRARY_PAGE_SIZE)?;
                let tracks: Vec<Track> = ids[start..end]
                    .iter()
                    .filter_map(|id| self.find_track(id))
                    .map(|track| self.track_model(track))
                    .collect();
                Ok(LibraryPage { section, items: Vec::new(), tracks, continuation: next })
            }
            LibrarySection::Albums => {
                let items: Vec<MediaItem> = self
                    .albums
                    .iter()
                    .filter(|album| self.library_albums.contains(&album.id))
                    .map(Self::album_to_media)
                    .collect();
                let (start, end, next) = page_bounds(items.len(), page, tag, LIBRARY_PAGE_SIZE)?;
                Ok(LibraryPage {
                    section,
                    items: items[start..end].to_vec(),
                    tracks: Vec::new(),
                    continuation: next,
                })
            }
            LibrarySection::Artists => {
                let items: Vec<MediaItem> = self
                    .artists
                    .iter()
                    .filter(|artist| self.library_artists.contains(&artist.id))
                    .map(Self::artist_to_media)
                    .collect();
                let (start, end, next) = page_bounds(items.len(), page, tag, LIBRARY_PAGE_SIZE)?;
                Ok(LibraryPage {
                    section,
                    items: items[start..end].to_vec(),
                    tracks: Vec::new(),
                    continuation: next,
                })
            }
            LibrarySection::Playlists => {
                let items: Vec<MediaItem> = self
                    .playlists
                    .iter()
                    .filter(|playlist| self.library_playlists.contains(&playlist.id))
                    .map(|playlist| self.playlist_to_media(playlist, ItemKind::Playlist))
                    .collect();
                let (start, end, next) = page_bounds(items.len(), page, tag, LIBRARY_PAGE_SIZE)?;
                Ok(LibraryPage {
                    section,
                    items: items[start..end].to_vec(),
                    tracks: Vec::new(),
                    continuation: next,
                })
            }
            LibrarySection::Podcasts => Ok(LibraryPage {
                section,
                items: Vec::new(),
                tracks: Vec::new(),
                continuation: None,
            }),
        }
    }

    fn history_page(&self, page: Option<PageToken>) -> Result<HistoryPage, ApiError> {
        self.require_signed_in()?;
        let labels = ["Today", "Yesterday", "Earlier this week", "This month"];
        let groups: Vec<HistoryGroup> = self
            .history
            .chunks(3)
            .enumerate()
            .map(|(idx, chunk)| HistoryGroup {
                title: labels
                    .get(idx)
                    .map(|label| (*label).to_string())
                    .unwrap_or_else(|| format!("Earlier {}", idx + 1)),
                tracks: chunk
                    .iter()
                    .filter_map(|id| self.find_track(id))
                    .map(|track| self.track_model(track))
                    .collect(),
            })
            .collect();
        let (start, end, next) = page_bounds(groups.len(), page, "history", HISTORY_PAGE_SIZE)?;
        Ok(HistoryPage { groups: groups[start..end].to_vec(), continuation: next })
    }

    /// Page `n` of the test radio: one song, and a cursor until the last one.
    fn radio_page(&mut self, video_id: Option<&str>, page: Option<PageToken>) -> QueuePage {
        self.radio_asked += 1;
        let n: usize = page
            .as_ref()
            .and_then(|page| page.as_str().strip_prefix("radio:"))
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        let song = |id: String| {
            let mut track = self.track_model(&self.tracks[n % self.tracks.len()]);
            track.video_id = id;
            track
        };
        let next_id = if n == 0 { "b".to_string() } else { format!("radio_{n}") };
        QueuePage {
            current: video_id.map(|id| song(id.to_string())),
            up_next: vec![QueueEntry { track: song(next_id), selected: false, source: None }],
            continuation: (n + 1 < self.radio_pages)
                .then(|| PageToken::new(format!("radio:{}", n + 1))),
            album_versions: Vec::new(),
            own_uploads: Vec::new(),
            episodes: Vec::new(),
            recommendations: Vec::new(),
        }
    }

    fn queue_page(
        &self,
        video_id: Option<&str>,
        playlist_id: Option<&str>,
        page: Option<PageToken>,
    ) -> Result<QueuePage, ApiError> {
        let base_ids: Vec<String> = match playlist_id {
            Some(id) => {
                let playlist = self
                    .find_playlist(id)
                    .ok_or_else(|| ApiError::NotFound(format!("playlist {id}")))?;
                playlist.entries.iter().map(|entry| entry.video_id.clone()).collect()
            }
            None => self.queue.clone(),
        };
        let (current_id, up_next_ids): (Option<String>, Vec<String>) = match video_id {
            Some(id) => {
                if self.find_track(id).is_none() {
                    return Err(ApiError::NotFound(format!("track {id}")));
                }
                let rest = base_ids.into_iter().filter(|queued| queued != id).collect();
                (Some(id.to_string()), rest)
            }
            None => {
                let mut iter = base_ids.into_iter();
                let current = iter.next();
                (current, iter.collect())
            }
        };
        let (start, end, next) = page_bounds(up_next_ids.len(), page, "queue", QUEUE_PAGE_SIZE)?;
        let current = current_id
            .as_deref()
            .and_then(|id| self.find_track(id))
            .map(|track| self.track_model(track));
        let up_next: Vec<QueueEntry> = up_next_ids[start..end]
            .iter()
            .filter_map(|id| self.find_track(id))
            .map(|track| QueueEntry {
                track: self.track_model(track),
                selected: false,
                source: Some("Demo queue".to_string()),
            })
            .collect();
        Ok(QueuePage {
            current,
            up_next,
            continuation: next,
            album_versions: Vec::new(),
            own_uploads: Vec::new(),
            episodes: Vec::new(),
            recommendations: Vec::new(),
        })
    }

    fn lyrics_link(&self, video_id: &str) -> Result<Option<LyricsLink>, ApiError> {
        let idx = *self
            .track_index
            .get(video_id)
            .ok_or_else(|| ApiError::NotFound(format!("track {video_id}")))?;
        let track = &self.tracks[idx];
        if idx % 7 == 0 {
            return Ok(None);
        }
        Ok(Some(LyricsLink {
            video_id: track.video_id.clone(),
            browse_id: format!("MPLYt_{}", track.video_id),
            title: Some(format!("Lyrics: {}", track.title)),
        }))
    }

    fn mutate_like(&mut self, target: &LikeTarget, state: LikeState) -> Result<(), ApiError> {
        if state == LikeState::Unknown {
            return Err(ApiError::InvalidArgument("unknown rating".into()));
        }
        match target {
            LikeTarget::Track { video_id } => {
                if self.find_track(video_id).is_none() {
                    return Err(ApiError::NotFound(format!("track {video_id}")));
                }
                if state == LikeState::Indifferent {
                    self.track_likes.remove(video_id);
                } else {
                    self.track_likes.insert(video_id.clone(), state);
                }
            }
            LikeTarget::Album { browse_id } => {
                if self.find_album(browse_id).is_none() {
                    return Err(ApiError::NotFound(format!("album {browse_id}")));
                }
                if state == LikeState::Indifferent {
                    self.album_likes.remove(browse_id);
                } else {
                    self.album_likes.insert(browse_id.clone(), state);
                }
            }
            LikeTarget::Playlist { playlist_id } => {
                if self.find_playlist(playlist_id).is_none() {
                    return Err(ApiError::NotFound(format!("playlist {playlist_id}")));
                }
                if state == LikeState::Indifferent {
                    self.playlist_likes.remove(playlist_id);
                } else {
                    self.playlist_likes.insert(playlist_id.clone(), state);
                }
            }
        }
        Ok(())
    }

    fn mutate_edit_playlist(
        &mut self,
        playlist_id: &str,
        edit: &PlaylistEdit,
    ) -> Result<(), ApiError> {
        let index = self
            .find_playlist_index(playlist_id)
            .ok_or_else(|| ApiError::NotFound(format!("playlist {playlist_id}")))?;
        if !self.playlists[index].editable {
            return Err(ApiError::InvalidArgument(format!("playlist {playlist_id} is read-only")));
        }
        match edit {
            PlaylistEdit::AddVideo { video_id, dedupe } => {
                if self.find_track(video_id).is_none() {
                    return Err(ApiError::NotFound(format!("track {video_id}")));
                }
                if *dedupe
                    && self.playlists[index].entries.iter().any(|entry| entry.video_id == *video_id)
                {
                    return Ok(());
                }
                let set_video_id = self.next_set_video_id(video_id);
                self.playlists[index]
                    .entries
                    .push(DemoPlaylistEntry { video_id: video_id.clone(), set_video_id });
            }
            PlaylistEdit::RemoveVideo { video_id, set_video_id } => {
                if self.find_track(video_id).is_none() {
                    return Err(ApiError::NotFound(format!("track {video_id}")));
                }
                let set_video_id = set_video_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        ApiError::InvalidArgument("playlist entry set id is missing".to_string())
                    })?;
                let entries = &mut self.playlists[index].entries;
                let Some(position) =
                    entries.iter().position(|entry| entry.set_video_id == set_video_id)
                else {
                    return Err(ApiError::InvalidArgument(
                        "playlist entry is not in the playlist".to_string(),
                    ));
                };
                if entries[position].video_id != *video_id {
                    return Err(ApiError::InvalidArgument(
                        "playlist entry does not match this song".to_string(),
                    ));
                }
                entries.remove(position);
            }
            PlaylistEdit::MoveVideo {
                video_id,
                before_video_id,
                set_video_id,
                before_set_video_id,
            } => {
                if self.find_track(video_id).is_none() {
                    return Err(ApiError::NotFound(format!("track {video_id}")));
                }
                if let Some(before) = before_video_id.as_deref()
                    && before == video_id
                {
                    return Err(ApiError::InvalidArgument(
                        "cannot move a track before itself".to_string(),
                    ));
                }
                let set_video_id = set_video_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        ApiError::InvalidArgument("playlist entry set id is missing".to_string())
                    })?;
                let before_set =
                    before_set_video_id.as_deref().map(str::trim).filter(|id| !id.is_empty());
                if before_video_id.is_some() && before_set.is_none() {
                    return Err(ApiError::InvalidArgument(
                        "before playlist entry set id is missing".to_string(),
                    ));
                }
                if before_set == Some(set_video_id) {
                    return Err(ApiError::InvalidArgument(
                        "cannot move a track before itself".to_string(),
                    ));
                }
                let mut entries = self.playlists[index].entries.clone();
                let Some(position) =
                    entries.iter().position(|entry| entry.set_video_id == set_video_id)
                else {
                    return Err(ApiError::InvalidArgument(
                        "playlist entry is not in the playlist".to_string(),
                    ));
                };
                if entries[position].video_id != *video_id {
                    return Err(ApiError::InvalidArgument(
                        "playlist entry does not match this song".to_string(),
                    ));
                }
                let entry = entries.remove(position);
                match before_set {
                    Some(before) => {
                        let Some(target) = entries.iter().position(|entry| {
                            entry.set_video_id == before
                                && before_video_id.as_deref().is_none_or(|id| entry.video_id == id)
                        }) else {
                            return Err(ApiError::InvalidArgument(
                                "before playlist entry is not in the playlist".to_string(),
                            ));
                        };
                        entries.insert(target, entry);
                    }
                    None => entries.push(entry),
                }
                self.playlists[index].entries = entries;
            }
            PlaylistEdit::UpdateDetails { title, description, privacy } => {
                if let Some(title) = title {
                    let trimmed = title.trim();
                    if trimmed.is_empty() {
                        return Err(ApiError::InvalidArgument(
                            "playlist title is empty".to_string(),
                        ));
                    }
                    self.playlists[index].title = trimmed.to_string();
                }
                if let Some(description) = description {
                    self.playlists[index].description = description.clone();
                }
                if let Some(privacy) = privacy {
                    self.playlists[index].privacy = *privacy;
                }
            }
        }
        Ok(())
    }

    fn mutate_library(&mut self, target: &LibraryTarget, add: bool) -> Result<(), ApiError> {
        match target {
            LibraryTarget::Track { video_id } => {
                if self.find_track(video_id).is_none() {
                    return Err(ApiError::NotFound(format!("track {video_id}")));
                }
                if add {
                    self.library_videos.insert(video_id.clone());
                } else {
                    self.library_videos.remove(video_id);
                }
            }
            LibraryTarget::Album { browse_id } => {
                if self.find_album(browse_id).is_none() {
                    return Err(ApiError::NotFound(format!("album {browse_id}")));
                }
                if add {
                    self.library_albums.insert(browse_id.clone());
                } else {
                    self.library_albums.remove(browse_id);
                }
            }
            LibraryTarget::Artist { channel_id } => {
                if self.find_artist(channel_id).is_none() {
                    return Err(ApiError::NotFound(format!("artist {channel_id}")));
                }
                if add {
                    self.library_artists.insert(channel_id.clone());
                } else {
                    self.library_artists.remove(channel_id);
                }
            }
            LibraryTarget::Playlist { playlist_id } => {
                if self.find_playlist(playlist_id).is_none() {
                    return Err(ApiError::NotFound(format!("playlist {playlist_id}")));
                }
                if add {
                    self.library_playlists.insert(playlist_id.clone());
                } else {
                    self.library_playlists.remove(playlist_id);
                }
            }
        }
        Ok(())
    }
}

/// Splits `[0, len)` into a page of at most `page_size` items and returns the next
/// cursor. Tokens are tagged so a cursor from one surface is rejected by another.
fn page_bounds(
    len: usize,
    token: Option<PageToken>,
    tag: &str,
    page_size: usize,
) -> Result<(usize, usize, Option<PageToken>), ApiError> {
    let offset = match token {
        None => 0,
        Some(token) => {
            let raw = token.as_str();
            let prefix = format!("{tag}:");
            let rest = raw.strip_prefix(&prefix).ok_or_else(|| {
                ApiError::InvalidArgument(format!("page token does not belong to {tag}"))
            })?;
            rest.parse::<usize>()
                .map_err(|_| ApiError::InvalidArgument(format!("malformed page token for {tag}")))?
        }
    };
    if offset > len {
        return Err(ApiError::InvalidArgument(format!("page token is past the end of {tag}")));
    }
    let end = (offset + page_size).min(len);
    let next = if end < len { Some(PageToken::new(format!("{tag}:{end}"))) } else { None };
    Ok((offset, end, next))
}

/// Complete in-memory [`MusicApi`] with synthetic data and generated artwork.
///
/// Clones share the same in-memory state, so a UI and a test handle can observe each
/// other's writes.
#[derive(Clone)]
pub struct DemoApi {
    state: Arc<Mutex<DemoState>>,
}

impl Default for DemoApi {
    fn default() -> Self {
        Self::new()
    }
}

impl DemoApi {
    /// A signed-in demo account with a populated library, history and queue.
    pub fn new() -> Self {
        let profile = AccountProfile {
            name: "Demo Listener".to_string(),
            handle: Some("@demolistener".to_string()),
            channel_id: Some("UCdemo_account".to_string()),
            datasync_id: None,
            avatar: Some(Artwork::generated(seed_for("demo-avatar"), 128)),
            is_premium: true,
            membership_unknown: false,
        };
        Self::with_account_state(AccountState::SignedIn(profile))
    }

    /// A signed-out demo: home/search/browse work, library/history and writes fail
    /// with [`ApiError::NotSignedIn`].
    pub fn signed_out() -> Self {
        Self::with_account_state(AccountState::SignedOut)
    }

    /// A demo whose session was revoked: account-only calls and writes fail with
    /// [`ApiError::SessionExpired`].
    pub fn session_expired() -> Self {
        Self::with_account_state(AccountState::Expired)
    }

    /// Makes `queue` answer as a radio of `pages` pages, for engine tests: the
    /// first page holds song "b", page n holds "radio_n".
    pub fn radio(&self, pages: usize) {
        self.lock().radio_pages = pages;
    }

    /// How many radio pages were asked for.
    pub fn radio_asked(&self) -> usize {
        self.lock().radio_asked
    }

    /// A demo with the given account state.
    pub fn with_account_state(account: AccountState) -> Self {
        Self { state: Arc::new(Mutex::new(DemoState::new(account))) }
    }

    /// Replaces the account state (useful for exercising UI states in a demo run).
    pub fn set_account_state(&self, account: AccountState) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).account = account;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DemoState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl MusicApi for DemoApi {
    fn account<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AccountState, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            Ok(state.account.clone())
        })
    }

    fn explore<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ExplorePage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            Ok(state.explore_page())
        })
    }

    fn explore_detail<'a>(
        &'a self,
        browse_id: &'a str,
        params: Option<&'a str>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ExplorePage, ApiError>> {
        let _ = params;
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            Ok(state.explore_detail_page(browse_id))
        })
    }

    fn charts<'a>(
        &'a self,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Vec<Shelf>, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            Ok(state.charts_shelves())
        })
    }

    fn related<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Vec<MediaItem>, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            state.related_items(video_id)
        })
    }

    fn home<'a>(
        &'a self,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<HomePage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            state.home_page(page)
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
            let state = self.lock();
            cancel.check()?;
            state.search_page(query, filter, page)
        })
    }

    fn artist<'a>(
        &'a self,
        artist_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<ArtistPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            state.artist_page(artist_id)
        })
    }

    fn album<'a>(
        &'a self,
        album_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<AlbumPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            state.album_page(album_id)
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
            let state = self.lock();
            cancel.check()?;
            state.playlist_page(playlist_id, page)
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
            let state = self.lock();
            cancel.check()?;
            state.library_page(section, page)
        })
    }

    fn history<'a>(
        &'a self,
        page: Option<PageToken>,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<HistoryPage, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            state.history_page(page)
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
            let mut state = self.lock();
            cancel.check()?;
            if state.radio_pages > 0 {
                return Ok(state.radio_page(video_id, page));
            }
            state.queue_page(video_id, playlist_id, page)
        })
    }

    fn lyrics_link<'a>(
        &'a self,
        video_id: &'a str,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<Option<LyricsLink>, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let state = self.lock();
            cancel.check()?;
            state.lyrics_link(video_id)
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
            let mut demo = self.lock();
            cancel.check()?;
            demo.require_signed_in()?;
            demo.mutate_like(target, state)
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
            let mut demo = self.lock();
            cancel.check()?;
            demo.require_signed_in()?;
            if demo.find_track(video_id).is_none() {
                return Err(ApiError::NotFound(format!("track {video_id}")));
            }
            let index = demo
                .find_playlist_index(playlist_id)
                .ok_or_else(|| ApiError::NotFound(format!("playlist {playlist_id}")))?;
            if !demo.playlists[index].editable {
                return Err(ApiError::InvalidArgument(format!(
                    "playlist {playlist_id} is read-only"
                )));
            }
            if !demo.playlists[index].entries.iter().any(|entry| entry.video_id == video_id) {
                let set_video_id = demo.next_set_video_id(video_id);
                demo.playlists[index]
                    .entries
                    .push(DemoPlaylistEntry { video_id: video_id.to_string(), set_video_id });
            }
            Ok(())
        })
    }

    fn create_playlist<'a>(
        &'a self,
        request: CreatePlaylistRequest,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<PlaylistSummary, ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let mut demo = self.lock();
            cancel.check()?;
            demo.require_signed_in()?;
            let title = request.title.trim().to_string();
            if title.is_empty() {
                return Err(ApiError::InvalidArgument("playlist title is empty".to_string()));
            }
            for video_id in &request.video_ids {
                if demo.find_track(video_id).is_none() {
                    return Err(ApiError::NotFound(format!("track {video_id}")));
                }
            }
            let id = loop {
                let candidate = format!("PLdemo_user_{}", demo.next_playlist_number);
                demo.next_playlist_number += 1;
                if demo.find_playlist(&candidate).is_none() {
                    break candidate;
                }
            };
            let author = demo
                .account
                .profile()
                .map(|profile| profile.name.clone())
                .unwrap_or_else(|| "Demo Listener".to_string());
            let track_count = request.video_ids.len() as u32;
            let entries = request
                .video_ids
                .iter()
                .map(|video_id| DemoPlaylistEntry {
                    video_id: video_id.clone(),
                    set_video_id: demo.next_set_video_id(video_id),
                })
                .collect();
            demo.playlists.push(DemoPlaylist {
                id: id.clone(),
                title: title.clone(),
                description: request.description,
                author,
                privacy: request.privacy,
                artwork: Some(Artwork::generated(seed_for(&id), 512)),
                entries,
                editable: true,
            });
            demo.library_playlists.insert(id.clone());
            Ok(PlaylistSummary { id, title, privacy: request.privacy, track_count })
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
            let mut demo = self.lock();
            cancel.check()?;
            demo.require_signed_in()?;
            demo.mutate_edit_playlist(playlist_id, &edit)
        })
    }

    fn delete_playlist<'a>(
        &'a self,
        request: DeletePlaylistRequest,
        cancel: &'a Cancellation,
    ) -> ApiFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            cancel.check()?;
            let playlist_id = request.playlist_id;
            let _confirmation: ConfirmDelete = request.confirm;
            let mut demo = self.lock();
            cancel.check()?;
            demo.require_signed_in()?;
            let playlist_id = playlist_id.trim();
            if playlist_id.is_empty() {
                return Err(ApiError::InvalidArgument("playlist id is empty".to_owned()));
            }
            let index = demo
                .find_playlist_index(playlist_id)
                .ok_or_else(|| ApiError::NotFound(format!("playlist {playlist_id}")))?;
            if !demo.playlists[index].editable {
                return Err(ApiError::InvalidArgument(format!(
                    "playlist {playlist_id} is read-only"
                )));
            }
            demo.playlists.remove(index);
            let normalized = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
            demo.library_playlists.remove(normalized);
            demo.playlist_likes.remove(normalized);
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
            let mut demo = self.lock();
            cancel.check()?;
            demo.require_signed_in()?;
            demo.mutate_library(target, add)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::block_on;

    fn demo() -> DemoApi {
        DemoApi::new()
    }

    #[test]
    fn home_is_paginated_with_opaque_continuation() {
        let api = demo();
        let cancel = Cancellation::new();
        let first = block_on(api.home(None, &cancel)).unwrap();
        assert_eq!(first.shelves.len(), HOME_PAGE_SIZE);
        let token = first.continuation.clone().expect("more shelves");
        let second = block_on(api.home(Some(token), &cancel)).unwrap();
        assert_eq!(second.shelves.len(), 7 - HOME_PAGE_SIZE);
        assert!(second.continuation.is_none());

        let wrong = PageToken::new("playlist:x:0");
        assert!(matches!(
            block_on(api.home(Some(wrong), &cancel)),
            Err(ApiError::InvalidArgument(_))
        ));
        let bad = PageToken::new("home:not-a-number");
        assert!(matches!(
            block_on(api.home(Some(bad), &cancel)),
            Err(ApiError::InvalidArgument(_))
        ));
        let past = PageToken::new("home:99");
        assert!(matches!(
            block_on(api.home(Some(past), &cancel)),
            Err(ApiError::InvalidArgument(_))
        ));
    }

    #[test]
    fn charts_and_related_return_playable_demo_items() {
        let api = demo();
        let cancel = Cancellation::new();

        let charts = block_on(api.charts(&cancel)).unwrap();
        assert!(charts.len() >= 2, "at least two chart shelves");
        for shelf in &charts {
            assert!(!shelf.items.is_empty());
            for item in &shelf.items {
                assert!(item.video_id.is_some());
                assert!(item.kind.is_playable());
            }
        }

        let related = block_on(api.related("demo_track_01", &cancel)).unwrap();
        assert!(!related.is_empty());
        assert!(related.len() <= 50);
        assert!(related.iter().all(|item| item.video_id.as_deref() != Some("demo_track_01")));
        assert!(related.iter().all(|item| item.kind.is_playable()));
        assert!(matches!(block_on(api.related("missing", &cancel)), Err(ApiError::NotFound(_))));
    }

    #[test]
    fn demo_data_has_generated_artwork_and_all_page_models() {
        let api = demo();
        let cancel = Cancellation::new();
        let home = block_on(api.home(None, &cancel)).unwrap();
        for shelf in &home.shelves {
            for item in &shelf.items {
                assert!(item.artwork.as_ref().is_some_and(|a| a.generated_seed().is_some()));
            }
        }

        let account = block_on(api.account(&cancel)).unwrap();
        let profile = account.profile().expect("signed in");
        assert_eq!(profile.name, "Demo Listener");

        let artist = block_on(api.artist("UCdemo_01", &cancel)).unwrap();
        assert_eq!(artist.name, "Nova Vale");
        assert_eq!(artist.top_tracks.len(), 4);
        assert_eq!(artist.albums.len(), 1);
        assert_eq!(artist.related.len(), 2);

        let album = block_on(api.album("MPREb_demo_01", &cancel)).unwrap();
        assert_eq!(album.title, "Midnight Atlas");
        assert_eq!(album.tracks.len(), 4);
        assert_eq!(album.track_count, 4);
        assert!(album.in_library);
        assert_eq!(album.like, LikeState::Liked);

        let lyrics = block_on(api.lyrics_link("demo_track_02", &cancel)).unwrap();
        assert!(lyrics.is_some());
        let no_lyrics = block_on(api.lyrics_link("demo_track_01", &cancel)).unwrap();
        assert!(no_lyrics.is_none());
        assert!(matches!(
            block_on(api.lyrics_link("missing", &cancel)),
            Err(ApiError::NotFound(_))
        ));
    }

    #[test]
    fn playlist_and_library_and_history_and_queue_paginate() {
        let api = demo();
        let cancel = Cancellation::new();

        let first = block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).unwrap();
        assert_eq!(first.track_count, 24);
        assert_eq!(first.tracks.len(), PLAYLIST_PAGE_SIZE);
        assert!(first.editable);
        let token = first.continuation.clone().unwrap();
        let second = block_on(api.playlist("PLdemo_roadtrip", Some(token), &cancel)).unwrap();
        assert_eq!(second.tracks.len(), PLAYLIST_PAGE_SIZE);
        let third = block_on(api.playlist("PLdemo_roadtrip", second.continuation.clone(), &cancel))
            .unwrap();
        assert_eq!(third.tracks.len(), 4);
        assert!(third.continuation.is_none());
        assert!(matches!(
            block_on(api.playlist("missing", None, &cancel)),
            Err(ApiError::NotFound(_))
        ));

        let songs = block_on(api.library(LibrarySection::Songs, None, &cancel)).unwrap();
        assert_eq!(songs.tracks.len(), LIBRARY_PAGE_SIZE);
        assert!(songs.items.is_empty());
        assert!(songs.continuation.is_some());
        let uploads = block_on(api.library(LibrarySection::Uploads, None, &cancel)).unwrap();
        assert_eq!(uploads.tracks.len(), 4);
        assert!(uploads.continuation.is_none());
        let albums = block_on(api.library(LibrarySection::Albums, None, &cancel)).unwrap();
        assert_eq!(albums.items.len(), 6);
        assert!(albums.tracks.is_empty());
        let artists = block_on(api.library(LibrarySection::Artists, None, &cancel)).unwrap();
        assert_eq!(artists.items.len(), 6);
        let playlists = block_on(api.library(LibrarySection::Playlists, None, &cancel)).unwrap();
        assert_eq!(playlists.items.len(), 6);
        let podcasts = block_on(api.library(LibrarySection::Podcasts, None, &cancel)).unwrap();
        assert!(podcasts.items.is_empty());

        let history = block_on(api.history(None, &cancel)).unwrap();
        assert_eq!(history.groups.len(), HISTORY_PAGE_SIZE);
        assert_eq!(history.groups[0].title, "Today");
        assert!(history.continuation.is_some());

        let queue = block_on(api.queue(None, None, None, &cancel)).unwrap();
        assert!(queue.current.is_some());
        assert_eq!(queue.up_next.len(), QUEUE_PAGE_SIZE);
        assert!(queue.continuation.is_some());
        let explicit =
            block_on(api.queue(Some("demo_track_05"), Some("PLdemo_evening"), None, &cancel))
                .unwrap();
        assert_eq!(explicit.current.unwrap().video_id, "demo_track_05");
        assert_eq!(explicit.up_next.len(), 8);
        assert!(matches!(
            block_on(api.queue(Some("missing"), None, None, &cancel)),
            Err(ApiError::NotFound(_))
        ));
    }

    #[test]
    fn search_filters_and_paginates() {
        let api = demo();
        let cancel = Cancellation::new();
        let all = block_on(api.search("nova", SearchFilter::All, None, &cancel)).unwrap();
        assert!(!all.shelves.is_empty());
        assert!(all.shelves[0].items.iter().any(|item| item.kind == ItemKind::Artist));

        let songs = block_on(api.search("silver", SearchFilter::Songs, None, &cancel)).unwrap();
        assert!(!songs.shelves.is_empty());
        assert!(songs.shelves[0].items.iter().all(|item| item.kind == ItemKind::Song));

        let albums = block_on(api.search("midnight", SearchFilter::Albums, None, &cancel)).unwrap();
        assert_eq!(albums.shelves[0].items.len(), 1);
        assert_eq!(albums.shelves[0].items[0].kind, ItemKind::Album);

        let videos = block_on(api.search("horizons", SearchFilter::Videos, None, &cancel)).unwrap();
        assert!(videos.shelves.iter().all(|s| s.items.iter().all(|i| i.kind == ItemKind::Video)));

        let empty = block_on(api.search("   ", SearchFilter::All, None, &cancel)).unwrap_err();
        assert!(matches!(empty, ApiError::InvalidArgument(_)));

        let first = block_on(api.search("a", SearchFilter::All, None, &cancel)).unwrap();
        assert_eq!(first.continuation.is_some(), first.shelves[0].items.len() == SEARCH_PAGE_SIZE);
    }

    #[test]
    fn writes_mutate_the_in_memory_state() {
        let api = demo();
        let cancel = Cancellation::new();

        block_on(api.set_like(&LikeTarget::track("demo_track_06"), LikeState::Liked, &cancel))
            .unwrap();
        let album = block_on(api.album("MPREb_demo_02", &cancel)).unwrap();
        let track = album.tracks.iter().find(|t| t.video_id == "demo_track_06").unwrap();
        assert_eq!(track.like, LikeState::Liked);

        block_on(api.add_to_playlist("PLdemo_evening", "demo_track_01", &cancel)).unwrap();
        let evening = block_on(api.playlist("PLdemo_evening", None, &cancel)).unwrap();
        assert_eq!(evening.track_count, 13);
        assert!(matches!(
            block_on(api.add_to_playlist("PLdemo_discover", "demo_track_01", &cancel)),
            Err(ApiError::InvalidArgument(_))
        ));

        let request = CreatePlaylistRequest {
            title: "  New Mix  ".to_string(),
            description: "test".to_string(),
            privacy: PlaylistPrivacy::Unlisted,
            video_ids: vec!["demo_track_01".to_string(), "demo_track_02".to_string()],
        };
        let summary = block_on(api.create_playlist(request, &cancel)).unwrap();
        assert_eq!(summary.title, "New Mix");
        assert_eq!(summary.track_count, 2);
        assert_eq!(summary.privacy, PlaylistPrivacy::Unlisted);
        assert!(summary.id.starts_with("PLdemo_user_"));

        let created_tracks = block_on(api.playlist(&summary.id, None, &cancel)).unwrap();
        let first_set = created_tracks.tracks[0].set_video_id.clone().expect("set id");
        let second_set = created_tracks.tracks[1].set_video_id.clone().expect("set id");
        block_on(api.edit_playlist(
            &summary.id,
            PlaylistEdit::MoveVideo {
                video_id: "demo_track_02".to_string(),
                before_video_id: Some("demo_track_01".to_string()),
                set_video_id: Some(second_set),
                before_set_video_id: Some(first_set),
            },
            &cancel,
        ))
        .unwrap();
        let created = block_on(api.playlist(&summary.id, None, &cancel)).unwrap();
        assert_eq!(created.tracks[0].video_id, "demo_track_02");
        assert_eq!(created.tracks[1].video_id, "demo_track_01");

        block_on(api.edit_playlist(
            &summary.id,
            PlaylistEdit::UpdateDetails {
                title: Some("Renamed".to_string()),
                description: None,
                privacy: Some(PlaylistPrivacy::Public),
            },
            &cancel,
        ))
        .unwrap();
        let renamed = block_on(api.playlist(&summary.id, None, &cancel)).unwrap();
        assert_eq!(renamed.title, "Renamed");
        assert!(matches!(
            block_on(api.edit_playlist(
                &summary.id,
                PlaylistEdit::UpdateDetails {
                    title: Some("   ".to_string()),
                    description: None,
                    privacy: None,
                },
                &cancel,
            )),
            Err(ApiError::InvalidArgument(_))
        ));

        block_on(api.set_library(
            &LibraryTarget::Track { video_id: "demo_track_25".into() },
            true,
            &cancel,
        ))
        .unwrap();
        let mut token = None;
        let mut found = false;
        loop {
            let page =
                block_on(api.library(LibrarySection::Songs, token.clone(), &cancel)).unwrap();
            if page.tracks.iter().any(|t| t.video_id == "demo_track_25") {
                found = true;
            }
            match page.continuation {
                Some(next) => token = Some(next),
                None => break,
            }
        }
        assert!(found, "added track must appear in the paginated library");
        assert!(
            block_on(api.set_library(
                &LibraryTarget::Track { video_id: "missing".into() },
                true,
                &cancel
            ))
            .is_err()
        );
    }

    #[test]
    fn signed_out_and_expired_states_gate_account_features() {
        let cancel = Cancellation::new();
        let signed_out = DemoApi::signed_out();
        assert_eq!(block_on(signed_out.account(&cancel)).unwrap(), AccountState::SignedOut);
        assert!(block_on(signed_out.home(None, &cancel)).is_ok());
        assert_eq!(
            block_on(signed_out.library(LibrarySection::Songs, None, &cancel)).unwrap_err(),
            ApiError::NotSignedIn
        );
        assert_eq!(block_on(signed_out.history(None, &cancel)).unwrap_err(), ApiError::NotSignedIn);
        assert_eq!(
            block_on(signed_out.set_library(
                &LibraryTarget::Track { video_id: "demo_track_01".into() },
                false,
                &cancel
            ))
            .unwrap_err(),
            ApiError::NotSignedIn
        );

        let expired = DemoApi::session_expired();
        assert_eq!(block_on(expired.account(&cancel)).unwrap(), AccountState::Expired);
        assert_eq!(
            block_on(expired.create_playlist(CreatePlaylistRequest::new("x"), &cancel))
                .unwrap_err(),
            ApiError::SessionExpired
        );
    }

    #[test]
    fn cancellation_is_checked_before_work() {
        let api = demo();
        let cancel = Cancellation::new();
        cancel.cancel();
        assert_eq!(block_on(api.home(None, &cancel)).unwrap_err(), ApiError::Cancelled);
        assert_eq!(
            block_on(api.set_like(
                &LikeTarget::track("demo_track_01"),
                LikeState::Disliked,
                &cancel
            ))
            .unwrap_err(),
            ApiError::Cancelled
        );
    }

    #[test]
    fn clones_share_state() {
        let api = demo();
        let clone = api.clone();
        let cancel = Cancellation::new();
        block_on(clone.set_like(&LikeTarget::album("MPREb_demo_03"), LikeState::Liked, &cancel))
            .unwrap();
        let album = block_on(api.album("MPREb_demo_03", &cancel)).unwrap();
        assert_eq!(album.like, LikeState::Liked);

        api.set_account_state(AccountState::Expired);
        assert_eq!(block_on(clone.account(&cancel)).unwrap(), AccountState::Expired);
    }

    #[test]
    fn playlist_deletion_requires_editable_playlist_and_signed_in_account() {
        let api = demo();
        let cancel = Cancellation::new();
        let request = |id: &str| DeletePlaylistRequest::new(id, ConfirmDelete::CONFIRM);

        assert_eq!(
            block_on(api.delete_playlist(request("PLdemo_discover"), &cancel)),
            Err(ApiError::InvalidArgument("playlist PLdemo_discover is read-only".to_owned()))
        );
        assert!(block_on(api.playlist("PLdemo_discover", None, &cancel)).is_ok());
        assert_eq!(
            block_on(api.delete_playlist(request("missing"), &cancel)),
            Err(ApiError::NotFound("playlist missing".to_owned()))
        );
        assert_eq!(
            block_on(api.delete_playlist(request("   "), &cancel)),
            Err(ApiError::InvalidArgument("playlist id is empty".to_owned()))
        );

        block_on(api.delete_playlist(request("PLdemo_roadtrip"), &cancel)).unwrap();
        assert_eq!(
            block_on(api.playlist("PLdemo_roadtrip", None, &cancel)),
            Err(ApiError::NotFound("playlist PLdemo_roadtrip".to_owned()))
        );
        let playlists = block_on(api.library(LibrarySection::Playlists, None, &cancel)).unwrap();
        assert!(playlists.items.iter().all(|item| item.id != "PLdemo_roadtrip"));
        // Deleting it again is a not-found, not a silent success.
        assert_eq!(
            block_on(api.delete_playlist(request("PLdemo_roadtrip"), &cancel)),
            Err(ApiError::NotFound("playlist PLdemo_roadtrip".to_owned()))
        );

        let signed_out = DemoApi::signed_out();
        assert_eq!(
            block_on(signed_out.delete_playlist(request("PLdemo_roadtrip"), &cancel)),
            Err(ApiError::NotSignedIn)
        );
        let expired = DemoApi::session_expired();
        assert_eq!(
            block_on(expired.delete_playlist(request("PLdemo_roadtrip"), &cancel)),
            Err(ApiError::SessionExpired)
        );
        cancel.cancel();
        assert_eq!(
            block_on(api.delete_playlist(request("PLdemo_evening"), &cancel)),
            Err(ApiError::Cancelled)
        );
    }
    #[test]
    fn set_like_rejects_unknown_rating() {
        let api = demo();
        let cancel = Cancellation::new();
        let error = block_on(api.set_like(
            &LikeTarget::track("demo_track_06"),
            LikeState::Unknown,
            &cancel,
        ))
        .expect_err("unknown rating must not be sent");
        assert!(matches!(error, ApiError::InvalidArgument(_)), "{error:?}");
    }

    #[test]
    fn playlist_set_video_ids_keep_duplicates_distinct_and_remove_only_the_chosen_entry() {
        let api = demo();
        let cancel = Cancellation::new();
        let request = CreatePlaylistRequest {
            title: "Duplicates".to_string(),
            description: String::new(),
            privacy: PlaylistPrivacy::Private,
            video_ids: vec![
                "demo_track_01".to_string(),
                "demo_track_01".to_string(),
                "demo_track_02".to_string(),
            ],
        };
        let summary = block_on(api.create_playlist(request, &cancel)).unwrap();
        let page = block_on(api.playlist(&summary.id, None, &cancel)).unwrap();
        assert_eq!(page.tracks.len(), 3);
        let first = page.tracks[0].set_video_id.clone().expect("first set id");
        let second = page.tracks[1].set_video_id.clone().expect("second set id");
        assert_ne!(first, second, "duplicate songs need distinct entry ids");
        assert_eq!(page.tracks[0].video_id, page.tracks[1].video_id);

        assert_eq!(
            block_on(api.edit_playlist(
                &summary.id,
                PlaylistEdit::RemoveVideo { video_id: "demo_track_01".into(), set_video_id: None },
                &cancel,
            )),
            Err(ApiError::InvalidArgument("playlist entry set id is missing".to_string()))
        );
        block_on(api.edit_playlist(
            &summary.id,
            PlaylistEdit::RemoveVideo {
                video_id: "demo_track_01".into(),
                set_video_id: Some(second.clone()),
            },
            &cancel,
        ))
        .unwrap();
        let after = block_on(api.playlist(&summary.id, None, &cancel)).unwrap();
        let remaining: Vec<_> = after.tracks.iter().map(|track| track.video_id.as_str()).collect();
        assert_eq!(remaining, vec!["demo_track_01", "demo_track_02"]);
        assert_eq!(after.tracks[0].set_video_id.as_deref(), Some(first.as_str()));
        assert_eq!(after.track_count, 2);

        // Removing by the other entry's id leaves the first copy alone.
        let first = after.tracks[0].set_video_id.clone().unwrap();
        block_on(api.edit_playlist(
            &summary.id,
            PlaylistEdit::RemoveVideo {
                video_id: "demo_track_01".into(),
                set_video_id: Some(first),
            },
            &cancel,
        ))
        .unwrap();
        let left = block_on(api.playlist(&summary.id, None, &cancel)).unwrap();
        assert_eq!(left.tracks.len(), 1);
        assert_eq!(left.tracks[0].video_id, "demo_track_02");
    }
}
