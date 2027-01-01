mod common;

use common::{song, song_album, temp_dir};
use std::collections::HashSet;
use std::fs;
use ytm_recommend::{Engine, Feedback, Reason, Recommendation, SongRef, Source};

const DAY: u64 = 86_400;

fn observe_home(engine: &mut Engine, songs: &[SongRef], now: u64) {
    let items: Vec<(SongRef, Source)> =
        songs.iter().map(|s| (s.clone(), Source::Home { shelf: "s".into() })).collect();
    engine.observe_candidates(items, now);
}

fn chart_item(song: &SongRef, rank: u32) -> (SongRef, Source) {
    (song.clone(), Source::Chart { list: "top".into(), rank })
}

fn score_of(recs: &[Recommendation], id: &str) -> f32 {
    recs.iter().find(|r| r.song.video_id == id).map_or(f32::NEG_INFINITY, |r| r.score)
}

#[test]
fn open_missing_starts_empty() {
    let dir = temp_dir("missing");
    let mut engine = Engine::open(&dir, 1_000);
    let stats = engine.stats();
    assert_eq!(stats.candidates, 0);
    assert_eq!(stats.events_seen, 0);
    assert_eq!(stats.events_logged, 0);
    assert!(!stats.can_undo);
    assert!(engine.seeds(3).is_empty());
    let recs = engine.recommend(5, &HashSet::new(), 1_000);
    assert!(recs.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cold_start_uses_trend_and_diversity() {
    let dir = temp_dir("cold");
    let now = 1_700_000_000;
    let mut engine = Engine::open(&dir, now);
    let mut items = Vec::new();
    for i in 0..13u32 {
        let s = song(&format!("c{i}"), &format!("Chart {i}"), &format!("Artist {i}"));
        items.push(chart_item(&s, i + 1));
    }
    let nr = song("nr", "Fresh", "New Artist");
    items.push((nr, Source::NewRelease));
    engine.observe_candidates(items, now);

    let recs = engine.recommend(10, &HashSet::new(), now + 10);
    assert_eq!(recs.len(), 10);
    assert_eq!(recs[0].song.video_id, "c0");
    assert_eq!(recs[0].reason, Reason::RisingInCharts);
    assert_eq!(recs[0].reason.text(), "Rising in charts");
    let explore = recs.iter().filter(|r| r.reason == Reason::Exploration).count();
    assert_eq!(explore, 2);
    let mut ids = HashSet::new();
    for rec in &recs {
        assert!(ids.insert(rec.song.video_id.clone()));
        assert!(rec.score.is_finite());
        assert!(!rec.reason.text().is_empty());
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cold_start_without_trend_falls_back_to_popular() {
    let dir = temp_dir("cold-popular");
    let now = 1_700_000_000;
    let mut engine = Engine::open(&dir, now);
    let songs: Vec<SongRef> =
        (0..5).map(|i| song(&format!("h{i}"), "Home", &format!("Artist {i}"))).collect();
    observe_home(&mut engine, &songs, now);
    let recs = engine.recommend(1, &HashSet::new(), now + 1);
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].reason, Reason::Popular);

    let _ = fs::remove_dir_all(&dir);

    let dir = temp_dir("cold-newrelease");
    let mut engine = Engine::open(&dir, now);
    let nr = song("fresh", "Fresh", "New Artist");
    engine.observe_candidates(vec![(nr, Source::NewRelease)], now);
    let recs = engine.recommend(1, &HashSet::new(), now + 1);
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].reason, Reason::NewRelease);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn trend_rules_rank_change_days_new_entry_and_recency() {
    let now = 1_700_000_000;
    let empty = HashSet::new();

    // Rank: better rank scores higher.
    let dir = temp_dir("trend-rank");
    let mut engine = Engine::open(&dir, now);
    let a = song("a", "A", "Artist A");
    let b = song("b", "B", "Artist B");
    engine.observe_candidates(vec![chart_item(&a, 1), chart_item(&b, 100)], now);
    let recs = engine.recommend(2, &empty, now + 1);
    assert_eq!(recs[0].song.video_id, "a");
    assert!(recs[0].score > recs[1].score);
    let _ = fs::remove_dir_all(&dir);

    // Rank change: improving from 30 to 10 beats staying at 10.
    let dir = temp_dir("trend-change");
    let mut engine = Engine::open(&dir, now);
    let a = song("a", "A", "Artist A");
    let b = song("b", "B", "Artist B");
    engine.observe_candidates(vec![chart_item(&a, 30), chart_item(&b, 10)], now - DAY);
    engine.observe_candidates(vec![chart_item(&a, 10), chart_item(&b, 10)], now);
    let recs = engine.recommend(2, &empty, now + 1);
    assert!(score_of(&recs, "a") > score_of(&recs, "b"));
    let _ = fs::remove_dir_all(&dir);

    // Days on chart: 5 days beats 2 days at the same rank and no new-entry flag.
    let dir = temp_dir("trend-days");
    let mut engine = Engine::open(&dir, now);
    let a = song("a", "A", "Artist A");
    let b = song("b", "B", "Artist B");
    for k in 1..=5u64 {
        let t = now - (5 - k) * DAY;
        let mut items = vec![chart_item(&a, 20)];
        if k >= 4 {
            items.push(chart_item(&b, 20));
        }
        engine.observe_candidates(items, t);
    }
    let recs = engine.recommend(2, &empty, now + 1);
    assert!(score_of(&recs, "a") > score_of(&recs, "b"));
    let _ = fs::remove_dir_all(&dir);

    // New entry: first appearance today beats staying on the chart at the same rank.
    let dir = temp_dir("trend-new");
    let mut engine = Engine::open(&dir, now);
    let a = song("a", "A", "Artist A");
    let b = song("b", "B", "Artist B");
    engine.observe_candidates(vec![chart_item(&a, 10)], now - DAY);
    engine.observe_candidates(vec![chart_item(&a, 10), chart_item(&b, 10)], now);
    let recs = engine.recommend(2, &empty, now + 1);
    assert!(score_of(&recs, "b") > score_of(&recs, "a"));
    let _ = fs::remove_dir_all(&dir);

    // Release recency: a fresh new release beats a 20-day-old new release.
    let dir = temp_dir("trend-release");
    let mut engine = Engine::open(&dir, now);
    let old = song("old", "Old", "Artist O");
    let fresh = song("fresh", "Fresh", "Artist F");
    engine.observe_candidates(vec![(old, Source::NewRelease)], now - 20 * DAY);
    engine.observe_candidates(vec![(fresh, Source::NewRelease)], now);
    let recs = engine.recommend(2, &empty, now + 1);
    assert!(score_of(&recs, "fresh") > score_of(&recs, "old"));
    let _ = fs::remove_dir_all(&dir);

    // Chart snapshots are capped at 30 days.
    let dir = temp_dir("trend-30");
    let mut engine = Engine::open(&dir, now);
    let s = song("s", "S", "Artist S");
    for k in 0..35u64 {
        let t = now - (34 - k) * DAY;
        engine.observe_candidates(vec![chart_item(&s, 5)], t);
    }
    let stats = engine.stats();
    assert_eq!(stats.chart_days, 30);
    assert!(stats.chart_entries <= 30 * 200);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn taste_artist_album_source_and_cooccurrence() {
    let now = 1_700_000_000;

    // Artist and album affinity.
    let dir = temp_dir("taste-artist");
    let mut engine = Engine::open(&dir, now);
    let a1 = song_album("a1", "A1", "ArtistX", "AlbumX", 2020);
    let a2 = song_album("a2", "A2", "ArtistX", "AlbumX", 2020);
    let b1 = song_album("b1", "B1", "ArtistY", "AlbumY", 2005);
    let b2 = song_album("b2", "B2", "ArtistZ", "AlbumZ", 1998);
    observe_home(&mut engine, &[a1.clone(), a2.clone(), b1, b2], now);
    engine.feedback(&a1, Feedback::Approve, now + 10);
    let exclude = HashSet::from(["a1".to_string()]);
    let recs = engine.recommend(4, &exclude, now + 20);
    assert_eq!(recs[0].song.video_id, "a2");
    assert!(recs[0].reason.text().starts_with("Because you like"));
    assert!(recs[0].score > score_of(&recs, "b1"));
    // Affinities and the model decay with a ~30 day half-life.
    let later = engine.recommend(4, &exclude, now + 20 + 30 * DAY);
    assert!(score_of(&later, "a2") < score_of(&recs, "a2"));
    let _ = fs::remove_dir_all(&dir);

    // Co-occurrence from a radio list: a neighbour of an approved seed beats an unrelated song.
    let dir = temp_dir("taste-cooc");
    let mut engine = Engine::open(&dir, now);
    let seed = song("seed", "Seed Song", "Seed Artist");
    let s1 = song("s1", "S1", "Other One");
    let s2 = song("s2", "S2", "Other Two");
    let s3 = song("s3", "S3", "Other Three");
    let u1 = song("u1", "U1", "Unrelated");
    engine.observe_candidates(
        vec![
            (seed.clone(), Source::Radio { seed: "seed".into() }),
            (s1.clone(), Source::Radio { seed: "seed".into() }),
            (s2, Source::Radio { seed: "seed".into() }),
            (s3, Source::Radio { seed: "seed".into() }),
            (u1, Source::Home { shelf: "h".into() }),
        ],
        now,
    );
    engine.feedback(&seed, Feedback::Approve, now + 10);
    let recs = engine.recommend(4, &HashSet::from(["seed".to_string()]), now + 20);
    assert_eq!(recs.len(), 4);
    // s1, s2 and s3 are equal neighbours; any of them may win the tie, but the
    // winner must carry the "similar to" reason and every neighbour must outrank u1.
    assert!(["s1", "s2", "s3"].contains(&recs[0].song.video_id.as_str()));
    assert_eq!(recs[0].reason, Reason::SimilarTo("Seed Song".to_string()));
    for neighbour in ["s1", "s2", "s3"] {
        assert!(
            score_of(&recs, neighbour) > score_of(&recs, "u1"),
            "{neighbour} should outrank u1"
        );
    }
    assert_eq!(recs[3].song.video_id, "u1");
    let _ = fs::remove_dir_all(&dir);

    // Related lists feed the same co-occurrence store as radio lists.
    let dir = temp_dir("taste-related");
    let mut engine = Engine::open(&dir, now);
    let seed = song("rseed", "Related Seed", "Rel Seed Artist");
    let n1 = song("n1", "N1", "Rel One");
    let n2 = song("n2", "N2", "Rel Two");
    let u = song("u", "U", "Unrelated");
    engine.observe_candidates(
        vec![
            (seed.clone(), Source::Related { seed: "rseed".into() }),
            (n1, Source::Related { seed: "rseed".into() }),
            (n2, Source::Related { seed: "rseed".into() }),
            (u, Source::Home { shelf: "h".into() }),
        ],
        now,
    );
    engine.feedback(&seed, Feedback::Approve, now + 10);
    let recs = engine.recommend(3, &HashSet::from(["rseed".to_string()]), now + 20);
    assert_eq!(recs.len(), 3);
    // n1 and n2 are equal neighbours; either may win the tie, but the winner must
    // carry the "similar to" reason and both neighbours must outrank u.
    assert!(["n1", "n2"].contains(&recs[0].song.video_id.as_str()));
    assert_eq!(recs[0].reason, Reason::SimilarTo("Related Seed".to_string()));
    assert!(score_of(&recs, "n1") > score_of(&recs, "u"));
    assert!(score_of(&recs, "n2") > score_of(&recs, "u"));
    assert_eq!(recs[2].song.video_id, "u");
    let _ = fs::remove_dir_all(&dir);

    // Source kind affinity: a radio song from another seed beats a home song.
    let dir = temp_dir("taste-source");
    let mut engine = Engine::open(&dir, now);
    let r1 = song("r1", "R1", "Artist R1");
    let r2 = song("r2", "R2", "Artist R2");
    let h1 = song("h1", "H1", "Artist H1");
    let h2 = song("h2", "H2", "Artist H2");
    engine.observe_candidates(
        vec![
            (r1.clone(), Source::Radio { seed: "seed1".into() }),
            (r2, Source::Radio { seed: "seed2".into() }),
            (h1.clone(), Source::Home { shelf: "h".into() }),
            (h2, Source::Home { shelf: "h".into() }),
        ],
        now,
    );
    engine.feedback(&r1, Feedback::Like, now + 10);
    let recs = engine.recommend(3, &HashSet::from(["r1".to_string()]), now + 20);
    assert!(score_of(&recs, "r2") > score_of(&recs, "h2"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn logistic_learning_and_exploration_share() {
    let now = 1_700_000_000;
    let explore_dir = temp_dir("explore");
    let mut engine = Engine::open(&explore_dir, now);
    let songs: Vec<SongRef> = (0..40)
        .map(|i| song(&format!("e{i}"), &format!("Song {i}"), &format!("Artist {}", i % 20)))
        .collect();
    observe_home(&mut engine, &songs, now);
    let recs10 = engine.recommend(10, &HashSet::new(), now + 1);
    let explore10 = recs10.iter().filter(|r| r.reason == Reason::Exploration).count();
    assert_eq!(explore10, 2);
    let recs30 = engine.recommend(30, &HashSet::new(), now + 2);
    let explore30 = recs30.iter().filter(|r| r.reason == Reason::Exploration).count();
    assert_eq!(explore30, 6);
    assert_eq!(engine.stats().model_updates, 0);

    // Training changes the model and makes the liked artist rank first.
    let dir = temp_dir("logistic");
    let mut engine = Engine::open(&dir, now);
    let liked = song_album("l1", "Liked 1", "Fav Artist", "Fav Album", 2022);
    let liked2 = song_album("l2", "Liked 2", "Fav Artist", "Fav Album", 2022);
    let others: Vec<SongRef> = (0..8)
        .map(|i| {
            song_album(
                &format!("o{i}"),
                "Other",
                &format!("Other {i}"),
                &format!("Other Album {i}"),
                2000,
            )
        })
        .collect();
    let mut all = vec![liked.clone(), liked2.clone()];
    all.extend(others.iter().cloned());
    observe_home(&mut engine, &all, now);
    for s in &others {
        engine.feedback(s, Feedback::Dislike, now + 10);
    }
    engine.feedback(&liked, Feedback::Approve, now + 20);
    let stats = engine.stats();
    assert!(stats.model_updates >= 9);
    assert!(stats.positive_seeds >= 1);
    let recs = engine.recommend(5, &HashSet::from(["l1".to_string()]), now + 30);
    assert_eq!(recs[0].song.video_id, "l2");
    assert!(recs[0].reason.text().starts_with("Because you like"));
    assert_eq!(recs.iter().filter(|r| r.reason == Reason::Exploration).count(), 1);
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&explore_dir);
}

#[test]
fn diversity_caps_and_mmr_spread() {
    let now = 1_700_000_000;
    let empty = HashSet::new();

    // Max 2 per artist in 10.
    let dir = temp_dir("diversity-artist");
    let mut engine = Engine::open(&dir, now);
    let mut songs = Vec::new();
    for i in 0..30 {
        songs.push(song(&format!("same{i}"), "Same", "SameArtist"));
    }
    for i in 0..30 {
        songs.push(song(&format!("other{i}"), "Other", &format!("OtherArtist {i}")));
    }
    observe_home(&mut engine, &songs, now);
    let recs = engine.recommend(10, &empty, now + 1);
    let same = recs.iter().filter(|r| r.song.video_id.starts_with("same")).count();
    assert!(same <= 2, "same artist count {same}");
    let recs30 = engine.recommend(30, &empty, now + 2);
    for (start, _) in recs30.iter().enumerate() {
        let window = &recs30[start..recs30.len().min(start + 10)];
        let mut counts = std::collections::BTreeMap::new();
        for rec in window {
            let artist = if rec.song.video_id.starts_with("same") {
                "SameArtist".to_string()
            } else {
                rec.song.artists[0].1.clone()
            };
            *counts.entry(artist).or_insert(0usize) += 1;
        }
        for (artist, count) in counts {
            assert!(count <= 2, "{artist} appeared {count} times in a 10 window");
        }
    }
    let _ = fs::remove_dir_all(&dir);

    // MMR spreads away from one crowded album when equally scored songs exist.
    let dir = temp_dir("diversity-mmr");
    let mut engine = Engine::open(&dir, now);
    let mut songs = Vec::new();
    for i in 0..10 {
        songs.push(song_album(
            &format!("crowd{i}"),
            "Crowd",
            &format!("Crowd Artist {i}"),
            "Crowded Album",
            2010,
        ));
    }
    for i in 0..10 {
        songs.push(song_album(
            &format!("spread{i}"),
            "Spread",
            &format!("Spread Artist {i}"),
            &format!("Spread Album {i}"),
            2010,
        ));
    }
    let items: Vec<(SongRef, Source)> = songs
        .iter()
        .enumerate()
        .map(|(i, s)| (s.clone(), Source::Home { shelf: format!("shelf{i}") }))
        .collect();
    engine.observe_candidates(items, now);
    let recs = engine.recommend(10, &empty, now + 1);
    let crowded_exploit = recs
        .iter()
        .filter(|r| r.reason != Reason::Exploration && r.song.video_id.starts_with("crowd"))
        .count();
    assert!(crowded_exploit <= 1, "crowded album exploit count {crowded_exploit}");
    let crowded = recs.iter().filter(|r| r.song.video_id.starts_with("crowd")).count();
    assert!(crowded <= 3, "crowded album count {crowded}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn filters_disregard_exclude_heard_and_artist_cooldown() {
    let now = 1_700_000_000;
    let empty = HashSet::new();
    let dir = temp_dir("filters");
    let mut engine = Engine::open(&dir, now);
    let mut songs = Vec::new();
    for i in 0..10 {
        let artist = if i < 3 {
            "ArtistA".to_string()
        } else if i < 5 {
            "ArtistB".to_string()
        } else {
            format!("Artist {i}")
        };
        songs.push(song(&format!("s{i}"), &format!("Song {i}"), &artist));
    }
    observe_home(&mut engine, &songs, now);

    // One disregard: the song never returns, the artist is still allowed.
    engine.feedback(&songs[0], Feedback::Disregard, now + 10);
    let recs = engine.recommend(10, &empty, now + 20);
    assert!(recs.iter().all(|r| r.song.video_id != "s0"));
    assert!(recs.iter().any(|r| r.song.video_id == "s1"));
    assert!(recs.iter().any(|r| r.song.video_id == "s2"));

    // Two disregards of the same artist: artist cooldown.
    engine.feedback(&songs[1], Feedback::Disregard, now + 30);
    let recs = engine.recommend(10, &empty, now + 40);
    assert!(recs.iter().all(|r| r.song.artists[0].1 != "ArtistA"));
    assert!(recs.iter().any(|r| r.song.video_id == "s3"));

    // After the cooldown the artist returns, but disregarded songs never do.
    let later = now + 30 + 7 * DAY + 1;
    let recs = engine.recommend(10, &empty, later);
    assert!(recs.iter().any(|r| r.song.video_id == "s2"));
    assert!(recs.iter().all(|r| r.song.video_id != "s0"));
    assert!(recs.iter().all(|r| r.song.video_id != "s1"));
    let much_later = now + 365 * DAY;
    let recs = engine.recommend(10, &empty, much_later);
    assert!(recs.iter().all(|r| r.song.video_id != "s0"));

    // Heard in the last 24 h: Play and early Skip filter, after 24 h they return.
    let t2 = now + 10 * DAY;
    engine.feedback(&songs[3], Feedback::Play { listened: 0.6 }, t2);
    let recs = engine.recommend(10, &empty, t2 + 100);
    assert!(recs.iter().all(|r| r.song.video_id != "s3"));
    let recs = engine.recommend(10, &empty, t2 + DAY + 1);
    assert!(recs.iter().any(|r| r.song.video_id == "s3"));

    let t3 = t2 + 2 * DAY;
    engine.feedback(&songs[4], Feedback::Skip { at: 0.2 }, t3);
    let recs = engine.recommend(10, &empty, t3 + 100);
    assert!(recs.iter().all(|r| r.song.video_id != "s4"));
    let recs = engine.recommend(10, &empty, t3 + DAY + 1);
    assert!(recs.iter().any(|r| r.song.video_id == "s4"));

    // A play with zero listening time is not "heard".
    let t4 = t3 + 2 * DAY;
    engine.feedback(&songs[5], Feedback::Play { listened: 0.0 }, t4);
    let recs = engine.recommend(10, &empty, t4 + 100);
    assert!(recs.iter().any(|r| r.song.video_id == "s5"));

    // Exclude set.
    let exclude = HashSet::from(["s6".to_string(), "s7".to_string()]);
    let recs = engine.recommend(10, &exclude, t4 + 200);
    assert!(recs.iter().all(|r| r.song.video_id != "s6"));
    assert!(recs.iter().all(|r| r.song.video_id != "s7"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn all_feedback_variants_are_recorded() {
    let now = 1_700_000_000;
    let dir = temp_dir("feedback");
    let mut engine = Engine::open(&dir, now);
    let songs: Vec<SongRef> = (0..12)
        .map(|i| song(&format!("f{i}"), &format!("Song {i}"), &format!("Artist {i}")))
        .collect();
    observe_home(&mut engine, &songs, now);
    let variants = [
        Feedback::Approve,
        Feedback::Disregard,
        Feedback::Like,
        Feedback::Unlike,
        Feedback::Dislike,
        Feedback::AddToPlaylist,
        Feedback::Queue,
        Feedback::Play { listened: 0.8 },
        Feedback::Skip { at: 0.1 },
        Feedback::PreviewFull,
        Feedback::Play { listened: 2.0 },
        Feedback::Skip { at: 0.9 },
    ];
    let mut last = 0;
    for (i, fb) in variants.into_iter().enumerate() {
        let id = engine.feedback(&songs[i], fb, now + i as u64 * 10);
        assert!(id.0 > last);
        last = id.0;
    }
    let stats = engine.stats();
    assert_eq!(stats.events_seen, 12);
    assert!(stats.can_undo);
    assert!(stats.model_updates >= 10);

    let _ = fs::remove_dir_all(&dir);

    // Feedback on a song that was never observed still works and can become a seed.
    let dir = temp_dir("feedback-unknown");
    let mut engine = Engine::open(&dir, now);
    let unknown = song("unknown", "Unknown", "Unknown Artist");
    engine.feedback(&unknown, Feedback::Like, now + 1000);
    assert_eq!(engine.stats().events_seen, 1);
    assert_eq!(engine.seeds(1)[0].video_id, "unknown");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn seeds_cold_start_positive_and_reset() {
    let now = 1_700_000_000;
    let dir = temp_dir("seeds");
    let mut engine = Engine::open(&dir, now);
    let top = song("top", "Top", "Top Artist");
    let second = song("second", "Second", "Second Artist");
    let third = song("third", "Third", "Third Artist");
    engine.observe_candidates(
        vec![chart_item(&top, 1), chart_item(&second, 2), chart_item(&third, 3)],
        now,
    );
    let seeds = engine.seeds(3);
    assert_eq!(seeds.len(), 3);
    assert_eq!(seeds[0].video_id, "top");

    engine.feedback(&third, Feedback::Approve, now + 10);
    let seeds = engine.seeds(1);
    assert_eq!(seeds[0].video_id, "third");

    engine.reset();
    let stats = engine.stats();
    assert_eq!(stats.events_seen, 0);
    assert_eq!(stats.candidates, 0);
    assert_eq!(stats.events_logged, 0);
    assert_eq!(stats.model_updates, 0);
    assert!(!stats.can_undo);
    assert!(engine.seeds(3).is_empty());
    assert!(engine.recommend(5, &HashSet::new(), now + 20).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn deterministic_engine() {
    let now = 1_700_000_000;
    let songs: Vec<SongRef> = (0..20)
        .map(|i| {
            song_album(
                &format!("d{i}"),
                &format!("Song {i}"),
                &format!("Artist {}", i % 7),
                &format!("Album {}", i % 4),
                2000 + (i % 20) as u32,
            )
        })
        .collect();
    let mut engines = Vec::new();
    for k in 0..2 {
        let dir = temp_dir(&format!("det-{k}"));
        let mut engine = Engine::open(&dir, now);
        let items: Vec<(SongRef, Source)> = songs
            .iter()
            .enumerate()
            .map(|(i, s)| (s.clone(), Source::Chart { list: "top".into(), rank: i as u32 + 1 }))
            .collect();
        engine.observe_candidates(items, now);
        for (i, s) in songs.iter().take(6).enumerate() {
            let fb = if i % 2 == 0 { Feedback::Approve } else { Feedback::Disregard };
            engine.feedback(s, fb, now + i as u64 * 30);
        }
        engines.push((engine, dir));
    }
    let exclude = HashSet::from(["d0".to_string()]);
    let recs0 = engines[0].0.recommend(10, &exclude, now + 1000);
    let recs1 = engines[1].0.recommend(10, &exclude, now + 1000);
    assert_eq!(recs0, recs1);
    for (_, dir) in engines {
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn reason_texts() {
    let cases = [
        (Reason::BecauseYouLike("Radiohead".into()), "Because you like Radiohead"),
        (Reason::RisingInCharts, "Rising in charts"),
        (Reason::NewRelease, "New release"),
        (Reason::SimilarTo("Song A".into()), "Similar to Song A"),
        (Reason::Exploration, "New for you"),
        (Reason::Popular, "Popular now"),
        (Reason::KeepComingBack("Radiohead".into()), "You keep coming back to Radiohead"),
    ];
    for (reason, expected) in cases {
        assert_eq!(reason.text(), expected);
        assert_eq!(reason.to_string(), expected);
    }
}
