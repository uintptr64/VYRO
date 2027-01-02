//! Pages already loaded, kept so that going back to one shows it at once.
//!
//! The pages belong to one account: another one, or a sign-out, drops them all.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ytm_api::LikeState;
use ytm_ui::{LoadedPage, Route};

/// Most pages kept.
pub const MAX_PAGES: usize = 24;
/// Most bytes kept, counted as the pages' JSON.
pub const MAX_BYTES: usize = 6 * 1024 * 1024;
/// A page fetched this recently is not loaded ahead again when the pointer
/// rests on its tab, and not asked for again on a visit, so that going back and
/// forth between tabs does not send a request each time.
pub const FRESH: Duration = Duration::from_secs(30);
/// A page with further pages added is not replaced by its first one for this long.
pub const EXTENDED_FRESH: Duration = Duration::from_secs(10 * 60);

struct Entry {
    page: LoadedPage,
    bytes: usize,
    used: u64,
    /// `None`: from disk, or something was changed since.
    fetched: Option<Instant>,
    /// For a copy from disk: how old it was, and when it was read.
    disk: Option<(Duration, Instant)>,
    extended: bool,
    /// A different answer to a quiet refresh, and its bytes (counted in
    /// `bytes`): shown at the next visit, never under the user's eyes.
    held: Option<(LoadedPage, usize)>,
    /// The user changed something this page may list: the next answer is
    /// shown as it comes, not held.
    changed: bool,
}

impl Entry {
    fn forget_age(&mut self) {
        self.fetched = None;
        self.disk = None;
        self.extended = false;
    }
}

impl Pages {
    /// The held answer is out of date: the next visit asks again.
    fn drop_held(&mut self, route: &Route) {
        if let Some(entry) = self.entries.get_mut(route)
            && let Some((_, bytes)) = entry.held.take()
        {
            entry.bytes -= bytes;
            self.bytes -= bytes;
            entry.forget_age();
        }
    }

    fn prune(&mut self) {
        while self.entries.len() > 1 && (self.entries.len() > MAX_PAGES || self.bytes > MAX_BYTES) {
            let oldest = self.entries.iter().min_by_key(|(_, e)| e.used).map(|(r, _)| r.clone());
            let Some(oldest) = oldest else { break };
            self.remove(&oldest);
        }
    }

    /// Takes the answer to a quiet refresh of a page that may be on screen.
    /// The shown copy stays; a different answer waits for the next visit.
    /// Returns whether one is now waiting.
    pub fn hold(&mut self, route: &Route, page: &LoadedPage) -> bool {
        let used = self.tick();
        let Some(entry) = self.entries.get_mut(route) else { return false };
        if entry.extended && entry.fetched.is_some_and(|at| at.elapsed() < EXTENDED_FRESH) {
            return false;
        }
        entry.used = used;
        entry.fetched = Some(Instant::now());
        if let Some((_, bytes)) = entry.held.take() {
            entry.bytes -= bytes;
            self.bytes -= bytes;
        }
        if entry.page == *page {
            return false;
        }
        let bytes = size(page);
        entry.held = Some((page.clone(), bytes));
        entry.bytes += bytes;
        self.bytes += bytes;
        self.prune();
        true
    }
}

/// The pages kept, newest use last.
#[derive(Default)]
pub struct Pages {
    entries: HashMap<Route, Entry>,
    owner: Option<String>,
    bytes: usize,
    clock: u64,
}

fn size(page: &LoadedPage) -> usize {
    let json = match page {
        LoadedPage::Home(p) => serde_json::to_vec(p),
        LoadedPage::Explore(p) => serde_json::to_vec(p),
        LoadedPage::Search(p) => serde_json::to_vec(p),
        LoadedPage::Artist(p) => serde_json::to_vec(p),
        LoadedPage::Album(p) => serde_json::to_vec(p),
        LoadedPage::Playlist(p) => serde_json::to_vec(p),
        LoadedPage::Library(p) => serde_json::to_vec(p),
        LoadedPage::History(p) => serde_json::to_vec(p),
        LoadedPage::Queue(p) => serde_json::to_vec(p),
        LoadedPage::Lyrics(p) => serde_json::to_vec(p),
    };
    json.map_or(MAX_BYTES, |json| json.len())
}

impl Pages {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// For a hidden window: keeps Home and `shown`, drops the rest and what
    /// was held back for a later visit. They are fetched again when visited.
    pub fn shed(&mut self, shown: &Route) {
        self.entries.retain(|route, _| *route == Route::Home || route == shown);
        self.bytes = 0;
        for entry in self.entries.values_mut() {
            if let Some((_, bytes)) = entry.held.take() {
                entry.bytes -= bytes;
            }
            self.bytes += entry.bytes;
        }
        self.entries.shrink_to_fit();
    }

    /// How many pages are kept and their bytes.
    pub fn held(&self) -> (usize, usize) {
        (self.entries.len(), self.bytes)
    }

    /// The account the pages are for. Another one drops what is kept.
    pub fn set_owner(&mut self, owner: &str) {
        if self.owner.as_deref().is_some_and(|kept| kept != owner) {
            self.clear();
        }
        self.owner = Some(owner.to_owned());
    }

    /// The account the kept pages belong to, once known.
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// Drops everything.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
        self.owner = None;
    }

    /// Keeps a page just fetched.
    pub fn insert(&mut self, route: Route, page: LoadedPage) {
        self.put(route, page, Some(Instant::now()));
    }

    /// Keeps a copy read from disk, `age` old when known. It is shown and
    /// then asked for again.
    pub fn insert_from_disk(&mut self, route: Route, page: LoadedPage, age: Option<Duration>) {
        self.put(route.clone(), page, None);
        if let Some(entry) = self.entries.get_mut(&route) {
            entry.disk = age.map(|age| (age, Instant::now()));
        }
    }

    fn put(&mut self, route: Route, page: LoadedPage, fetched: Option<Instant>) {
        let bytes = size(&page);
        self.remove(&route);
        let used = self.tick();
        self.bytes += bytes;
        let entry = Entry {
            page,
            bytes,
            used,
            fetched,
            disk: None,
            extended: false,
            held: None,
            changed: false,
        };
        self.entries.insert(route, entry);
        self.prune();
    }

    /// Keeps a page that a further page was added to.
    pub fn extend(&mut self, route: Route, page: LoadedPage) {
        self.put(route.clone(), page, Some(Instant::now()));
        if let Some(entry) = self.entries.get_mut(&route) {
            entry.extended = true;
        }
    }

    /// The page kept for `route`.
    pub fn get(&self, route: &Route) -> Option<&LoadedPage> {
        self.entries.get(route).map(|e| &e.page)
    }

    /// The page kept for `route`, to change it in place.
    pub fn get_mut(&mut self, route: &Route) -> Option<&mut LoadedPage> {
        self.drop_held(route);
        self.entries.get_mut(route).map(|e| &mut e.page)
    }

    /// What the user did changed `route`: ask again and show the answer.
    pub fn changed(&mut self, route: &Route) {
        self.stale(route);
        if let Some(entry) = self.entries.get_mut(route) {
            entry.changed = true;
        }
    }

    /// Whether an answer for `route` may be held behind the shown copy: there
    /// is one, and the user changed nothing since it was asked for.
    pub fn may_hold(&self, route: &Route) -> bool {
        self.entries.get(route).is_some_and(|entry| !entry.changed)
    }

    /// Whether a page is kept for `route`.
    pub fn contains_key(&self, route: &Route) -> bool {
        self.entries.contains_key(route)
    }

    /// Forgets one page.
    pub fn remove(&mut self, route: &Route) {
        if let Some(entry) = self.entries.remove(route) {
            self.bytes -= entry.bytes;
        }
    }

    /// The page to show on a visit, and whether to ask for it again.
    pub fn show(&mut self, route: &Route) -> Option<(LoadedPage, bool)> {
        let used = self.tick();
        let entry = self.entries.get_mut(route)?;
        entry.used = used;
        if let Some((page, bytes)) = entry.held.take() {
            // The answer takes the place of the copy it was held behind.
            let old = entry.bytes - bytes;
            entry.page = page;
            entry.bytes = bytes;
            self.bytes -= old;
        }
        // A first page would not replace the further ones: not worth asking.
        let within = if entry.extended { EXTENDED_FRESH } else { FRESH };
        let refresh = !entry.fetched.is_some_and(|at| at.elapsed() < within);
        Some((entry.page.clone(), refresh))
    }

    /// Whether the copy was fetched less than `within` ago.
    pub fn fetched_within(&self, route: &Route, within: Duration) -> bool {
        self.entries.get(route).is_some_and(|entry| {
            let age = entry
                .fetched
                .map(|at| at.elapsed())
                .or_else(|| entry.disk.map(|(age, read)| age.saturating_add(read.elapsed())));
            age.is_some_and(|age| age < within)
        })
    }

    /// Takes the result of a background refresh: whether the page changed and
    /// should be shown. A page extended meanwhile is left as it is.
    pub fn refreshed(&mut self, route: &Route, page: &LoadedPage) -> bool {
        if let Some(entry) = self.entries.get_mut(route) {
            let just_extended =
                entry.extended && entry.fetched.is_some_and(|at| at.elapsed() < EXTENDED_FRESH);
            if just_extended {
                return false;
            }
            if entry.page == *page {
                entry.fetched = Some(Instant::now());
                entry.changed = false;
                return false;
            }
        }
        self.insert(route.clone(), page.clone());
        true
    }

    /// Something was changed on the account: every copy is asked for again.
    pub fn mark_stale(&mut self) {
        let held: Vec<Route> = self.entries.keys().cloned().collect();
        for route in held {
            self.drop_held(&route);
        }
        for (route, entry) in &mut self.entries {
            entry.forget_age();
            // Home applies the user's changes itself and is not swapped.
            entry.changed = *route != Route::Home;
        }
    }

    /// The copy of `route` is out of date, or asking for it again failed: the
    /// next visit asks, however recent the last answer was.
    pub fn stale(&mut self, route: &Route) {
        self.drop_held(route);
        if let Some(entry) = self.entries.get_mut(route) {
            entry.forget_age();
        }
    }

    /// The routes kept.
    pub fn keys(&self) -> impl Iterator<Item = &Route> {
        self.entries.keys()
    }

    /// The pages kept.
    pub fn iter(&self) -> impl Iterator<Item = (&Route, &LoadedPage)> {
        self.entries.iter().map(|(route, entry)| (route, &entry.page))
    }

    /// Pages and bytes kept.
    pub fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.bytes)
    }

    /// Puts a rating made since into the songs of the kept pages.
    pub fn rate(&mut self, video_id: &str, like: LikeState) {
        let set = |track: &mut ytm_api::Track| {
            if track.video_id == video_id {
                track.like = like;
            }
        };
        // A held answer may predate the rating.
        let routes: Vec<Route> = self.entries.keys().cloned().collect();
        for route in routes {
            self.drop_held(&route);
        }
        for entry in self.entries.values_mut() {
            match &mut entry.page {
                LoadedPage::Playlist(p) => p.tracks.iter_mut().for_each(set),
                LoadedPage::Album(p) => p.tracks.iter_mut().for_each(set),
                LoadedPage::Artist(p) => p.top_tracks.iter_mut().for_each(set),
                LoadedPage::Library(p) => p.tracks.iter_mut().for_each(set),
                LoadedPage::History(p) => {
                    p.groups.iter_mut().flat_map(|g| g.tracks.iter_mut()).for_each(set);
                }
                LoadedPage::Queue(p) => {
                    p.current.iter_mut().for_each(set);
                    p.up_next.iter_mut().map(|e| &mut e.track).for_each(set);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_api::{HomePage, Shelf};

    fn home(title: &str) -> LoadedPage {
        let shelf =
            Shelf { title: title.into(), subtitle: None, items: Vec::new(), continuation: None };
        LoadedPage::Home(HomePage { shelves: vec![shelf], continuation: None })
    }

    #[test]
    fn hiding_keeps_home_and_the_page_shown_and_counts_what_is_left() {
        let mut pages = Pages::default();
        for route in [Route::Home, Route::Explore, Route::History] {
            pages.insert(route, home("mine"));
        }
        let one = pages.bytes / 3;
        pages.shed(&Route::Explore);
        assert_eq!(pages.held(), (2, 2 * one));
        assert!(pages.contains_key(&Route::Home) && pages.contains_key(&Route::Explore));
    }

    #[test]
    fn a_visit_asks_again_after_thirty_seconds_or_when_out_of_date() {
        let mut pages = Pages::default();
        pages.insert(Route::Home, home("mine"));
        let refresh = |pages: &mut Pages| pages.show(&Route::Home).expect("kept").1;
        let age = |pages: &mut Pages, by: Duration| {
            let at = Instant::now().checked_sub(by).expect("uptime");
            pages.entries.get_mut(&Route::Home).expect("kept").fetched = Some(at);
        };
        assert!(!refresh(&mut pages));
        age(&mut pages, FRESH - Duration::from_secs(1));
        assert!(!refresh(&mut pages));
        age(&mut pages, FRESH);
        assert!(refresh(&mut pages));
        // The same answer again is recent again.
        assert!(!pages.refreshed(&Route::Home, &home("mine")));
        assert!(!refresh(&mut pages));
        pages.stale(&Route::Home);
        assert!(refresh(&mut pages));
        pages.insert(Route::Home, home("mine"));
        pages.mark_stale();
        assert!(refresh(&mut pages));
        pages.insert_from_disk(Route::Home, home("mine"), Some(Duration::ZERO));
        assert!(refresh(&mut pages), "a copy from disk is read again");
    }

    #[test]
    fn a_held_answer_waits_for_the_next_visit_and_is_counted_and_pruned() {
        let mut pages = Pages::default();
        pages.insert(Route::Home, home("old"));
        let one = pages.stats().1;
        assert!(!pages.hold(&Route::Home, &home("old")), "the same answer is nothing");
        assert!(pages.hold(&Route::Home, &home("new")));
        assert_eq!(pages.get(&Route::Home), Some(&home("old")), "what is shown stays");
        assert_eq!(pages.stats(), (1, one * 2));
        assert_eq!(pages.show(&Route::Home), Some((home("new"), false)));
        assert_eq!(pages.stats(), (1, one));
        assert!(pages.hold(&Route::Home, &home("two")));
        pages.mark_stale();
        assert_eq!(pages.show(&Route::Home), Some((home("new"), true)), "a write drops it");
        assert_eq!(pages.stats(), (1, one));
        // Filling the cache never takes the page in use before older ones.
        for i in 0..MAX_PAGES - 1 {
            pages.insert(Route::Artist { id: i.to_string() }, home("x"));
        }
        pages.show(&Route::Home);
        pages.insert(Route::Explore, home("x"));
        assert!(pages.contains_key(&Route::Home));
        assert_eq!(pages.stats().0, MAX_PAGES);
    }

    #[test]
    fn another_account_sees_nothing() {
        let mut pages = Pages::default();
        pages.set_owner("a");
        pages.insert(Route::Home, home("mine"));
        pages.set_owner("a");
        assert!(pages.contains_key(&Route::Home));
        pages.set_owner("b");
        assert!(pages.show(&Route::Home).is_none());
        assert_eq!(pages.stats(), (0, 0));
    }

    #[test]
    fn the_oldest_go_first_at_either_limit() {
        let mut pages = Pages::default();
        for i in 0..MAX_PAGES + 3 {
            pages.insert(Route::Artist { id: i.to_string() }, home("x"));
        }
        assert_eq!(pages.stats().0, MAX_PAGES);
        assert!(!pages.contains_key(&Route::Artist { id: "0".into() }));
        let big = "y".repeat(MAX_BYTES / 2);
        for i in 0..3 {
            pages.insert(Route::Album { id: i.to_string() }, home(&big));
        }
        assert!(pages.stats().1 <= MAX_BYTES);
    }

    #[test]
    fn a_page_is_replaced_only_when_it_differs() {
        let mut pages = Pages::default();
        pages.insert(Route::Home, home("x"));
        assert!(!pages.show(&Route::Home).expect("kept").1, "just fetched");
        assert!(!pages.refreshed(&Route::Home, &home("x")), "unchanged is not shown");
        pages.mark_stale();
        assert!(pages.show(&Route::Home).expect("kept").1);
        assert!(pages.refreshed(&Route::Home, &home("new")));
        pages.extend(Route::Home, home("longer"));
        assert!(!pages.show(&Route::Home).expect("kept").1);
        assert!(!pages.refreshed(&Route::Home, &home("new")), "loaded further pages stay");
    }
}
