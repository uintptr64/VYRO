#![allow(clippy::missing_safety_doc)]

mod common;

use common::{song_album, temp_dir};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashSet;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use ytm_recommend::{Engine, Feedback, SongRef, Source};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            CURRENT.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            CURRENT.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            CURRENT.fetch_add(new_size, Ordering::Relaxed);
            CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn current_bytes() -> usize {
    CURRENT.load(Ordering::Relaxed)
}

#[test]
fn engine_memory_stays_under_10mb_with_5000_candidates_and_events() {
    let dir = temp_dir("memory");
    let now = 1_700_000_000u64;
    let songs: Vec<SongRef> = (0..5_000)
        .map(|i| {
            song_album(
                &format!("m{i:05}"),
                &format!("Song {i}"),
                &format!("Artist {}", i % 100),
                &format!("Album {}", i % 500),
                2000 + (i % 25) as u32,
            )
        })
        .collect();
    let home: Vec<(SongRef, Source)> =
        songs.iter().map(|s| (s.clone(), Source::Home { shelf: "h".into() })).collect();
    let mut radio: Vec<(SongRef, Source)> = Vec::new();
    for list in 0..20usize {
        let seed = format!("seed{list}");
        for offset in 0..20usize {
            let idx = (list * 20 + offset) % songs.len();
            radio.push((songs[idx].clone(), Source::Radio { seed: seed.clone() }));
        }
    }
    let chart: Vec<(SongRef, Source)> = songs
        .iter()
        .take(200)
        .enumerate()
        .map(|(rank, s)| (s.clone(), Source::Chart { list: "top".into(), rank: rank as u32 + 1 }))
        .collect();

    let mut engine = Engine::open(&dir, now);
    let before = current_bytes();

    engine.observe_candidates(home.clone(), now);
    engine.observe_candidates(radio.clone(), now);
    engine.observe_candidates(chart.clone(), now);
    for i in 0..5_000u64 {
        let song = &songs[(i as usize) % songs.len()];
        let feedback = match i % 3 {
            0 => Feedback::Approve,
            1 => Feedback::Dislike,
            _ => Feedback::Play { listened: 0.6 },
        };
        engine.feedback(song, feedback, now + (i + 1) * 60);
    }
    let recs = engine.recommend(30, &HashSet::new(), now + 400_000);
    assert_eq!(recs.len(), 30);
    drop(recs);

    let after = current_bytes();
    let delta = after.saturating_sub(before);
    println!(
        "engine memory with 5000 candidates and 5000 events: {:.2} MB ({} bytes)",
        delta as f64 / (1024.0 * 1024.0),
        delta
    );
    assert!(delta < 10_000_000, "engine used {} bytes (limit 10 MB)", delta);

    // Keep the external input vectors alive until the measurement is done.
    assert_eq!(home.len(), 5_000);
    assert!(!radio.is_empty());
    assert!(!chart.is_empty());
    drop(engine);
    let _ = fs::remove_dir_all(&dir);
}
