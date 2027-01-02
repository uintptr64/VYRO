//! Focus playlists: curated community playlists for work and study, fetched
//! gently through the community-playlists search filter and cached for a day.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use ytm_api::{ApiError, Artwork, Cancellation, ItemKind, SearchPage};
use ytm_ui::view_model::{FocusGroupVm, FocusVm, Mood, SidebarPlaylist, SidebarState};

/// File inside the user data directory.
pub const FILE: &str = "focus.json";
/// How long a successful list is reused.
pub const CACHE_TTL_SECS: u64 = 24 * 60 * 60;
/// Most searches one refresh makes.
pub const MAX_SEARCHES: usize = THEMES.len();
/// Most playlists one theme group contributes.
pub const MAX_PER_GROUP: usize = 5;
/// Most playlists in total.
pub const MAX_TOTAL: usize = 30;
/// Smallest playlist considered a reasonable music list.
const MIN_TRACKS: u32 = 10;
/// Smallest view count considered, when the response gives one.
const MIN_VIEWS: u64 = 1_000;

/// One fixed focus theme searched.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    /// Group heading.
    pub heading: &'static str,
    /// Search query.
    pub query: &'static str,
}

/// The small fixed set of themes searched for Focus.
pub const THEMES: [Theme; 6] = [
    Theme { heading: "Deep focus", query: "deep focus music" },
    Theme { heading: "Work", query: "focus work music" },
    Theme { heading: "Study beats", query: "study beats" },
    Theme { heading: "Ambient", query: "ambient focus music" },
    Theme { heading: "Instrumental", query: "instrumental focus music" },
    Theme { heading: "Coding", query: "coding music" },
];

/// Current Unix time in seconds.
pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether a cached list from `fetched_at` is still within the 24 h window.
pub fn is_fresh(fetched_at: Option<u64>, now: u64) -> bool {
    fetched_at.is_some_and(|at| now.saturating_sub(at) < CACHE_TTL_SECS)
}

/// Merges the per-theme search pages into small groups, removing duplicates and
/// weak lists and skipping ids the owner marked not interested.
pub fn merge_pages(pages: &[(usize, SearchPage)], hidden: &HashSet<String>) -> Vec<FocusGroupVm> {
    let mut seen = HashSet::new();
    let mut groups = Vec::new();
    let mut total = 0usize;
    for (theme_index, theme) in THEMES.iter().enumerate() {
        let mut candidates = Vec::new();
        let mut order = 0usize;
        for (index, page) in pages {
            if *index != theme_index {
                continue;
            }
            for item in page.shelves.iter().flat_map(|shelf| shelf.items.iter()) {
                let item_order = order;
                order += 1;
                if !matches!(item.kind, ItemKind::Playlist | ItemKind::Mix) {
                    continue;
                }
                let raw_id = item.playlist_id.as_deref().unwrap_or(item.id.as_str()).trim();
                let id = raw_id.strip_prefix("VL").unwrap_or(raw_id);
                let title = item.title.trim();
                if id.is_empty() || title.is_empty() || hidden.contains(id) {
                    continue;
                }
                let (tracks, views) = parse_stats(&item.subtitle);
                if tracks.is_some_and(|count| count < MIN_TRACKS) {
                    continue;
                }
                if views.is_some_and(|count| count < MIN_VIEWS) {
                    continue;
                }
                candidates.push((
                    id.to_owned(),
                    title.to_owned(),
                    tracks,
                    views,
                    item_order,
                    item.artwork.clone(),
                ));
            }
        }
        candidates.sort_by(|a, b| {
            b.3.unwrap_or(0)
                .cmp(&a.3.unwrap_or(0))
                .then_with(|| b.2.unwrap_or(0).cmp(&a.2.unwrap_or(0)))
                .then_with(|| a.4.cmp(&b.4))
        });
        let mut playlists = Vec::new();
        for (id, title, count, _views, _order, artwork) in candidates {
            if playlists.len() >= MAX_PER_GROUP || total >= MAX_TOTAL {
                break;
            }
            if !seen.insert(id.clone()) {
                continue;
            }
            total += 1;
            playlists.push(SidebarPlaylist { id, title, count, artwork });
        }
        if !playlists.is_empty() {
            groups.push(FocusGroupVm {
                title: theme.heading.to_owned(),
                playlists: playlists.into(),
            });
        }
    }
    groups
}

/// Reads a track count and a view count from a search result subtitle.
pub fn parse_stats(subtitle: &str) -> (Option<u32>, Option<u64>) {
    let tracks = stat_before(subtitle, &["songs", "song", "tracks", "track"]).map(|n| n as u32);
    let views = stat_before(subtitle, &["views", "view", "plays", "play"]);
    (tracks, views)
}

fn stat_before(text: &str, nouns: &[&str]) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    for noun in nouns {
        for (index, _) in lower.match_indices(noun) {
            let after = lower[index + noun.len()..].chars().next();
            if after.is_some_and(|c| c.is_ascii_alphabetic()) {
                continue;
            }
            let before = lower[..index].trim_end();
            let token = before
                .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == ','))
                .next()
                .unwrap_or("");
            if let Some(value) = parse_compact(token) {
                return Some(value);
            }
        }
    }
    None
}

fn parse_compact(token: &str) -> Option<u64> {
    let token = token.trim().replace(',', "");
    if token.is_empty() {
        return None;
    }
    let (number, multiplier) = match token.chars().last()? {
        'k' => (&token[..token.len() - 1], 1_000.0),
        'm' => (&token[..token.len() - 1], 1_000_000.0),
        'b' => (&token[..token.len() - 1], 1_000_000_000.0),
        _ => (token.as_str(), 1.0),
    };
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value * multiplier).round() as u64)
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    fetched_at: Option<u64>,
    #[serde(default)]
    attempted_at: Option<u64>,
    #[serde(default)]
    groups: Vec<SavedGroup>,
}

#[derive(Serialize, Deserialize, Default)]
struct SavedGroup {
    #[serde(default)]
    title: String,
    #[serde(default)]
    playlists: Vec<SavedPlaylist>,
}

#[derive(Serialize, Deserialize)]
struct SavedPlaylist {
    id: String,
    title: String,
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    cover: Option<String>,
}

impl From<&SidebarPlaylist> for SavedPlaylist {
    fn from(playlist: &SidebarPlaylist) -> Self {
        Self {
            id: playlist.id.clone(),
            title: playlist.title.clone(),
            count: playlist.count,
            cover: playlist.artwork.as_ref().and_then(|a| a.url_str()).map(str::to_owned),
        }
    }
}

impl From<SavedPlaylist> for SidebarPlaylist {
    fn from(saved: SavedPlaylist) -> Self {
        Self {
            id: saved.id,
            title: saved.title,
            count: saved.count,
            artwork: saved.cover.map(|url| Artwork::url(url, 544, 544)),
        }
    }
}

/// The in-memory focus state, persisted in [`FILE`].
pub struct State {
    /// Where the cache is kept.
    pub path: PathBuf,
    /// Selected mood.
    pub mode: Mood,
    /// Playlist groups.
    pub groups: Arc<[FocusGroupVm]>,
    /// When the last successful list was fetched.
    pub fetched_at: Option<u64>,
    /// When the last attempt finished, successful or not.
    pub attempted_at: Option<u64>,
    /// Fetch state shown in the UI.
    pub status: SidebarState,
    /// A fetch is running.
    pub reading: bool,
    /// Increments whenever a fetch must be dropped.
    pub epoch: u64,
    /// Cancels the running fetch's current request.
    pub cancel: Option<Cancellation>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FocusState")
            .field("mode", &self.mode)
            .field("groups", &self.groups.len())
            .field("reading", &self.reading)
            .finish()
    }
}

impl State {
    /// Loads the saved mood and cache; a missing or damaged file is empty Chill.
    pub fn load(path: PathBuf, now: u64) -> Self {
        let saved: Saved = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let mode = if saved.mode.eq_ignore_ascii_case("focus") { Mood::Focus } else { Mood::Chill };
        let groups: Vec<FocusGroupVm> = saved
            .groups
            .into_iter()
            .map(|group| FocusGroupVm {
                title: group.title,
                playlists: group
                    .playlists
                    .into_iter()
                    .map(SidebarPlaylist::from)
                    .collect::<Vec<_>>()
                    .into(),
            })
            .filter(|group: &FocusGroupVm| !group.playlists.is_empty())
            .collect();
        let fetched_at = saved.fetched_at;
        let attempted_at = saved.attempted_at;
        let status = if !groups.is_empty() || is_fresh(fetched_at, now) {
            SidebarState::Ready
        } else if attempted_at.is_some_and(|at| now.saturating_sub(at) < CACHE_TTL_SECS) {
            SidebarState::Failed("Couldn't load focus playlists.".to_owned())
        } else {
            SidebarState::Loading
        };
        Self {
            path,
            mode,
            groups: groups.into(),
            fetched_at,
            attempted_at,
            status,
            reading: false,
            epoch: 0,
            cancel: None,
        }
    }

    /// The view model snapshot.
    pub fn view(&self) -> FocusVm {
        FocusVm { status: self.status.clone(), groups: Arc::clone(&self.groups) }
    }

    /// Whether the cache is fresh enough to show without searching.
    pub fn is_fresh(&self, now: u64) -> bool {
        is_fresh(self.fetched_at, now)
    }

    /// Whether opening Focus should refresh by itself (at most once a day).
    pub fn needs_auto_refresh(&self, now: u64) -> bool {
        if self.is_fresh(now) {
            return false;
        }
        !self.attempted_at.is_some_and(|at| now.saturating_sub(at) < CACHE_TTL_SECS)
    }

    /// Writes the mood and cache to disk.
    pub fn save(&self) {
        let saved = Saved {
            mode: match self.mode {
                Mood::Chill => "chill".to_owned(),
                Mood::Focus => "focus".to_owned(),
            },
            fetched_at: self.fetched_at,
            attempted_at: self.attempted_at,
            groups: self
                .groups
                .iter()
                .map(|group| SavedGroup {
                    title: group.title.clone(),
                    playlists: group.playlists.iter().map(SavedPlaylist::from).collect(),
                })
                .collect(),
        };
        let written =
            serde_json::to_vec(&saved).map_err(|error| error.to_string()).and_then(|bytes| {
                ytm_store::atomic::write_atomic(&self.path, &bytes).map_err(|e| e.to_string())
            });
        if let Err(error) = written {
            ytm_log::warn!("could not save the focus playlists: {error}");
        }
    }

    /// Stores a successful fetch.
    pub fn finish_success(&mut self, groups: Vec<FocusGroupVm>, now: u64) {
        self.groups = groups.into();
        self.fetched_at = Some(now);
        self.attempted_at = Some(now);
        self.status = SidebarState::Ready;
        self.reading = false;
        self.cancel = None;
        self.save();
    }

    /// Stores a failed fetch, keeping any saved list.
    pub fn finish_error(&mut self, error: &ApiError, now: u64) {
        self.attempted_at = Some(now);
        self.status = match error {
            ApiError::Offline | ApiError::Network(_) => SidebarState::Offline,
            _ => SidebarState::Failed("Couldn't load focus playlists.".to_owned()),
        };
        self.reading = false;
        self.cancel = None;
        self.save();
    }

    /// Loads from a directory's `focus.json`.
    pub fn load_dir(dir: &Path, now: u64) -> Self {
        Self::load(dir.join(FILE), now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_api::{MediaItem, Shelf};

    fn item(id: &str, title: &str, subtitle: &str) -> MediaItem {
        MediaItem {
            play_count: None,
            id: id.to_owned(),
            title: title.to_owned(),
            subtitle: subtitle.to_owned(),
            kind: ItemKind::Playlist,
            artwork: None,
            duration_secs: None,
            video_id: None,
            browse_id: None,
            playlist_id: Some(id.to_owned()),
            explicit: false,
        }
    }

    fn page(items: Vec<MediaItem>) -> SearchPage {
        SearchPage {
            query: String::new(),
            filter: ytm_api::SearchFilter::CommunityPlaylists,
            shelves: vec![Shelf {
                title: "Community playlists".to_owned(),
                subtitle: None,
                items,
                continuation: None,
            }],
            continuation: None,
        }
    }

    #[test]
    fn parses_counts_and_views() {
        assert_eq!(
            parse_stats("Playlist • 1,234 songs • 1.2M views"),
            (Some(1234), Some(1_200_000))
        );
        assert_eq!(parse_stats("Playlist • 40 tracks • 12K plays"), (Some(40), Some(12_000)));
        assert_eq!(parse_stats("Playlist • Nova Vale"), (None, None));
    }

    #[test]
    fn merges_groups_dedupes_and_skips_weak_or_hidden_lists() {
        let pages = vec![
            (
                0,
                page(vec![
                    item("good", "Good focus", "Playlist • 80 songs • 500K views"),
                    item("weak", "Too small", "Playlist • 3 songs • 2M views"),
                    item("hidden", "Hidden", "Playlist • 50 songs • 900K views"),
                    item("lowviews", "Low views", "Playlist • 50 songs • 10 views"),
                ]),
            ),
            (
                1,
                page(vec![
                    item("good", "Duplicate", "Playlist • 90 songs • 900K views"),
                    item("work", "Work mix", "Playlist • 40 songs • 10K views"),
                ]),
            ),
        ];
        let hidden: HashSet<String> = ["hidden".to_owned()].into_iter().collect();
        let groups = merge_pages(&pages, &hidden);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].title, "Deep focus");
        assert_eq!(groups[0].playlists.len(), 1);
        assert_eq!(groups[0].playlists[0].id, "good");
        assert_eq!(groups[0].playlists[0].count, Some(80));
        assert_eq!(groups[1].title, "Work");
        assert_eq!(groups[1].playlists[0].id, "work");
    }

    #[test]
    fn cache_is_fresh_for_a_day_and_attempts_do_not_loop() {
        let now = 1_000_000;
        assert!(is_fresh(Some(now - 3600), now));
        assert!(!is_fresh(Some(now - CACHE_TTL_SECS), now));
        let mut state = State::load(PathBuf::from("missing-focus-test.json"), now);
        state.fetched_at = Some(now - CACHE_TTL_SECS - 1);
        state.attempted_at = None;
        assert!(state.needs_auto_refresh(now));
        state.attempted_at = Some(now - 10);
        assert!(!state.needs_auto_refresh(now));
        state.fetched_at = Some(now - 10);
        assert!(!state.needs_auto_refresh(now));
        assert!(state.is_fresh(now));
    }

    #[test]
    fn mode_and_cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("ytm-focus-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = now_unix();
        let mut state = State::load_dir(&dir, now);
        state.mode = Mood::Focus;
        state.finish_success(
            vec![FocusGroupVm {
                title: "Deep focus".to_owned(),
                playlists: vec![SidebarPlaylist {
                    id: "PL1".to_owned(),
                    title: "List".to_owned(),
                    count: Some(50),
                    artwork: None,
                }]
                .into(),
            }],
            now,
        );
        let loaded = State::load_dir(&dir, now + 60);
        assert_eq!(loaded.mode, Mood::Focus);
        assert_eq!(loaded.groups.len(), 1);
        assert_eq!(loaded.groups[0].playlists[0].title, "List");
        assert_eq!(loaded.status, SidebarState::Ready);
        let _ = std::fs::remove_dir_all(dir);
    }
}
