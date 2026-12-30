//! The curated cards of the Home page, built from what was listened to here and
//! from replies the app loads anyway.
//!
//! Only the genres ask for something of their own, and that is small: see
//! [`GENRE_WEEKLY`].

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use ytm_api::{Artwork, ExploreLink, ItemKind, LibrarySection, MediaItem, Shelf};
use ytm_recommend::{Reason, Recommendation, SongRef};
use ytm_ui::{HomeCard, HomeOpen, HomeVm, LoadedPage, Route};

/// Genre requests in any one week.
pub const GENRE_WEEKLY: u32 = 10;
/// Genre requests in one run: a category, and one of its playlists if needed.
pub const GENRE_RUN: u32 = 2;
/// Seconds between two genre runs.
const GENRE_EVERY: u64 = 86_400;
/// A sampled category is asked again after this long.
const GENRE_STALE: u64 = 30 * 86_400;
const WEEK: u64 = 7 * 86_400;
/// The category page of one genre.
pub const CATEGORY_PAGE: &str = "FEmusic_moods_and_genres_category";

const QUICK: usize = 8;
const RELEASES: usize = 12;
const GENRES: usize = 6;
const MIXES: usize = 6;
const MIX_SONGS: usize = 25;
const MIX_MIN: usize = 5;
const TOP_ARTISTS: usize = 20;
const KEPT_ARTISTS: usize = 300;
const KEPT_COLLECTIONS: usize = 100;
/// Share of the listening a genre must match, by two artists or more.
const CONFIDENT: f32 = 0.15;
/// Names a category page must give before one of its playlists is not needed.
pub const ENOUGH_NAMES: usize = 5;

/// Moods, not genres: the service lists both together.
const MOODS: [&str; 12] = [
    "chill",
    "commute",
    "energize",
    "energy boosters",
    "feel good",
    "focus",
    "gaming",
    "party",
    "romance",
    "sad",
    "sleep",
    "workout",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Heard {
    plays: u32,
    last: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Collection {
    title: String,
    subtitle: String,
    art: Option<Artwork>,
    heard: Heard,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Category {
    title: String,
    browse_id: String,
    params: Option<String>,
    /// Lower-cased artist names found in the category.
    artists: BTreeSet<String>,
    /// Playlists of the category.
    playlists: BTreeSet<String>,
    covers: Vec<Artwork>,
    sampled: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Mix {
    id: String,
    title: String,
    reason: String,
    songs: Vec<SongRef>,
}

/// What one genre run found.
#[derive(Debug, Default)]
pub struct Sample {
    /// The category list, when it was asked.
    pub categories: Option<Vec<ExploreLink>>,
    /// The category sampled, by key.
    pub key: Option<String>,
    /// Artist names found.
    pub artists: Vec<String>,
    /// Playlists of the category.
    pub playlists: Vec<String>,
    /// Pictures for the card.
    pub covers: Vec<Artwork>,
}

/// What the next genre run should ask.
#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    /// The list of categories.
    Categories,
    /// One category: its key, page and filter.
    Category {
        /// Key in the store.
        key: String,
        /// Category page.
        browse_id: String,
        /// Category filter.
        params: Option<String>,
    },
}

/// Everything kept on disk for the cards of one account.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeStore {
    artists: BTreeMap<String, f32>,
    collections: BTreeMap<String, Collection>,
    followed: BTreeSet<String>,
    /// The app's focus playlists: their plays are not counted.
    focus: BTreeSet<String>,
    categories: BTreeMap<String, Category>,
    releases: Vec<MediaItem>,
    /// Playlists, albums and mixes of the last Home reply.
    offered: Vec<MediaItem>,
    week_start: u64,
    week_used: u32,
    last_genre_run: u64,
    mix_day: u64,
    mixes: Vec<Mix>,
    /// Songs heard here, so "new to you" means it.
    heard_songs: BTreeSet<String>,
    /// Something is not saved yet.
    #[serde(skip)]
    pub dirty: bool,
}

fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Names out of a line such as "Single • A, B and more".
pub fn names(line: &str) -> Vec<String> {
    line.split(['•', ',', '&'])
        .map(|part| {
            let part = part.trim();
            part.strip_suffix("and more").unwrap_or(part).trim()
        })
        .filter(|part| {
            !part.is_empty()
                && !part.chars().all(|c| c.is_ascii_digit())
                && !matches!(
                    part.to_lowercase().as_str(),
                    "playlist" | "album" | "single" | "ep" | "song" | "video" | "youtube music"
                )
                && !part.ends_with(" views")
                && !part.ends_with(" songs")
        })
        .map(str::to_owned)
        .collect()
}

fn playlist_key(id: &str) -> &str {
    id.strip_prefix("VL").unwrap_or(id)
}

/// A playlist, album or mix from a tile: its key here.
fn collection_key(item: &MediaItem) -> Option<String> {
    match item.kind {
        ItemKind::Album => Some(format!("al:{}", item.browse_id.as_ref().unwrap_or(&item.id))),
        ItemKind::Playlist => {
            let id = item.playlist_id.as_ref().unwrap_or(&item.id);
            Some(format!("pl:{}", playlist_key(id)))
        }
        _ => None,
    }
}

fn card(
    key: &str,
    title: &str,
    subtitle: &str,
    art: Option<&Artwork>,
    playable: bool,
) -> Option<HomeCard> {
    let (kind, id) = key.split_once(':')?;
    let route = match kind {
        "al" => Route::Album { id: id.to_owned() },
        _ => Route::Playlist { id: id.to_owned() },
    };
    Some(HomeCard {
        id: key.to_owned(),
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        covers: art.cloned().into_iter().collect(),
        open: HomeOpen::Page(route),
        play: (kind == "pl" && playable).then(|| id.to_owned()),
    })
}

fn is_mix(item: &MediaItem) -> bool {
    item.kind == ItemKind::Playlist
        && playlist_key(item.playlist_id.as_ref().unwrap_or(&item.id)).starts_with("RD")
}

impl HomeStore {
    /// Whether anything about the listening is known yet.
    pub fn knows_artists(&self) -> bool {
        !self.artists.is_empty()
    }

    /// Starts from what was learned before this record existed.
    pub fn adopt(&mut self, seeds: &[SongRef]) {
        if !self.artists.is_empty() {
            return;
        }
        for (_, name) in seeds.iter().flat_map(|song| &song.artists) {
            *self.artists.entry(name_key(name)).or_default() += 1.0;
            self.dirty = true;
        }
    }

    /// Names a playlist, as its page would.
    #[cfg(test)]
    pub fn collections_title<'a>(&mut self, id: &'a str, title: &str) -> &'a str {
        title.clone_into(&mut self.collections.entry(format!("pl:{id}")).or_default().title);
        id
    }

    /// Counts one real listen. Episodes and focus playlists are not counted.
    pub fn heard(
        &mut self,
        song: &SongRef,
        album: Option<(&str, &str)>,
        playlist: Option<&str>,
        now: u64,
    ) {
        let playlist = playlist.map(playlist_key).filter(|id| !id.is_empty());
        if playlist.is_some_and(|id| self.is_focus(id)) {
            return;
        }
        self.dirty = true;
        self.heard_songs.insert(song.video_id.clone());
        while self.heard_songs.len() > 2000 {
            self.heard_songs.pop_first();
        }
        for (_, name) in &song.artists {
            if !name.trim().is_empty() {
                *self.artists.entry(name_key(name)).or_default() += 1.0;
            }
        }
        // Old favourites fade, so the list follows what is heard now.
        if self.artists.len() > KEPT_ARTISTS {
            for weight in self.artists.values_mut() {
                *weight *= 0.8;
            }
            self.artists.retain(|_, weight| *weight >= 1.0);
        }
        if let Some((id, title)) = album.filter(|(id, _)| id.starts_with("MPRE")) {
            let entry = self.collections.entry(format!("al:{id}")).or_default();
            title.clone_into(&mut entry.title);
            if let Some((_, artist)) = song.artists.first() {
                artist.clone_into(&mut entry.subtitle);
            }
            entry.art = song.artwork_url.as_ref().map(|url| Artwork::url(url.clone(), 544, 544));
            entry.heard = Heard { plays: entry.heard.plays + 1, last: now };
        }
        if let Some(id) = playlist {
            let entry = self.collections.entry(format!("pl:{id}")).or_default();
            entry.heard = Heard { plays: entry.heard.plays + 1, last: now };
        }
        while self.collections.len() > KEPT_COLLECTIONS {
            let oldest = self.collections.iter().min_by_key(|(_, c)| c.heard.last);
            let Some(key) = oldest.map(|(key, _)| key.clone()) else { break };
            self.collections.remove(&key);
        }
    }

    /// The focus playlists the app shows.
    pub fn saw_focus(&mut self, ids: &[String]) {
        for id in ids {
            self.dirty |= self.focus.insert(playlist_key(id).to_owned());
        }
    }

    fn is_focus(&self, playlist: &str) -> bool {
        if self.focus.contains(playlist) {
            return true;
        }
        let focus = |title: &str| title.to_lowercase().contains("focus");
        self.categories.values().any(|c| focus(&c.title) && c.playlists.contains(playlist))
            || self.collections.get(&format!("pl:{playlist}")).is_some_and(|c| focus(&c.title))
    }

    /// Takes what a loaded page tells; no page is loaded for this.
    pub fn saw(&mut self, page: &LoadedPage) {
        match page {
            LoadedPage::Home(home) => self.saw_home(&home.shelves),
            LoadedPage::Explore(explore) => self.saw_categories(&explore.categories),
            LoadedPage::Playlist(list) => {
                let key = format!("pl:{}", playlist_key(&list.id));
                let entry = self.collections.entry(key).or_default();
                entry.title.clone_from(&list.title);
                entry.subtitle = list.author.clone().unwrap_or_default();
                entry.art.clone_from(&list.artwork);
                self.dirty = true;
            }
            LoadedPage::Library(library) if library.section == LibrarySection::Artists => {
                self.followed.extend(library.items.iter().map(|item| name_key(&item.title)));
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn saw_home(&mut self, shelves: &[Shelf]) {
        let offered: Vec<MediaItem> = shelves
            .iter()
            .flat_map(|shelf| &shelf.items)
            .filter(|item| collection_key(item).is_some())
            .take(60)
            .cloned()
            .collect();
        for item in &offered {
            let Some(key) = collection_key(item) else { continue };
            if let Some(known) = self.collections.get_mut(&key) {
                known.title.clone_from(&item.title);
                known.subtitle.clone_from(&item.subtitle);
                known.art.clone_from(&item.artwork);
            }
        }
        if !offered.is_empty() {
            self.offered = offered;
        }
        self.dirty = true;
    }

    /// The new releases a refresh fetched.
    pub fn saw_releases(&mut self, items: Vec<MediaItem>) {
        if !items.is_empty() {
            self.releases = items;
            self.releases.truncate(60);
            self.dirty = true;
        }
    }

    /// The category list, from a page or a genre run.
    pub fn saw_categories(&mut self, links: &[ExploreLink]) {
        for link in links.iter().filter(|link| link.browse_id == CATEGORY_PAGE) {
            let key = format!("{}|{}", link.title, link.params.as_deref().unwrap_or_default());
            let entry = self.categories.entry(key).or_default();
            entry.title.clone_from(&link.title);
            entry.browse_id.clone_from(&link.browse_id);
            entry.params.clone_from(&link.params);
            self.dirty = true;
        }
    }

    fn week_left(&self, now: u64) -> u32 {
        if now.saturating_sub(self.week_start) >= WEEK {
            GENRE_WEEKLY
        } else {
            GENRE_WEEKLY.saturating_sub(self.week_used)
        }
    }

    /// What a genre run should ask now, if anything.
    pub fn genre_ask(&self, now: u64) -> Option<Ask> {
        // Without listening there is nothing to match, so nothing is asked.
        if self.artists.is_empty()
            || now.saturating_sub(self.last_genre_run) < GENRE_EVERY
            || self.week_left(now) < GENRE_RUN
        {
            return None;
        }
        if self.categories.is_empty() {
            return Some(Ask::Categories);
        }
        self.categories
            .iter()
            .filter(|(_, c)| !MOODS.contains(&c.title.to_lowercase().as_str()))
            .filter(|(_, c)| c.sampled == 0 || now.saturating_sub(c.sampled) >= GENRE_STALE)
            .min_by_key(|(key, c)| (c.sampled, (*key).clone()))
            .map(|(key, c)| Ask::Category {
                key: key.clone(),
                browse_id: c.browse_id.clone(),
                params: c.params.clone(),
            })
    }

    /// A genre run starts: it is counted before it asks.
    pub fn genre_started(&mut self, now: u64) {
        self.last_genre_run = now;
        self.dirty = true;
    }

    /// One request of a genre run.
    pub fn genre_spent(&mut self, cost: u32, now: u64) -> bool {
        if self.week_left(now) < cost {
            return false;
        }
        if now.saturating_sub(self.week_start) >= WEEK {
            self.week_start = now;
            self.week_used = 0;
        }
        self.week_used += cost;
        self.dirty = true;
        true
    }

    /// What a genre run found.
    pub fn sampled(&mut self, sample: Sample, now: u64) {
        if let Some(links) = &sample.categories {
            self.saw_categories(links);
        }
        let Some(category) = sample.key.and_then(|key| self.categories.get_mut(&key)) else {
            return;
        };
        category.sampled = now;
        category.artists = sample.artists.iter().map(|name| name_key(name)).collect();
        category.playlists =
            sample.playlists.iter().map(|id| playlist_key(id).to_owned()).collect();
        category.covers = sample.covers.into_iter().take(4).collect();
        self.dirty = true;
    }

    fn top_artists(&self) -> Vec<(&str, f32)> {
        let mut top: Vec<(&str, f32)> =
            self.artists.iter().map(|(name, weight)| (name.as_str(), *weight)).collect();
        top.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
        top.truncate(TOP_ARTISTS);
        let total: f32 = top.iter().map(|a| a.1).sum();
        top.into_iter().map(|(name, weight)| (name, weight / total)).collect()
    }

    /// Genre cards where the listening clearly points at them.
    fn genre_cards(&self) -> Vec<HomeCard> {
        let top = self.top_artists();
        let mut scored: Vec<(f32, &Category)> = self
            .categories
            .values()
            .filter(|c| !MOODS.contains(&c.title.to_lowercase().as_str()))
            .filter_map(|category| {
                let matched: Vec<f32> = top
                    .iter()
                    .filter(|(name, _)| category.artists.contains(*name))
                    .map(|a| a.1)
                    .collect();
                let score: f32 = matched.iter().sum();
                (matched.len() >= 2 && score >= CONFIDENT).then_some((score, category))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.title.cmp(&b.1.title)));
        scored
            .into_iter()
            .take(GENRES)
            .map(|(_, category)| HomeCard {
                id: format!("genre:{}", category.title),
                title: category.title.clone(),
                subtitle: String::new(),
                covers: category.covers.clone(),
                open: HomeOpen::Page(Route::ExploreDetail {
                    browse_id: category.browse_id.clone(),
                    params: category.params.clone(),
                    title: category.title.clone(),
                }),
                play: None,
            })
            .collect()
    }

    fn mix_cards(&self) -> Vec<HomeCard> {
        self.offered
            .iter()
            .filter(|item| is_mix(item))
            .take(GENRES)
            .filter_map(|item| {
                let key = collection_key(item)?;
                card(&key, &item.title, &item.subtitle, item.artwork.as_ref(), true)
            })
            .collect()
    }

    fn quick_cards(&self) -> Vec<HomeCard> {
        let mut heard: Vec<(&String, &Collection)> = self
            .collections
            .iter()
            // A title is needed, and one song of an album is not a habit.
            .filter(|(_, c)| !c.title.is_empty() && c.heard.plays >= 2)
            .collect();
        heard.sort_by(|a, b| {
            (b.1.heard.plays.min(20), b.1.heard.last, a.0).cmp(&(
                a.1.heard.plays.min(20),
                a.1.heard.last,
                b.0,
            ))
        });
        let mut seen = HashSet::new();
        let mine = heard
            .into_iter()
            .filter_map(|(key, c)| card(key, &c.title, &c.subtitle, c.art.as_ref(), true));
        let theirs = self.offered.iter().filter_map(|item| {
            let key = collection_key(item)?;
            card(&key, &item.title, &item.subtitle, item.artwork.as_ref(), true)
        });
        mine.chain(theirs).filter(|c| seen.insert(c.id.clone())).take(QUICK).collect()
    }

    fn release_cards(&self) -> Vec<HomeCard> {
        let top: BTreeMap<&str, f32> = self.top_artists().into_iter().collect();
        let mut ranked: Vec<(f32, usize, &MediaItem)> = self
            .releases
            .iter()
            .enumerate()
            .map(|(at, item)| {
                let score = names(&item.subtitle)
                    .iter()
                    .map(|name| {
                        let key = name_key(name);
                        let followed = f32::from(u8::from(self.followed.contains(&key)));
                        followed + top.get(key.as_str()).copied().unwrap_or(0.0)
                    })
                    .sum();
                (score, at, item)
            })
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut seen = HashSet::new();
        ranked
            .into_iter()
            .filter_map(|(_, _, item)| {
                let key = collection_key(item)?;
                card(&key, &item.title, &item.subtitle, item.artwork.as_ref(), true)
            })
            .filter(|c| seen.insert(c.id.clone()))
            .take(RELEASES)
            .collect()
    }

    /// Whether today's mixes still have to be made.
    pub fn mixes_due(&self, now: u64) -> bool {
        self.mix_day != now / 86_400 || self.mixes.is_empty()
    }

    /// Makes today's mixes from the ranked pool.
    pub fn make_mixes(&mut self, ranked: &[Recommendation], now: u64) {
        let artist = |song: &SongRef| song.artists.first().map(|a| name_key(&a.1));
        let shown = |song: &SongRef| song.artists.first().map(|a| a.1.clone()).unwrap_or_default();
        let mut mixes: Vec<Mix> = Vec::new();
        let mut add = |id: String, title: String, reason: String, songs: Vec<&SongRef>| {
            if songs.len() >= MIX_MIN && mixes.len() < MIXES {
                let songs = songs.into_iter().take(MIX_SONGS).cloned().collect();
                mixes.push(Mix { id, title, reason, songs });
            }
        };
        add(
            "new".to_owned(),
            "New to you".to_owned(),
            "Artists you haven't played here yet".to_owned(),
            ranked
                .iter()
                .map(|r| &r.song)
                .filter(|s| artist(s).is_some_and(|a| !self.artists.contains_key(&a)))
                .collect(),
        );
        // One "based on" mix for each of the two artists heard most.
        let mut top = self.top_artists();
        top.truncate(6);
        let mut based = 0;
        for (name, _) in &top {
            let songs: Vec<&SongRef> = ranked
                .iter()
                .filter(|r| match &r.reason {
                    Reason::BecauseYouLike(by)
                    | Reason::SimilarTo(by)
                    | Reason::KeepComingBack(by) => name_key(by) == *name,
                    _ => artist(&r.song).as_deref() == Some(*name),
                })
                .map(|r| &r.song)
                .collect();
            if based < 2 && songs.len() >= MIX_MIN {
                let shown = songs
                    .iter()
                    .find(|s| artist(s).as_deref() == Some(*name))
                    .map_or_else(|| (*name).to_owned(), |s| shown(s));
                add(
                    format!("based:{name}"),
                    format!("Based on {shown}"),
                    format!("Because you play {shown}"),
                    songs,
                );
                based += 1;
            }
        }
        add(
            "deep".to_owned(),
            "Deep cuts".to_owned(),
            "Songs by your artists you haven't heard here".to_owned(),
            ranked
                .iter()
                .map(|r| &r.song)
                .filter(|s| artist(s).is_some_and(|a| self.artists.contains_key(&a)))
                .filter(|s| !self.heard_songs.contains(&s.video_id))
                .collect(),
        );
        for (id, title, reason, wanted) in [
            ("fresh", "Fresh picks", "New releases that fit your taste", Reason::NewRelease),
            ("charts", "Rising now", "Climbing the charts", Reason::RisingInCharts),
        ] {
            let songs = ranked.iter().filter(|r| r.reason == wanted).map(|r| &r.song).collect();
            add(id.to_owned(), title.to_owned(), reason.to_owned(), songs);
        }
        add(
            "for-you".to_owned(),
            "For you".to_owned(),
            "Picked from your listening".to_owned(),
            ranked.iter().map(|r| &r.song).collect(),
        );
        if !mixes.is_empty() {
            self.mixes = mixes;
            self.mix_day = now / 86_400;
            self.dirty = true;
        }
    }

    /// The songs of one mix, without the rejected ones.
    pub fn mix(&self, id: &str, hidden: &HashSet<String>) -> Vec<SongRef> {
        let mix = self.mixes.iter().find(|mix| format!("mix:{}", mix.id) == id);
        mix.map_or_else(Vec::new, |mix| {
            mix.songs.iter().filter(|s| !hidden.contains(&s.video_id)).cloned().collect()
        })
    }

    fn discover_cards(&self, hidden: &HashSet<String>) -> Vec<HomeCard> {
        self.mixes
            .iter()
            .filter_map(|mix| {
                let songs: Vec<&SongRef> =
                    mix.songs.iter().filter(|s| !hidden.contains(&s.video_id)).collect();
                if songs.is_empty() {
                    return None;
                }
                let covers = songs
                    .iter()
                    .filter_map(|s| s.artwork_url.as_ref())
                    .take(4)
                    .map(|url| Artwork::url(url.clone(), 544, 544))
                    .collect();
                Some(HomeCard {
                    id: format!("mix:{}", mix.id),
                    title: mix.title.clone(),
                    subtitle: mix.reason.clone(),
                    covers,
                    open: HomeOpen::Mix,
                    play: None,
                })
            })
            .collect()
    }

    /// What the Home page shows.
    pub fn view(&self, hidden: &HashSet<String>, home_seen: bool) -> HomeVm {
        let mut genres = self.genre_cards();
        let genres_are_mixes = genres.is_empty();
        if genres_are_mixes {
            genres = self.mix_cards();
        }
        let quick = self.quick_cards();
        let releases = self.release_cards();
        let discover = self.discover_cards(hidden);
        let empty =
            quick.is_empty() && releases.is_empty() && genres.is_empty() && discover.is_empty();
        HomeVm {
            loading: empty && !home_seen,
            quick: Arc::from(quick),
            releases: Arc::from(releases),
            genres: Arc::from(genres),
            genres_are_mixes,
            discover: Arc::from(discover),
        }
    }
}
