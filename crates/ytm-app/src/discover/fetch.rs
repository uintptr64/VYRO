//! Candidate songs: what to ask YouTube Music for, politely.
//!
//! One request at a time, at most [`BUDGET`] per refresh. A block or bot check
//! ends the refresh and says so; any other odd answer only means fewer songs.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use ytm_api::testing::block_on;
use ytm_api::{
    ApiError, Cancellation, ExploreLink, ItemKind, MediaItem, MusicApi, PlayStop, Shelf, Track,
};
use ytm_recommend::{SongRef, Source};

use super::home::{self, Ask, Sample};

/// Requests per refresh.
pub const BUDGET: u32 = 12;
/// Seeds asked for in one refresh (each costs three requests).
pub const SEEDS: usize = 3;

/// What discovery asks the service for. `related` costs two requests.
pub trait CandidateApi: Send + Sync {
    /// Songs related to `video_id`.
    fn related(&self, video_id: &str, cancel: &Cancellation) -> Result<Vec<MediaItem>, ApiError>;
    /// Radio queue songs for `video_id`.
    fn radio(&self, video_id: &str, cancel: &Cancellation) -> Result<Vec<Track>, ApiError>;
    /// Chart shelves.
    fn charts(&self, cancel: &Cancellation) -> Result<Vec<Shelf>, ApiError>;
    /// New-release shelves.
    fn new_releases(&self, cancel: &Cancellation) -> Result<Vec<Shelf>, ApiError>;
    /// The moods and genres categories.
    fn categories(&self, _cancel: &Cancellation) -> Result<Vec<ExploreLink>, ApiError> {
        Ok(Vec::new())
    }
    /// One category's shelves.
    fn category(
        &self,
        _browse_id: &str,
        _params: Option<&str>,
        _cancel: &Cancellation,
    ) -> Result<Vec<Shelf>, ApiError> {
        Ok(Vec::new())
    }
    /// The songs of a playlist.
    fn playlist(&self, _id: &str, _cancel: &Cancellation) -> Result<Vec<Track>, ApiError> {
        Ok(Vec::new())
    }
    /// Whether the next request also loads the setup page.
    fn needs_setup(&self) -> bool {
        false
    }
}

/// The real calls.
pub struct ApiCandidates(pub Arc<dyn MusicApi>);

impl CandidateApi for ApiCandidates {
    fn needs_setup(&self) -> bool {
        self.0.needs_setup()
    }

    fn related(&self, video_id: &str, cancel: &Cancellation) -> Result<Vec<MediaItem>, ApiError> {
        block_on(self.0.related(video_id, cancel))
    }

    fn radio(&self, video_id: &str, cancel: &Cancellation) -> Result<Vec<Track>, ApiError> {
        let radio = format!("RDAMVM{video_id}");
        let page = block_on(self.0.queue(Some(video_id), Some(&radio), None, cancel))?;
        Ok(page.up_next.into_iter().map(|entry| entry.track).collect())
    }

    fn charts(&self, cancel: &Cancellation) -> Result<Vec<Shelf>, ApiError> {
        block_on(self.0.charts(cancel))
    }

    fn new_releases(&self, cancel: &Cancellation) -> Result<Vec<Shelf>, ApiError> {
        block_on(self.0.explore_detail("FEmusic_new_releases", None, cancel))
            .map(|page| page.shelves)
    }

    fn categories(&self, cancel: &Cancellation) -> Result<Vec<ExploreLink>, ApiError> {
        block_on(self.0.explore_detail("FEmusic_moods_and_genres", None, cancel))
            .map(|page| page.categories)
    }

    fn category(
        &self,
        browse_id: &str,
        params: Option<&str>,
        cancel: &Cancellation,
    ) -> Result<Vec<Shelf>, ApiError> {
        block_on(self.0.explore_detail(browse_id, params, cancel)).map(|page| page.shelves)
    }

    fn playlist(&self, id: &str, cancel: &Cancellation) -> Result<Vec<Track>, ApiError> {
        let page = block_on(self.0.queue(None, Some(id), None, cancel))?;
        Ok(page.current.into_iter().chain(page.up_next.into_iter().map(|e| e.track)).collect())
    }
}

/// What a refresh ended with.
#[derive(Debug, Default)]
pub struct Fetched {
    /// Candidates found in this refresh.
    pub found: Vec<(SongRef, Source)>,
    /// The new releases, as tiles.
    pub releases: Vec<MediaItem>,
    /// Requests used in this refresh.
    pub requests: u32,
    /// Whether the chart request succeeded.
    pub charts_done: bool,
    /// Bot check, block or rate limit: everything stops.
    pub blocked: Option<PlayStop>,
    /// Whether the service was unreachable.
    pub offline: bool,
}

/// What one refresh should ask for.
pub struct Plan {
    /// Seed video ids to ask related and radio for.
    pub seeds: Vec<String>,
    /// Whether to ask the charts.
    pub charts: bool,
    /// Pause between two requests.
    pub spacing: Duration,
}

enum Step {
    Charts,
    NewReleases,
    Related(String),
    Radio(String),
}

/// Whether an answer means everything stops.
fn stops(error: &ApiError) -> Option<PlayStop> {
    match error {
        ApiError::Server { status: 403, message } if message.contains("bot check") => {
            Some(PlayStop::BotCheck)
        }
        ApiError::RateLimited { .. } | ApiError::Server { status: 403 | 429, .. } => {
            Some(PlayStop::Block)
        }
        _ => None,
    }
}

/// One genre run of at most `budget` requests, `spacing` apart.
pub fn sample(
    api: &dyn CandidateApi,
    ask: &Ask,
    spacing: Duration,
    cancel: &Cancellation,
    budget: u32,
    allow: &dyn Fn(u32) -> bool,
) -> (Sample, Option<PlayStop>) {
    let mut out = Sample::default();
    let mut used = 0;
    let mut go = || {
        let cost = 1 + u32::from(api.needs_setup());
        if used >= budget || cancel.is_cancelled() {
            return false;
        }
        if used > 0 {
            std::thread::sleep(spacing);
        }
        used += 1;
        allow(cost)
    };
    let failed = |error: ApiError| {
        ytm_log::debug!("no genre sample: {error}");
        stops(&error)
    };
    let Ask::Category { key, browse_id, params } = ask else {
        if go() {
            match api.categories(cancel) {
                Ok(links) => out.categories = Some(links),
                Err(error) => return (out, failed(error)),
            }
        }
        return (out, None);
    };
    if !go() {
        return (out, None);
    }
    let shelves = match api.category(browse_id, params.as_deref(), cancel) {
        Ok(shelves) => shelves,
        Err(error) => return (out, failed(error)),
    };
    out.key = Some(key.clone());
    let mut found = BTreeSet::new();
    for item in shelves.iter().flat_map(|shelf| &shelf.items) {
        found.extend(home::names(&item.subtitle));
        if item.kind == ItemKind::Playlist {
            out.playlists.push(item.playlist_id.clone().unwrap_or_else(|| item.id.clone()));
            if out.covers.len() < 4 {
                out.covers.extend(item.artwork.clone());
            }
        }
    }
    // The tiles named too few: one playlist says who is in this genre.
    if found.len() < home::ENOUGH_NAMES
        && let Some(list) = out.playlists.first().cloned()
        && go()
    {
        match api.playlist(list.strip_prefix("VL").unwrap_or(&list), cancel) {
            Ok(tracks) => found
                .extend(tracks.iter().flat_map(|t| &t.artists).map(|artist| artist.name.clone())),
            Err(error) => {
                let stop = failed(error);
                out.artists = found.into_iter().collect();
                return (out, stop);
            }
        }
    }
    out.artists = found.into_iter().collect();
    (out, None)
}

/// Runs the plan. `allow` is asked, with the number of requests, before every
/// step; it counts them against the hourly limit.
pub fn run(
    api: &dyn CandidateApi,
    plan: &Plan,
    cancel: &Cancellation,
    allow: &dyn Fn(u32) -> bool,
) -> Fetched {
    let mut steps = Vec::new();
    for seed in plan.seeds.iter().take(SEEDS) {
        steps.push(Step::Related(seed.clone()));
        steps.push(Step::Radio(seed.clone()));
    }
    if plan.charts {
        steps.push(Step::Charts);
    }
    steps.push(Step::NewReleases);

    let mut out = Fetched::default();
    for step in steps {
        let cost = if matches!(step, Step::Related(_)) { 2 } else { 1 };
        if out.requests + cost > BUDGET || cancel.is_cancelled() {
            break;
        }
        if out.requests > 0 {
            std::thread::sleep(plan.spacing);
        }
        let cost = cost + u32::from(api.needs_setup());
        if !allow(cost) {
            break;
        }
        out.requests += cost;
        let result = match &step {
            Step::Related(seed) => api.related(seed, cancel).map(|items| {
                let source = Source::Related { seed: seed.clone() };
                out.found
                    .extend(items.iter().filter_map(from_item).map(|song| (song, source.clone())));
            }),
            Step::Radio(seed) => api.radio(seed, cancel).map(|tracks| {
                let source = Source::Radio { seed: seed.clone() };
                out.found.extend(tracks.iter().map(from_track).map(|song| (song, source.clone())));
            }),
            Step::Charts => api.charts(cancel).map(|shelves| {
                out.charts_done = true;
                for shelf in &shelves {
                    for (rank, song) in shelf.items.iter().filter_map(from_item).enumerate() {
                        let source =
                            Source::Chart { list: shelf.title.clone(), rank: rank as u32 + 1 };
                        out.found.push((song, source));
                    }
                }
            }),
            Step::NewReleases => api.new_releases(cancel).map(|shelves| {
                let songs = shelves.iter().flat_map(|shelf| &shelf.items).filter_map(from_item);
                out.found.extend(songs.map(|song| (song, Source::NewRelease)));
                out.releases = shelves.into_iter().flat_map(|shelf| shelf.items).collect();
            }),
        };
        match result {
            Ok(()) => {}
            Err(error) if stops(&error).is_some() => {
                out.blocked = stops(&error);
                break;
            }
            Err(ApiError::Offline | ApiError::Network(_)) => {
                out.offline = true;
                break;
            }
            Err(ApiError::Cancelled | ApiError::SessionExpired) => break,
            Err(error) => ytm_log::debug!("fewer suggestions: {error}"),
        }
    }
    out
}

/// A playable song from a tile.
pub fn from_item(item: &MediaItem) -> Option<SongRef> {
    let video_id = item.video_id.as_ref().filter(|id| !id.is_empty())?;
    if !item.kind.is_playable() || item.kind == ItemKind::Episode {
        return None;
    }
    // "Song • Artist • Album": the first part that is not a type label.
    let artist = item
        .subtitle
        .split('•')
        .map(str::trim)
        .find(|part| !part.is_empty() && !matches!(*part, "Song" | "Video"))
        .unwrap_or_default();
    Some(SongRef {
        video_id: video_id.clone(),
        title: item.title.clone(),
        artists: vec![(None, artist.to_owned())],
        album: None,
        duration_secs: item.duration_secs,
        artwork_url: item.artwork.as_ref().and_then(|a| a.url_str()).map(str::to_owned),
        explicit: item.explicit,
    })
}

/// Builds a recommendation song reference from a track.
pub fn from_track(track: &Track) -> SongRef {
    SongRef {
        video_id: track.video_id.clone(),
        title: track.title.clone(),
        artists: track.artists.iter().map(|a| (a.id.clone(), a.name.clone())).collect(),
        album: track.album.as_ref().map(|a| (a.id.clone(), a.title.clone())),
        duration_secs: track.duration_secs,
        artwork_url: track.artwork.as_ref().and_then(|a| a.url_str()).map(str::to_owned),
        explicit: track.explicit,
    }
}
