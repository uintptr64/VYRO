//! A small bounded cache, so scrolling the lyrics tab or pausing and resuming does not refetch.
//!
//! The original had no cache at all: every store change that changed the lyrics browse id
//! refetched, and it refetched again when the tab was re-selected after being left. For a
//! 650 KiB response per track that is a lot of traffic for no reason, and the anonymous
//! endpoint is exactly the kind of thing that starts refusing clients that hammer it.
//!
//! Design choices, in the order they matter:
//!
//! * **Bounded by entry count and total bytes.** A cache that only counts entries can be made
//!   to hold hundreds of megabytes by a handful of long songs.
//! * **LRU by last access,** because the interesting entries are the current track and the one
//!   the user just came back from, not the first ten of the session.
//! * **"No lyrics" is cached too.** A track without lyrics is the most repeated negative
//!   answer there is: every revisit would otherwise ask again and be told no again. The entry
//!   carries a short lifetime for exactly that reason.
//! * **Insertion never evicts the entry being inserted.** A single document larger than the
//!   byte budget is still stored (and evicts everything else), otherwise a long song could
//!   never be cached at all.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::model::Lyrics;

/// The default number of lyric documents kept.
pub const DEFAULT_MAX_ENTRIES: usize = 8;

/// The default total budget: generous enough for eight long songs, small enough to be
/// irrelevant next to the webview's own memory.
pub const DEFAULT_MAX_BYTES: usize = 12 * 1024 * 1024;

/// How long "this track has no lyrics" is remembered (in milliseconds of wall clock).
pub const EMPTY_TTL_MS: u64 = 10 * 60 * 1000;

/// What a cache entry holds.
#[derive(Debug, Clone, PartialEq)]
enum Entry {
    /// A lyrics document.
    Lyrics { document: Lyrics, bytes: usize },
    /// A cached "no lyrics" answer, with the time it was stored.
    Empty { stored_ms: u64 },
}

/// How many entries and how many bytes the cache may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheLimits {
    /// Maximum number of entries.
    pub max_entries: usize,
    /// Maximum total size of the stored documents, as measured by their JSON length.
    pub max_bytes: usize,
    /// How long a "no lyrics" answer stays valid.
    pub empty_ttl_ms: u64,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_bytes: DEFAULT_MAX_BYTES,
            empty_ttl_ms: EMPTY_TTL_MS,
        }
    }
}

/// What [`LyricsCache::get`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum CacheLookup {
    /// The document is cached.
    Hit(Lyrics),
    /// The track is known to have no lyrics.
    KnownEmpty,
    /// Nothing is cached for this id.
    Miss,
}

/// A bounded LRU cache of lyrics documents.
#[derive(Debug)]
pub struct LyricsCache {
    limits: CacheLimits,
    state: Mutex<State>,
    hits: Mutex<Counters>,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// Access order, most recently used last.
    order: Vec<String>,
    bytes: usize,
}

#[derive(Debug, Default, Clone, Copy)]
struct Counters {
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl LyricsCache {
    /// A cache with the default limits.
    pub fn new() -> Self {
        Self::with_limits(CacheLimits::default())
    }

    /// A cache with explicit limits.
    pub fn with_limits(limits: CacheLimits) -> Self {
        Self {
            limits: CacheLimits {
                max_entries: limits.max_entries.max(1),
                max_bytes: limits.max_bytes.max(1),
                empty_ttl_ms: limits.empty_ttl_ms,
            },
            state: Mutex::new(State::default()),
            hits: Mutex::new(Counters::default()),
        }
    }

    /// The limits in force.
    pub fn limits(&self) -> CacheLimits {
        self.limits
    }

    /// Looks `id` up, marking it most recently used on a hit.
    pub fn get(&self, id: &str, now_ms: u64) -> CacheLookup {
        let mut state = self.lock();
        let Some(entry) = state.entries.get(id) else {
            self.count(false);
            return CacheLookup::Miss;
        };
        let expired = matches!(entry, Entry::Empty { stored_ms }
            if now_ms.saturating_sub(*stored_ms) >= self.limits.empty_ttl_ms);
        if expired {
            state.remove(id);
            self.count(false);
            return CacheLookup::Miss;
        }
        let found = match entry {
            Entry::Lyrics { document, .. } => CacheLookup::Hit(document.clone()),
            Entry::Empty { .. } => CacheLookup::KnownEmpty,
        };
        state.touch(id);
        self.count(true);
        found
    }

    /// Stores a document. `None` stores a "no lyrics" answer.
    pub fn insert(&self, id: &str, document: Option<Lyrics>, now_ms: u64) {
        let entry = match document {
            Some(document) => {
                let bytes = serde_json::to_string(&document).map(|json| json.len()).unwrap_or(0);
                Entry::Lyrics { document, bytes }
            }
            None => Entry::Empty { stored_ms: now_ms },
        };
        let mut state = self.lock();
        state.remove(id);
        state.bytes += entry.bytes();
        state.entries.insert(id.to_owned(), entry);
        state.order.push(id.to_owned());
        let evicted = state.evict_to_limits(self.limits);
        drop(state);
        if evicted > 0
            && let Ok(mut counters) = self.hits.lock()
        {
            counters.evictions += evicted;
        }
    }

    /// Removes one entry.
    pub fn remove(&self, id: &str) -> bool {
        self.lock().remove(id)
    }

    /// Empties the cache.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.entries.clear();
        state.order.clear();
        state.bytes = 0;
    }

    /// How many entries are stored.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The stored bytes, as measured on insertion.
    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// `(hits, misses)` since construction.
    pub fn counters(&self) -> (u64, u64) {
        self.hits.lock().map(|counters| (counters.hits, counters.misses)).unwrap_or((0, 0))
    }

    /// How many entries were evicted to stay inside the limits.
    pub fn evictions(&self) -> u64 {
        self.hits.lock().map(|counters| counters.evictions).unwrap_or(0)
    }

    /// The ids in the cache, least recently used first.
    pub fn ids(&self) -> Vec<String> {
        self.lock().order.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn count(&self, hit: bool) {
        if let Ok(mut counters) = self.hits.lock() {
            if hit {
                counters.hits += 1;
            } else {
                counters.misses += 1;
            }
        }
    }
}

impl Default for LyricsCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Entry {
    fn bytes(&self) -> usize {
        match self {
            Entry::Lyrics { bytes, .. } => *bytes,
            Entry::Empty { .. } => 0,
        }
    }
}

impl State {
    fn touch(&mut self, id: &str) {
        if let Some(position) = self.order.iter().position(|candidate| candidate == id) {
            let id = self.order.remove(position);
            self.order.push(id);
        }
    }

    fn remove(&mut self, id: &str) -> bool {
        let Some(entry) = self.entries.remove(id) else {
            return false;
        };
        self.bytes = self.bytes.saturating_sub(entry.bytes());
        self.order.retain(|candidate| candidate != id);
        true
    }

    fn evict_to_limits(&mut self, limits: CacheLimits) -> u64 {
        // Never evict the entry just inserted (the last one in `order`), even if it alone is
        // larger than the byte budget.
        let mut evicted = 0;
        while self.entries.len() > limits.max_entries || self.bytes > limits.max_bytes {
            if self.order.len() <= 1 {
                break;
            }
            let oldest = self.order[0].clone();
            self.remove(&oldest);
            evicted += 1;
        }
        evicted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LyricLine;

    fn document(id: &str, lines: usize) -> Lyrics {
        Lyrics::Timed(crate::model::TimedLyrics {
            video_id: id.to_owned(),
            source: Some("Source".into()),
            lines: (0..lines)
                .map(|index| LyricLine {
                    text: format!("line {index} {}", "x".repeat(40)),
                    start_ms: index as u64 * 1000,
                    end_ms: index as u64 * 1000 + 900,
                })
                .collect(),
        })
    }

    #[test]
    fn a_stored_document_is_found_and_counted() {
        let cache = LyricsCache::new();
        assert_eq!(cache.get("a", 0), CacheLookup::Miss);
        cache.insert("a", Some(document("a", 3)), 0);
        assert!(matches!(cache.get("a", 0), CacheLookup::Hit(_)));
        assert_eq!(cache.counters(), (1, 1));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn a_no_lyrics_answer_is_cached_and_expires() {
        let cache = LyricsCache::new();
        cache.insert("a", None, 1_000);
        assert_eq!(cache.get("a", 2_000), CacheLookup::KnownEmpty);
        // Just before the TTL.
        assert_eq!(cache.get("a", 1_000 + EMPTY_TTL_MS - 1), CacheLookup::KnownEmpty);
        // At the TTL it is gone, so a track that gained lyrics is refetched.
        assert_eq!(cache.get("a", 1_000 + EMPTY_TTL_MS), CacheLookup::Miss);
        assert!(cache.is_empty());
    }

    #[test]
    fn the_entry_limit_evicts_the_least_recently_used() {
        let cache = LyricsCache::with_limits(CacheLimits {
            max_entries: 2,
            max_bytes: usize::MAX,
            ..CacheLimits::default()
        });
        cache.insert("a", Some(document("a", 1)), 0);
        cache.insert("b", Some(document("b", 1)), 0);
        // Touch "a", so "b" becomes the least recently used.
        assert!(matches!(cache.get("a", 0), CacheLookup::Hit(_)));
        cache.insert("c", Some(document("c", 1)), 0);
        assert_eq!(cache.ids(), vec!["a".to_owned(), "c".to_owned()]);
        assert_eq!(cache.get("b", 0), CacheLookup::Miss);
        assert_eq!(cache.evictions(), 1);
    }

    #[test]
    fn the_byte_limit_evicts_until_it_fits() {
        let single = serde_json::to_string(&document("a", 8)).map(|json| json.len()).unwrap();
        let cache = LyricsCache::with_limits(CacheLimits {
            max_entries: 100,
            max_bytes: single * 2,
            ..CacheLimits::default()
        });
        for id in ["a", "b", "c", "d"] {
            cache.insert(id, Some(document(id, 8)), 0);
        }
        assert!(cache.bytes() <= single * 2, "bytes: {} limit: {}", cache.bytes(), single * 2);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.ids(), vec!["c".to_owned(), "d".to_owned()]);
    }

    #[test]
    fn a_document_larger_than_the_budget_is_still_cached() {
        let cache = LyricsCache::with_limits(CacheLimits {
            max_entries: 4,
            max_bytes: 10,
            ..CacheLimits::default()
        });
        cache.insert("small", Some(document("small", 1)), 0);
        cache.insert("huge", Some(document("huge", 50)), 0);
        assert!(matches!(cache.get("huge", 0), CacheLookup::Hit(_)));
        assert!(!cache.is_empty(), "the entry just inserted is never evicted");
    }

    #[test]
    fn inserting_the_same_id_twice_does_not_double_count_bytes() {
        let cache = LyricsCache::new();
        cache.insert("a", Some(document("a", 5)), 0);
        let first = cache.bytes();
        cache.insert("a", Some(document("a", 5)), 0);
        assert_eq!(cache.bytes(), first);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.ids(), vec!["a".to_owned()]);
    }

    #[test]
    fn a_removed_or_cleared_entry_is_a_miss() {
        let cache = LyricsCache::new();
        cache.insert("a", Some(document("a", 1)), 0);
        assert!(cache.remove("a"));
        assert!(!cache.remove("a"));
        assert_eq!(cache.get("a", 0), CacheLookup::Miss);
        cache.insert("b", Some(document("b", 1)), 0);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn a_cache_with_zero_limits_still_holds_one_entry() {
        let cache =
            LyricsCache::with_limits(CacheLimits { max_entries: 0, max_bytes: 0, empty_ttl_ms: 0 });
        assert_eq!(cache.limits().max_entries, 1);
        cache.insert("a", Some(document("a", 1)), 0);
        assert!(matches!(cache.get("a", 0), CacheLookup::Hit(_)));
    }

    #[test]
    fn the_default_limits_are_the_documented_ones() {
        let limits = CacheLimits::default();
        assert_eq!(limits.max_entries, 8);
        assert_eq!(limits.max_bytes, 12 * 1024 * 1024);
        assert_eq!(limits.empty_ttl_ms, 600_000);
    }
}
