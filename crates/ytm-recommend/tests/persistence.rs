mod common;

use common::{song, temp_dir};
use std::collections::HashSet;
use std::fs;
use ytm_recommend::{Engine, Feedback, Reason, SongRef, Source};

fn observe_home(engine: &mut Engine, songs: &[SongRef], now: u64) {
    let items: Vec<(SongRef, Source)> =
        songs.iter().map(|s| (s.clone(), Source::Home { shelf: "s".into() })).collect();
    engine.observe_candidates(items, now);
}

#[test]
fn save_load_roundtrip_and_undo_after_load() {
    let dir = temp_dir("persist-roundtrip");
    let now = 1_700_000_000;
    let mut engine = Engine::open(&dir, now);
    let songs: Vec<SongRef> = (0..24)
        .map(|i| {
            let mut s = song(&format!("p{i}"), &format!("Song {i}"), &format!("Artist {}", i % 8));
            s.album = Some((None, format!("Album {}", i % 5)));
            s
        })
        .collect();
    let items: Vec<(SongRef, Source)> = songs
        .iter()
        .enumerate()
        .map(|(i, s)| (s.clone(), Source::Chart { list: "top".into(), rank: i as u32 + 1 }))
        .collect();
    engine.observe_candidates(items, now);
    engine.feedback(&songs[0], Feedback::Approve, now + 10);
    engine.feedback(&songs[1], Feedback::Dislike, now + 20);
    engine.feedback(&songs[2], Feedback::Play { listened: 0.8 }, now + 30);
    engine.save().expect("save");

    assert!(dir.join("recommend.json").exists());
    assert!(!dir.join("recommend.json.tmp").exists());
    let before_stats = engine.stats();
    let empty = HashSet::new();
    let before_recs = engine.recommend(10, &empty, now + 100);

    let mut loaded = Engine::open(&dir, now + 100);
    assert_eq!(loaded.stats(), before_stats);
    let loaded_recs = loaded.recommend(10, &empty, now + 100);
    assert_eq!(loaded_recs, before_recs);

    // Undo works after save/load and restores the exact recommendation output.
    let baseline_stats = loaded.stats();
    let baseline_recs = loaded.recommend(10, &empty, now + 200);
    let target = baseline_recs[0].song.clone();
    loaded.feedback(&target, Feedback::Approve, now + 210);
    loaded.save().expect("save after approve");
    let mut reloaded = Engine::open(&dir, now + 220);
    let undone = reloaded.undo().expect("undo available");
    assert_eq!(undone.0.video_id, target.video_id);
    assert_eq!(undone.1, Feedback::Approve);
    assert_eq!(reloaded.stats(), baseline_stats);
    assert_eq!(reloaded.recommend(10, &empty, now + 200), baseline_recs);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_file_is_kept_as_bad_and_engine_starts_empty() {
    let dir = temp_dir("persist-corrupt");
    let now = 1_700_000_000;
    let garbage = b"{ this is not json";
    fs::write(dir.join("recommend.json"), garbage.as_slice()).unwrap();
    let mut engine = Engine::open(&dir, now);
    assert_eq!(engine.stats().events_seen, 0);
    assert_eq!(engine.stats().candidates, 0);
    assert!(!dir.join("recommend.json").exists());
    assert_eq!(fs::read(dir.join("recommend.json.bad")).unwrap(), garbage.to_vec());
    let s = song("s", "S", "Artist");
    observe_home(&mut engine, &[s], now);
    engine.save().expect("save after recovery");
    assert!(dir.join("recommend.json").exists());
    assert!(dir.join("recommend.json.bad").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unsupported_version_is_quarantined() {
    let dir = temp_dir("persist-version");
    let now = 1_700_000_000;
    let raw = br#"{"version":99,"snapshot":{}}"#;
    fs::write(dir.join("recommend.json"), raw.as_slice()).unwrap();
    let engine = Engine::open(&dir, now);
    assert_eq!(engine.stats().events_seen, 0);
    assert!(dir.join("recommend.json.bad").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn version_one_file_is_upgraded_on_load_and_saved_as_version_two() {
    let dir = temp_dir("persist-upgrade");
    let now = 1_700_000_000;
    let legacy = br#"{
        "version": 1,
        "state": {
            "artist_scores": {"ArtistX": 3.0},
            "album_scores": {"AlbumX": 1.5},
            "events_seen": 7
        }
    }"#;
    fs::write(dir.join("recommend.json"), legacy.as_slice()).unwrap();
    let mut engine = Engine::open(&dir, now);
    let stats = engine.stats();
    assert_eq!(stats.events_seen, 7);
    assert!(stats.affinities >= 2);

    let mut a1 = song("a1", "A1", "ArtistX");
    a1.album = Some((None, "AlbumX".to_string()));
    let b1 = song("b1", "B1", "Other");
    observe_home(&mut engine, &[a1, b1], now);
    let recs = engine.recommend(2, &HashSet::new(), now + 1);
    assert_eq!(recs[0].song.video_id, "a1");
    assert!(recs[0].reason.text().starts_with("Because you like"));
    assert_eq!(recs[0].reason, Reason::BecauseYouLike("ArtistX".into()));

    engine.save().expect("save upgraded");
    let value: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("recommend.json")).unwrap()).unwrap();
    assert_eq!(value["version"].as_u64(), Some(2));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bounds_hold_after_100_000_events_and_file_stays_under_5mb() {
    let dir = temp_dir("persist-bounds");
    let now = 1_700_000_000;
    let day = 86_400u64;
    let mut engine = Engine::open(&dir, now);

    let songs: Vec<SongRef> = (0..6_000)
        .map(|i| {
            let mut s = song(&format!("s{i:05}"), "Song", &format!("Artist {}", i % 50));
            s.album = Some((None, format!("Album {}", i % 100)));
            s
        })
        .collect();

    // Five daily chart snapshots (200 entries each) and all candidates on home shelves.
    for day_idx in 0..5u64 {
        let t = now.saturating_sub((4 - day_idx) * day);
        let chart: Vec<(SongRef, Source)> = songs
            .iter()
            .take(200)
            .enumerate()
            .map(|(rank, s)| {
                (s.clone(), Source::Chart { list: "top".into(), rank: rank as u32 + 1 })
            })
            .collect();
        engine.observe_candidates(chart, t);
    }
    let home: Vec<(SongRef, Source)> =
        songs.iter().map(|s| (s.clone(), Source::Home { shelf: "s".into() })).collect();
    engine.observe_candidates(home, now);

    // Radio lists to push the co-occurrence store against its edge bound.
    let mut radio: Vec<(SongRef, Source)> = Vec::new();
    for list in 0..18usize {
        let seed = format!("seed{list}");
        for offset in 0..20usize {
            let idx = 5_000 + list * 20 + offset;
            radio.push((songs[idx].clone(), Source::Radio { seed: seed.clone() }));
        }
    }
    engine.observe_candidates(radio, now);

    let variants = [
        Feedback::Approve,
        Feedback::Dislike,
        Feedback::Play { listened: 0.7 },
        Feedback::Disregard,
        Feedback::Like,
        Feedback::Skip { at: 0.15 },
        Feedback::Queue,
        Feedback::AddToPlaylist,
        Feedback::Play { listened: 0.0 },
        Feedback::Unlike,
        Feedback::PreviewFull,
        Feedback::Dislike,
    ];
    for i in 0..100_000u64 {
        let song = &songs[5_000 + (i as usize % 50)];
        let fb = variants[(i as usize) % variants.len()].clone();
        engine.feedback(song, fb, now + (i + 1) * 3_600);
    }

    let stats = engine.stats();
    assert_eq!(stats.events_seen, 100_000);
    assert!(stats.candidates <= 5_000);
    assert!(stats.events_logged <= 512);
    assert!(stats.chart_days <= 30);
    assert!(stats.chart_entries <= 30 * 200);
    assert!(stats.cooccur_edges <= 6_000);
    assert!(stats.disregarded <= 5_000);
    assert!(stats.affinities <= 1_200 + 800 + 400 + 400 + 2_500);
    assert!(stats.positive_seeds <= 120);

    engine.save().expect("save bounded state");
    let file_len = fs::metadata(dir.join("recommend.json")).unwrap().len();
    assert!(file_len <= 5_000_000, "recommend.json is {file_len} bytes");

    let last_time = now + 100_000 * 3_600;
    let mut loaded = Engine::open(&dir, last_time);
    let loaded_stats = loaded.stats();
    assert_eq!(loaded_stats.events_seen, 100_000);
    assert!(loaded_stats.candidates <= 5_000);
    assert!(loaded_stats.events_logged <= 512);
    let recs = loaded.recommend(30, &HashSet::new(), last_time + 10);
    assert!(recs.len() <= 30);
    for rec in &recs {
        assert!(rec.score.is_finite());
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reset_is_cleared_after_save_and_load() {
    let dir = temp_dir("persist-reset");
    let now = 1_700_000_000;
    let mut engine = Engine::open(&dir, now);
    let s = song("r", "R", "Artist R");
    observe_home(&mut engine, std::slice::from_ref(&s), now);
    engine.feedback(&s, Feedback::Approve, now + 10);
    engine.save().expect("save");
    engine.reset();
    engine.save().expect("save reset");
    let mut loaded = Engine::open(&dir, now + 100);
    let stats = loaded.stats();
    assert_eq!(stats.events_seen, 0);
    assert_eq!(stats.candidates, 0);
    assert_eq!(stats.events_logged, 0);
    assert!(!stats.can_undo);
    assert!(loaded.recommend(5, &HashSet::new(), now + 200).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reobserved_candidates_respect_metadata_budget() {
    let dir = temp_dir("persist-meta-update");
    let now = 1_700_000_000;
    let mut engine = Engine::open(&dir, now);
    let small: Vec<SongRef> = (0..30)
        .map(|i| {
            let mut s = song(&format!("big{i:02}"), "s", &format!("Artist {i}"));
            s.album = Some((None, format!("Album {i}")));
            s
        })
        .collect();
    observe_home(&mut engine, &small, now);
    assert_eq!(engine.stats().candidates, 30);

    // Re-observe the same ids with much larger metadata: the byte budget must
    // evict old candidates instead of growing past the bound.
    let huge_title = "x".repeat(100_000);
    let huge: Vec<SongRef> = small
        .iter()
        .map(|s| {
            let mut s = s.clone();
            s.title = huge_title.clone();
            s
        })
        .collect();
    let items: Vec<(SongRef, Source)> =
        huge.iter().map(|s| (s.clone(), Source::Home { shelf: "s".into() })).collect();
    engine.observe_candidates(items, now + 1);
    let stats = engine.stats();
    assert!(stats.candidates <= 18, "candidates {} exceed metadata budget", stats.candidates);
    assert!(stats.candidates >= 1);

    engine.save().expect("save bounded state");
    let file_len = fs::metadata(dir.join("recommend.json")).unwrap().len();
    assert!(file_len <= 5_000_000, "recommend.json is {file_len} bytes");
    let mut loaded = Engine::open(&dir, now + 2);
    assert!(loaded.stats().candidates <= 18);
    let recs = loaded.recommend(10, &HashSet::new(), now + 3);
    assert!(recs.len() <= 10);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn oversized_file_is_quarantined_on_load() {
    let dir = temp_dir("persist-oversized-load");
    let now = 1_700_000_000;
    let big = vec![b'x'; 5_000_001];
    fs::write(dir.join("recommend.json"), &big).unwrap();
    let mut engine = Engine::open(&dir, now);
    assert_eq!(engine.stats().events_seen, 0);
    assert_eq!(engine.stats().candidates, 0);
    assert!(!dir.join("recommend.json").exists());
    let bad = dir.join("recommend.json.bad");
    assert_eq!(fs::metadata(&bad).unwrap().len(), 5_000_001);
    assert!(engine.recommend(5, &HashSet::new(), now).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn unreadable_file_is_quarantined_on_load() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("persist-unreadable");
    let now = 1_700_000_000;
    let path = dir.join("recommend.json");
    fs::write(&path, b"not json").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let engine = Engine::open(&dir, now);
    assert_eq!(engine.stats().events_seen, 0);
    assert!(!path.exists());
    let bad = dir.join("recommend.json.bad");
    assert!(bad.exists());
    let _ = fs::set_permissions(&bad, fs::Permissions::from_mode(0o644));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn save_refuses_oversized_state_and_keeps_undo_exact() {
    let dir = temp_dir("persist-oversized-save");
    let now = 1_700_000_000;
    let mut engine = Engine::open(&dir, now);
    let ok = song("ok", "OK", "Artist OK");
    observe_home(&mut engine, std::slice::from_ref(&ok), now);
    engine.feedback(&ok, Feedback::Approve, now + 10);
    engine.save().expect("small save");
    let small_file = fs::read(dir.join("recommend.json")).unwrap();
    let empty = HashSet::new();
    let before_stats = engine.stats();
    let before_recs = engine.recommend(5, &empty, now + 20);

    let mut huge = song("huge", "", "Huge Artist");
    huge.title = "x".repeat(5_100_000);
    engine.feedback(&huge, Feedback::Approve, now + 30);
    let err = engine.save().expect_err("oversized state must not be written");
    assert!(err.to_string().contains("5 MB"), "unexpected error: {err}");
    assert_eq!(fs::read(dir.join("recommend.json")).unwrap(), small_file);
    assert!(!dir.join("recommend.json.tmp").exists());

    let undone = engine.undo().expect("undo huge decision");
    assert_eq!(undone.0.video_id, "huge");
    assert_eq!(undone.1, Feedback::Approve);
    assert_eq!(engine.stats(), before_stats);
    assert_eq!(engine.recommend(5, &empty, now + 20), before_recs);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn save_compacts_oversized_log_under_limit() {
    let dir = temp_dir("persist-log-compact-save");
    let now = 1_700_000_000;
    let mut engine = Engine::open(&dir, now);
    let title = "y".repeat(100_000);
    for i in 0..60u64 {
        let mut s = song(&format!("l{i}"), "", "Artist");
        s.title = title.clone();
        engine.feedback(&s, Feedback::Dislike, now + i);
    }
    assert_eq!(engine.stats().events_logged, 60);
    engine.save().expect("log compaction brings the file under the limit");
    let file_len = fs::metadata(dir.join("recommend.json")).unwrap().len();
    assert!(file_len <= 5_000_000, "recommend.json is {file_len} bytes");
    let mut loaded = Engine::open(&dir, now + 100);
    let stats = loaded.stats();
    assert_eq!(stats.events_seen, 60);
    assert_eq!(stats.events_logged, 0);
    assert_eq!(stats.model_updates, 60);
    assert!(!stats.can_undo);
    let recs = loaded.recommend(5, &HashSet::new(), now + 200);
    assert!(recs.len() <= 5);
    let _ = fs::remove_dir_all(&dir);
}
