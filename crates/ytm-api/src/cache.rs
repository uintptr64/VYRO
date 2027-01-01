//! Versioned on-disk snapshot of the last home page for the first frame.
//!
//! The snapshot is written atomically, capped at 4 MiB, tied to the account by
//! a non-reversible SHA-256 key, and ignored when corrupt or written by another
//! cache version. It contains only the public [`HomePage`] model: never a
//! cookie, token or header. The app calls [`HomeCache::clear`] on sign-out.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::client::auth::{cookie_value, hex_lower};
use crate::model::HomePage;
use crate::session::Session;

/// Current snapshot format version. Older or newer versions are ignored.
pub const CACHE_VERSION: u32 = 1;

/// Hard cap on the serialized snapshot size (4 MiB).
pub const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// File name inside the application's cache directory.
pub const HOME_CACHE_FILE: &str = "home-cache.json";

/// Why a snapshot could not be written.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// The snapshot exceeded [`MAX_CACHE_BYTES`].
    #[error("home cache snapshot is {0} bytes, over the {MAX_CACHE_BYTES} byte cap")]
    TooLarge(usize),
    /// The snapshot could not be encoded.
    #[error("could not encode home cache snapshot: {0}")]
    Encode(String),
    /// The snapshot could not be written or cleared.
    #[error("could not write home cache snapshot: {0}")]
    Io(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    version: u32,
    account_key: String,
    saved_at_ms: u64,
    home: HomePage,
}

/// Held while a snapshot is written or removed. Writes of one file share a
/// temporary name, and a clean-up must not delete it (or a snapshot that has
/// just replaced the one it looked at) under a running save.
static FILES: Mutex<()> = Mutex::new(());

fn files() -> MutexGuard<'static, ()> {
    FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A home-page snapshot file.
#[derive(Debug, Clone)]
pub struct HomeCache {
    path: PathBuf,
}

impl HomeCache {
    /// Creates a cache handle for `path` (the snapshot file path).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The per-user snapshot path derived from the single application identity
    /// (`ytm_core::identity::cache_dir()/home-cache.json`).
    pub fn default_path() -> Option<PathBuf> {
        ytm_core::identity::cache_dir().map(|dir| dir.join(HOME_CACHE_FILE))
    }

    /// Creates a cache handle in the application's identity cache directory.
    pub fn for_user() -> Option<Self> {
        Self::default_path().map(Self::new)
    }

    /// The snapshot file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Non-reversible cache key for the session's account.
    ///
    /// Prefers the stable channel id / handle, then the stable `SAPISID` cookie
    /// value hashed with SHA-256, then the full cookie header hashed. A display
    /// name alone is never used because two accounts can share one. Only the
    /// hex digest is ever written; the cookie or account id is not.
    pub fn account_key(session: &Session) -> String {
        let identity = if !session.is_signed_in() {
            "signed-out".to_owned()
        } else if let Some(channel_id) = session
            .account()
            .and_then(|account| account.channel_id.as_deref())
            .filter(|id| !id.is_empty())
        {
            format!("channel:{channel_id}")
        } else if let Some(handle) = session
            .account()
            .and_then(|account| account.handle.as_deref())
            .filter(|h| !h.is_empty())
        {
            format!("handle:{handle}")
        } else if let Some(id) = session
            .account()
            .and_then(|account| account.datasync_id.as_deref())
            .filter(|id| !id.is_empty())
        {
            format!("datasync:{id}")
        } else if let Some(sapisid) = cookie_value(session.cookie_header(), "SAPISID") {
            format!("sapisid:{sapisid}")
        } else if let Some(sapisid) = cookie_value(session.cookie_header(), "__Secure-3PAPISID") {
            format!("sapisid3:{sapisid}")
        } else {
            format!("cookie:{}", session.cookie_header())
        };
        let material = format!(
            "{}-home-cache-v{CACHE_VERSION}\0{identity}\0{}\0{}",
            ytm_core::identity::APP_ID,
            session.auth_user(),
            session.page_id().unwrap_or("")
        );
        let digest = ring::digest::digest(&ring::digest::SHA256, material.as_bytes());
        hex_lower(digest.as_ref())
    }

    /// Saves `home` for `session`'s account atomically.
    pub fn save_for_session(&self, session: &Session, home: &HomePage) -> Result<(), CacheError> {
        let envelope = Envelope {
            version: CACHE_VERSION,
            account_key: Self::account_key(session),
            saved_at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis() as u64)
                .unwrap_or(0),
            home: home.clone(),
        };
        let bytes =
            serde_json::to_vec(&envelope).map_err(|error| CacheError::Encode(error.to_string()))?;
        if bytes.len() > MAX_CACHE_BYTES {
            return Err(CacheError::TooLarge(bytes.len()));
        }
        self.write(&bytes)
    }

    fn write(&self, bytes: &[u8]) -> Result<(), CacheError> {
        if bytes.len() > MAX_CACHE_BYTES {
            return Err(CacheError::TooLarge(bytes.len()));
        }
        let parent = self.path.parent().filter(|parent| !parent.as_os_str().is_empty());
        if let Some(parent) = parent {
            fs::create_dir_all(parent).map_err(|error| CacheError::Io(error.to_string()))?;
        }
        let _files = files();
        let temp = self.temp_path();
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)?;
            #[cfg(unix)]
            if let Some(parent) = parent
                && let Ok(dir) = fs::File::open(parent)
            {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp);
            return Err(CacheError::Io(error.to_string()));
        }
        Ok(())
    }

    /// Loads the snapshot for `session`, or `None` when missing, corrupt, over
    /// the cap, from another version, or tied to a different account.
    pub fn load_for_session(&self, session: &Session) -> Option<HomePage> {
        self.load_for_key(&Self::account_key(session))
    }

    /// Loads the snapshot for an explicit account key.
    pub fn load_for_key(&self, account_key: &str) -> Option<HomePage> {
        let bytes = self.read()?;
        let envelope: Envelope = serde_json::from_slice(&bytes).ok()?;
        if envelope.version != CACHE_VERSION || envelope.account_key != account_key {
            return None;
        }
        Some(envelope.home)
    }

    fn read(&self) -> Option<Vec<u8>> {
        let metadata = fs::metadata(&self.path).ok()?;
        if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES as u64 {
            return None;
        }
        let bytes = fs::read(&self.path).ok()?;
        (bytes.len() <= MAX_CACHE_BYTES).then_some(bytes)
    }

    /// Removes the snapshot and any leftover temporary file.
    pub fn clear(&self) -> std::io::Result<()> {
        let _files = files();
        self.remove_files()
    }

    /// Like [`Self::clear`], but keeps a snapshot that is `account_key`'s.
    pub fn clear_unless_for_key(&self, account_key: &str) -> std::io::Result<()> {
        let _files = files();
        if self.load_for_key(account_key).is_some() {
            return Ok(());
        }
        self.remove_files()
    }

    fn remove_files(&self) -> std::io::Result<()> {
        for path in [self.path.clone(), self.temp_path()] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// The folder the snapshots live in.
    pub fn dir(&self) -> Option<&Path> {
        self.path.parent()
    }

    fn temp_path(&self) -> PathBuf {
        let mut temp = self.path.clone();
        let name = temp
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "home-cache".to_owned());
        temp.set_file_name(format!("{name}.vyro-tmp"));
        temp
    }
}

/// Snapshots of further pages beside the home one, with the same rules: written
/// atomically, capped, versioned, tied to the account and removed on sign-out.
#[derive(Debug, Clone)]
pub struct PageSnapshots {
    dir: PathBuf,
}

/// Version of the page snapshot files.
pub const PAGES_VERSION: u32 = 1;

/// The fixed pages that are kept on disk, besides Home.
pub const SNAPSHOT_NAMES: [&str; 3] = ["explore", "library", "history"];

/// A safe, stable snapshot name for a detail page (`album`, `playlist`) with
/// user-controlled id `id`: the id is hashed, never written into the file name.
pub fn route_snapshot_name(kind: &str, id: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
    format!("{kind}-{}", hex_lower(&digest.as_ref()[..16]))
}

#[derive(Debug, Serialize, Deserialize)]
struct PageEnvelope<T> {
    version: u32,
    account_key: String,
    saved_at_ms: u64,
    page: T,
}

#[derive(Debug, Deserialize)]
struct Owner {
    account_key: String,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl PageSnapshots {
    /// Snapshots in `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn file(&self, name: &str) -> HomeCache {
        HomeCache::new(self.dir.join(format!("page-{name}.json")))
    }

    /// Saves one page for the account `account_key`.
    pub fn save<T: Serialize>(
        &self,
        name: &str,
        account_key: &str,
        page: &T,
    ) -> Result<(), CacheError> {
        let envelope = PageEnvelope {
            version: PAGES_VERSION,
            account_key: account_key.to_owned(),
            saved_at_ms: now_ms(),
            page,
        };
        let bytes =
            serde_json::to_vec(&envelope).map_err(|error| CacheError::Encode(error.to_string()))?;
        self.file(name).write(&bytes)
    }

    /// The saved page and how old it is in milliseconds; `None` when missing,
    /// corrupt, over the cap, another version or another account's.
    pub fn load<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
        account_key: &str,
    ) -> Option<(T, u64)> {
        let envelope: PageEnvelope<T> = serde_json::from_slice(&self.file(name).read()?).ok()?;
        (envelope.version == PAGES_VERSION && envelope.account_key == account_key)
            .then(|| (envelope.page, now_ms().saturating_sub(envelope.saved_at_ms)))
    }

    /// Removes one named page snapshot, if it exists.
    pub fn remove(&self, name: &str) -> std::io::Result<()> {
        self.file(name).clear()
    }

    /// Removes every page snapshot that is not `keep`'s; all of them for `None`.
    ///
    /// Scans the cache folder for `page-*.json`, so fixed tab snapshots and
    /// hashed album/playlist snapshots are pruned together.
    pub fn prune(&self, keep: Option<&str>) -> std::io::Result<()> {
        let mut result = Ok(());
        let Ok(entries) = fs::read_dir(&self.dir) else { return Ok(()) };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.starts_with("page-") || !name.ends_with(".json") {
                continue;
            }
            let file = HomeCache::new(entry.path());
            let _files = files();
            let owner = file.read().and_then(|bytes| serde_json::from_slice::<Owner>(&bytes).ok());
            if keep.is_none() || owner.map(|o| o.account_key).as_deref() != keep {
                result = result.and(file.remove_files());
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Artwork, ItemKind, MediaItem, Shelf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let index = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("ytm-api-cache-{name}-{}-{index}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn sample_home(title: &str) -> HomePage {
        HomePage {
            shelves: vec![Shelf {
                title: "Shelf".into(),
                subtitle: None,
                items: vec![MediaItem {
                    id: "v1".into(),
                    title: title.into(),
                    subtitle: "Artist".into(),
                    kind: ItemKind::Song,
                    artwork: Some(Artwork::generated(1, 256)),
                    duration_secs: Some(120),
                    video_id: Some("v1".into()),
                    browse_id: None,
                    playlist_id: None,
                    explicit: false,
                    play_count: None,
                }],
                continuation: None,
            }],
            continuation: None,
        }
    }

    #[test]
    fn default_cache_path_uses_the_application_identity() {
        let path = HomeCache::default_path().expect("cache dir from HOME/XDG_CACHE_HOME");
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some(HOME_CACHE_FILE));
        assert!(
            path.components().any(|part| part.as_os_str() == ytm_core::identity::APP_ID),
            "cache path must live under the app identity directory: {}",
            path.display()
        );
        assert_eq!(HomeCache::for_user().map(|cache| cache.path().to_path_buf()), Some(path));
    }

    #[test]
    fn detail_snapshot_names_are_safe_stable_and_pruned_with_the_fixed_ones() {
        let a = route_snapshot_name("playlist", "PL../\u{0}private/list");
        let b = route_snapshot_name("playlist", "PL../\u{0}private/list");
        let c = route_snapshot_name("album", "MPREb_123");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("playlist-"));
        assert!(a.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'));
        let dir = temp_dir("detail-prune");
        let pages = PageSnapshots::new(&dir);
        let page = sample_home("Detail");
        pages.save(&a, "mine", &page).expect("detail saved");
        pages.save("explore", "mine", &page).expect("fixed saved");
        assert!(pages.load::<HomePage>(&a, "mine").is_some());
        pages.prune(Some("mine")).expect("same account kept");
        assert!(pages.load::<HomePage>(&a, "mine").is_some());
        pages.prune(Some("other")).expect("another account pruned");
        assert!(pages.load::<HomePage>(&a, "mine").is_none());
        assert!(!dir.join("page-explore.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The clean-up after sign-in runs in the background, beside the saves of
    /// the account it keeps: it must fail none of them and remove none.
    #[test]
    fn a_clean_up_beside_a_save_keeps_the_current_accounts_snapshots() {
        let dir = temp_dir("clean-up");
        let home = HomeCache::new(dir.join("home-cache.json"));
        let pages = PageSnapshots::new(&dir);
        let session = Session::from_cookie_header("SAPISID=current");
        let key = HomeCache::account_key(&session);
        let page = sample_home("Kept");
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    home.clear_unless_for_key(&key).expect("home clean-up");
                    pages.prune(Some(&key)).expect("page clean-up");
                }
            });
            let lost = (0..100).find_map(|round| {
                // Nothing on disk yet, as at a first sign-in.
                let _ = home.clear();
                let _ = pages.remove("explore");
                let saved = home.save_for_session(&session, &page).is_ok()
                    && pages.save("explore", &key, &page).is_ok();
                let kept = home.load_for_session(&session).is_some()
                    && pages.load::<HomePage>("explore", &key).is_some();
                (!saved || !kept).then_some((round, saved, kept))
            });
            done.store(true, Ordering::Relaxed);
            assert_eq!(lost, None, "(round, saved, kept)");
        });
        home.clear_unless_for_key("another").expect("cleared");
        pages.prune(Some("another")).expect("pruned");
        assert!(!home.path().exists() && !dir.join("page-explore.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_for_the_same_account_and_rejects_another() {
        let dir = temp_dir("roundtrip");
        let cache = HomeCache::new(dir.join("home.json"));
        let a = Session::from_cookie_header("SAPISID=account-a");
        let b = Session::from_cookie_header("SAPISID=account-b");
        let home = sample_home("Hello");
        cache.save_for_session(&a, &home).expect("save");
        assert_eq!(cache.load_for_session(&a), Some(home.clone()));
        assert_eq!(cache.load_for_session(&b), None);
        assert_ne!(HomeCache::account_key(&a), HomeCache::account_key(&b));
        assert!(!HomeCache::account_key(&a).contains("account-a"));
        assert!(!cache.path().with_extension("vyro-tmp").exists());
        assert!(!dir.join("home.json.vyro-tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_old_version_and_oversized_files_are_ignored() {
        let dir = temp_dir("corrupt");
        let cache = HomeCache::new(dir.join("home.json"));
        let session = Session::from_cookie_header("SAPISID=account-a");

        fs::write(cache.path(), b"{not json").unwrap();
        assert_eq!(cache.load_for_session(&session), None);

        fs::write(
            cache.path(),
            serde_json::to_vec(&Envelope {
                version: CACHE_VERSION + 1,
                account_key: HomeCache::account_key(&session),
                saved_at_ms: 0,
                home: sample_home("Old"),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(cache.load_for_session(&session), None);

        let oversized = vec![b' '; MAX_CACHE_BYTES + 1];
        fs::write(cache.path(), oversized).unwrap();
        assert_eq!(cache.load_for_session(&session), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn accounts_with_the_same_display_name_do_not_share_a_cache_entry() {
        use crate::model::AccountProfile;
        let dir = temp_dir("same-name");
        let cache = HomeCache::new(dir.join("home.json"));
        let profile = |name: &str| AccountProfile {
            name: name.to_owned(),
            handle: None,
            channel_id: None,
            datasync_id: None,
            avatar: None,
            is_premium: false,
            membership_unknown: false,
        };
        let a = Session::from_cookie_header("SAPISID=account-a").with_account(profile("Music"));
        let b = Session::from_cookie_header("SAPISID=account-b").with_account(profile("Music"));
        assert_ne!(HomeCache::account_key(&a), HomeCache::account_key(&b));
        cache.save_for_session(&a, &sample_home("A home")).unwrap();
        assert_eq!(cache.load_for_session(&b), None);
        assert_eq!(cache.load_for_session(&a), Some(sample_home("A home")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_cache_entries_without_play_counts_load_and_counts_survive_a_round_trip() {
        let dir = temp_dir("play-counts");
        let cache = HomeCache::new(dir.join("home.json"));
        let session = Session::from_cookie_header("SAPISID=account-a");
        let old_entry = serde_json::json!({
            "version": CACHE_VERSION,
            "account_key": HomeCache::account_key(&session),
            "saved_at_ms": 0,
            "home": {
                "shelves": [{
                    "title": "Shelf",
                    "subtitle": null,
                    "items": [{
                        "id": "v1",
                        "title": "Old Saved Page",
                        "subtitle": "Artist",
                        "kind": "song",
                        "artwork": null,
                        "duration_secs": 120,
                        "video_id": "v1",
                        "browse_id": null,
                        "playlist_id": null,
                        "explicit": false
                    }],
                    "continuation": null
                }],
                "continuation": null
            }
        });
        fs::write(cache.path(), serde_json::to_vec(&old_entry).unwrap()).unwrap();
        let loaded = cache.load_for_session(&session).expect("old saved page loads");
        assert_eq!(loaded.shelves[0].items[0].title, "Old Saved Page");
        assert!(loaded.shelves[0].items[0].play_count.is_none());

        let mut home = sample_home("Counted");
        home.shelves[0].items[0].play_count =
            Some(crate::model::PlayCount::new("26M plays", Some(26_000_000)));
        cache.save_for_session(&session, &home).expect("save with count");
        let loaded = cache.load_for_session(&session).expect("new saved page loads");
        let count = loaded.shelves[0].items[0].play_count.as_ref().expect("count survives");
        assert_eq!(count.text, "26M plays");
        assert_eq!(count.value, Some(26_000_000));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_rejects_a_snapshot_over_the_cap_and_clear_removes_everything() {
        let dir = temp_dir("cap");
        let cache = HomeCache::new(dir.join("home.json"));
        let session = Session::from_cookie_header("SAPISID=account-a");
        let mut home = sample_home("Big");
        let big = "x".repeat(MAX_CACHE_BYTES);
        home.shelves[0].items[0].title = big;
        let error = cache.save_for_session(&session, &home).unwrap_err();
        assert!(matches!(error, CacheError::TooLarge(_)));
        assert!(!cache.path().exists());

        cache.save_for_session(&session, &sample_home("Ok")).unwrap();
        fs::write(dir.join("home.json.vyro-tmp"), b"leftover").unwrap();
        cache.clear().unwrap();
        assert!(!cache.path().exists());
        assert!(!dir.join("home.json.vyro-tmp").exists());
        assert_eq!(cache.load_for_session(&session), None);
        cache.clear().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
