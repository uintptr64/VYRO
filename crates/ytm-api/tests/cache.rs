//! Home snapshot cache: typical-page load timing and sign-out clearing.
//!
//! The timing test measures the full disk read + JSON parse of a realistic
//! home page (6 shelves × 20 items). It prints the measurement so the hand-run
//! report can quote it; the assertion uses the median so a noisy shared build
//! box cannot fail on one slow page-cache miss.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use ytm_api::cache::{HomeCache, MAX_CACHE_BYTES};
use ytm_api::{Artwork, HomePage, ItemKind, MediaItem, PageToken, Session, Shelf};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

fn temp_dir() -> PathBuf {
    let index = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("ytm-api-cache-it-{}-{index}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn typical_home() -> HomePage {
    let shelves = (0..6)
        .map(|shelf_index| Shelf {
            title: format!("Shelf {shelf_index}"),
            subtitle: Some("Curated for you".to_owned()),
            items: (0..20)
                .map(|item_index| {
                    let video_id = format!("video-{shelf_index:02}-{item_index:02}");
                    MediaItem {
                        id: video_id.clone(),
                        title: format!("Track {shelf_index}-{item_index}"),
                        subtitle: format!("Artist {} • Album {}", item_index % 7, item_index % 5),
                        kind: ItemKind::Song,
                        artwork: Some(Artwork::url(
                            format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
                            240,
                            240,
                        )),
                        duration_secs: Some(180 + item_index as u32),
                        video_id: Some(video_id),
                        browse_id: None,
                        playlist_id: None,
                        explicit: item_index % 9 == 0,
                        play_count: None,
                    }
                })
                .collect(),
            continuation: None,
        })
        .collect();
    HomePage { shelves, continuation: Some(PageToken::new("next-home-page")) }
}

#[test]
fn typical_home_page_loads_from_disk_in_under_5ms() {
    let dir = temp_dir();
    let cache = HomeCache::new(dir.join("home-cache.json"));
    let session = Session::from_cookie_header("SAPISID=cache-test-account");
    let home = typical_home();
    cache.save_for_session(&session, &home).expect("save");
    let size = std::fs::metadata(cache.path()).expect("metadata").len() as usize;
    assert!(size < MAX_CACHE_BYTES);

    // Warm the page cache once, then measure repeated full reads+parses.
    assert_eq!(cache.load_for_session(&session), Some(home.clone()));
    let mut samples = Vec::new();
    for _ in 0..30 {
        let started = Instant::now();
        let loaded = cache.load_for_session(&session).expect("loaded");
        samples.push(started.elapsed());
        assert_eq!(loaded.shelves.len(), 6);
        assert_eq!(loaded.shelves[0].items.len(), 20);
    }
    samples.sort();
    let median = samples[samples.len() / 2];
    let max = *samples.last().unwrap();
    println!(
        "home cache: snapshot={} bytes, load median={:.2} ms, max={:.2} ms",
        size,
        median.as_secs_f64() * 1000.0,
        max.as_secs_f64() * 1000.0
    );
    assert!(
        median < std::time::Duration::from_millis(5),
        "median cache load {:?} exceeded 5 ms (snapshot {size} bytes)",
        median
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sign_out_clears_the_cache_and_another_account_cannot_read_it() {
    let dir = temp_dir();
    let cache = HomeCache::new(dir.join("home-cache.json"));
    let account_a = Session::from_cookie_header("SAPISID=account-a");
    let account_b = Session::from_cookie_header("SAPISID=account-b");
    let home = typical_home();
    cache.save_for_session(&account_a, &home).expect("save");
    assert_eq!(cache.load_for_session(&account_b), None);
    assert_eq!(cache.load_for_session(&account_a), Some(home));
    cache.clear().expect("clear");
    assert_eq!(cache.load_for_session(&account_a), None);
    let _ = std::fs::remove_dir_all(&dir);
}
