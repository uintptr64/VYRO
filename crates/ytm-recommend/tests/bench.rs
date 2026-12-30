mod common;

use common::{song_album, temp_dir};
use std::collections::HashSet;
use std::fs;
use std::time::Instant;
use ytm_recommend::{Engine, Feedback, SongRef, Source};

#[test]
fn recommend_30_is_under_10ms_in_release_with_5000_candidates() {
    if cfg!(debug_assertions) {
        return;
    }
    let dir = temp_dir("bench");
    let now = 1_700_000_000;
    let mut engine = Engine::open(&dir, now);
    let songs: Vec<SongRef> = (0..5_000)
        .map(|i| {
            song_album(
                &format!("b{i}"),
                &format!("Bench Song {i}"),
                &format!("Artist {}", i % 100),
                &format!("Album {}", i % 500),
                2000 + (i % 25) as u32,
            )
        })
        .collect();

    let home: Vec<(SongRef, Source)> =
        songs.iter().map(|s| (s.clone(), Source::Home { shelf: "h".into() })).collect();
    engine.observe_candidates(home, now);

    let mut radio: Vec<(SongRef, Source)> = Vec::new();
    for list in 0..20usize {
        let seed = format!("seed{list}");
        for offset in 0..20usize {
            let idx = (list * 20 + offset) % songs.len();
            radio.push((songs[idx].clone(), Source::Radio { seed: seed.clone() }));
        }
    }
    engine.observe_candidates(radio, now);

    let chart: Vec<(SongRef, Source)> = songs
        .iter()
        .take(200)
        .enumerate()
        .map(|(rank, s)| (s.clone(), Source::Chart { list: "top".into(), rank: rank as u32 + 1 }))
        .collect();
    engine.observe_candidates(chart, now);

    for i in 0..100usize {
        let fb = if i % 3 == 0 {
            Feedback::Approve
        } else if i % 3 == 1 {
            Feedback::Dislike
        } else {
            Feedback::Play { listened: 0.7 }
        };
        engine.feedback(&songs[i * 7 % songs.len()], fb, now + i as u64 * 10);
    }

    let empty = HashSet::new();
    let warmup = engine.recommend(30, &empty, now + 2_000);
    assert_eq!(warmup.len(), 30);

    let runs = 10u32;
    let mut best = f64::INFINITY;
    let mut total = 0.0;
    for run in 0..runs {
        let start = Instant::now();
        let recs = engine.recommend(30, &empty, now + 3_000 + run as u64);
        let ms = start.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(recs.len(), 30);
        total += ms;
        best = best.min(ms);
    }
    let avg = total / runs as f64;
    println!("recommend(30) with 5000 candidates: best {best:.2} ms, avg {avg:.2} ms");
    assert!(best < 10.0, "recommend(30) took {best:.2} ms");
    let _ = fs::remove_dir_all(&dir);
}
