#![allow(dead_code)]

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;
use ytm_recommend::{Engine, Feedback, ListenEnd, Reason, Recommendation, SongRef, Source};

pub fn temp_dir(name: &str) -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tmp-ytm/v2-recommend/tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("create test dir");
    base
}

pub fn song(id: &str, title: &str, artist: &str) -> SongRef {
    SongRef {
        video_id: id.to_string(),
        title: title.to_string(),
        artists: vec![(None, artist.to_string())],
        album: None,
        duration_secs: Some(210),
        artwork_url: None,
        explicit: false,
    }
}

pub fn song_album(id: &str, title: &str, artist: &str, album: &str, year: u32) -> SongRef {
    SongRef {
        video_id: id.to_string(),
        title: title.to_string(),
        artists: vec![(Some(format!("uc-{artist}")), artist.to_string())],
        album: Some((Some(format!("al-{album}")), format!("{album} ({year})"))),
        duration_secs: Some(210),
        artwork_url: None,
        explicit: false,
    }
}

// ---------------------------------------------------------------------------
// Simulation: 5 hidden taste profiles over 2,000 synthetic songs.
// ---------------------------------------------------------------------------

pub struct SimSong {
    pub song: SongRef,
    pub artist: usize,
    pub popularity: f32,
}

pub struct Catalog {
    pub songs: Vec<SimSong>,
    pub artist_by_id: BTreeMap<String, usize>,
}

impl Catalog {
    fn new(songs: Vec<SimSong>) -> Self {
        let artist_by_id: BTreeMap<String, usize> =
            songs.iter().map(|s| (s.song.video_id.clone(), s.artist)).collect();
        Self { songs, artist_by_id }
    }

    pub fn artist_of(&self, id: &str) -> Option<usize> {
        self.artist_by_id.get(id).copied()
    }
}

pub struct SimProfile {
    pub name: String,
    pub artists: Vec<usize>,
}

impl SimProfile {
    pub fn likes(&self, artist: Option<usize>) -> bool {
        artist.is_some_and(|a| self.artists.contains(&a))
    }
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn rng_f32(state: &mut u64) -> f32 {
    (splitmix(state) >> 40) as f32 / (1u32 << 24) as f32
}

pub fn generate_catalog(n_songs: usize) -> Catalog {
    let mut rng = 0x1234_5678_9abc_def0u64;
    let mut songs = Vec::with_capacity(n_songs);
    for i in 0..n_songs {
        let artist = i % 40;
        let album = artist * 2 + ((i / 40) % 2);
        let year = 1995 + ((i * 7 + artist * 3) % 30) as u32;
        let duration = 150 + ((i * 13) % 240) as u32;
        let explicit = i % 17 == 0;
        let popularity = rng_f32(&mut rng) * 100.0;
        let song = SongRef {
            video_id: format!("v{i}"),
            title: format!("Song {i} ({year})"),
            artists: vec![(Some(format!("UC{artist}")), format!("Artist {artist}"))],
            album: Some((Some(format!("AL{album}")), format!("Album {album} ({year})"))),
            duration_secs: Some(duration),
            artwork_url: None,
            explicit,
        };
        songs.push(SimSong { song, artist, popularity });
    }
    Catalog::new(songs)
}

pub fn profiles() -> Vec<SimProfile> {
    (0..5)
        .map(|k| SimProfile {
            name: format!("profile{}", k + 1),
            artists: (0..5).map(|j| k * 5 + j).collect(),
        })
        .collect()
}

/// Feed home shelves, artist radio lists and three daily charts into the engine.
pub fn observe_world(engine: &mut Engine, catalog: &Catalog, now: u64) {
    let home: Vec<(SongRef, Source)> = catalog
        .songs
        .iter()
        .map(|s| (s.song.clone(), Source::Home { shelf: format!("shelf{}", s.artist / 8) }))
        .collect();
    engine.observe_candidates(home, now);

    let mut radio: Vec<(SongRef, Source)> = Vec::new();
    for artist in 0..40usize {
        let seed = format!("v{artist}");
        for s in catalog.songs.iter().filter(|s| s.artist == artist).take(12) {
            radio.push((s.song.clone(), Source::Radio { seed: seed.clone() }));
        }
    }
    engine.observe_candidates(radio, now);

    for day in 0..3u64 {
        let t = now.saturating_sub((2 - day) * 86_400);
        let mut ranked: Vec<(usize, f32)> = catalog
            .songs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let shift = ((day * 37 + i as u64 * 11) % 20) as f32;
                (i, s.popularity + shift)
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.1.total_cmp(&a.1).then_with(|| {
                catalog.songs[a.0].song.video_id.cmp(&catalog.songs[b.0].song.video_id)
            })
        });
        let chart: Vec<(SongRef, Source)> = ranked
            .into_iter()
            .take(150)
            .enumerate()
            .map(|(rank, (i, _))| {
                (
                    catalog.songs[i].song.clone(),
                    Source::Chart { list: "top".to_string(), rank: rank as u32 + 1 },
                )
            })
            .collect();
        engine.observe_candidates(chart, t);
    }
}

pub fn popularity_hit(catalog: &Catalog, profile: &SimProfile, n: usize) -> f32 {
    let mut ranked: Vec<&SimSong> = catalog.songs.iter().collect();
    ranked.sort_by(|a, b| {
        b.popularity.total_cmp(&a.popularity).then_with(|| a.song.video_id.cmp(&b.song.video_id))
    });
    let top = &ranked[..n.min(ranked.len())];
    let likes = top.iter().filter(|s| profile.likes(Some(s.artist))).count();
    likes as f32 / top.len().max(1) as f32
}

fn diversity_violations(recs: &[Recommendation], catalog: &Catalog) -> usize {
    let mut violations = 0;
    for start in 0..recs.len() {
        let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
        for rec in recs.iter().skip(start).take(10) {
            if let Some(artist) = catalog.artist_of(&rec.song.video_id) {
                let c = counts.entry(artist).or_insert(0);
                *c += 1;
                if *c > 2 {
                    violations += 1;
                }
            }
        }
    }
    violations
}

struct RunStats {
    diversity_violations: usize,
    disregarded_returned: usize,
    explore_picks: usize,
    total_picks: usize,
}

#[allow(clippy::too_many_arguments)]
fn train_swipes(
    engine: &mut Engine,
    catalog: &Catalog,
    profile: &SimProfile,
    exclude: &mut HashSet<String>,
    disregarded: &mut HashSet<String>,
    now: &mut u64,
    swipes: usize,
    stats: &mut RunStats,
) {
    let mut done = 0;
    while done < swipes {
        let recs = engine.recommend(10, exclude, *now);
        if recs.is_empty() {
            break;
        }
        stats.diversity_violations += diversity_violations(&recs, catalog);
        for rec in &recs {
            stats.total_picks += 1;
            if rec.reason == Reason::Exploration {
                stats.explore_picks += 1;
            }
        }
        for rec in recs {
            if done >= swipes {
                break;
            }
            let id = rec.song.video_id.clone();
            if disregarded.contains(&id) {
                stats.disregarded_returned += 1;
            }
            if exclude.contains(&id) {
                continue;
            }
            let liked = profile.likes(catalog.artist_of(&id));
            let feedback = if liked {
                Feedback::Approve
            } else {
                disregarded.insert(id.clone());
                Feedback::Disregard
            };
            engine.feedback(&rec.song, feedback, *now);
            exclude.insert(id);
            // 12 hours per swipe: exercises the 30-day decay and 7-day cooldowns.
            *now += 43_200;
            done += 1;
        }
    }
}

fn eval_hit(
    engine: &mut Engine,
    catalog: &Catalog,
    profile: &SimProfile,
    exclude: &HashSet<String>,
    now: u64,
    n: usize,
    stats: &mut RunStats,
) -> f32 {
    let recs = engine.recommend(n, exclude, now);
    stats.diversity_violations += diversity_violations(&recs, catalog);
    for rec in &recs {
        stats.total_picks += 1;
        if rec.reason == Reason::Exploration {
            stats.explore_picks += 1;
        }
    }
    let likes = recs.iter().filter(|r| profile.likes(catalog.artist_of(&r.song.video_id))).count();
    likes as f32 / recs.len().max(1) as f32
}

pub struct SimResult {
    pub popularity_hit: f32,
    pub untrained_hit: f32,
    pub trained_hit: f32,
    pub per_profile: Vec<(String, f32, f32, f32)>,
    pub taste_change_hit: f32,
    pub taste_change_popularity: f32,
    pub taste_change_untrained: f32,
    pub diversity_violations: usize,
    pub disregarded_returned: usize,
    pub exploration_share: f32,
}

pub fn run_simulation() -> SimResult {
    let catalog = generate_catalog(2_000);
    let profile_list = profiles();
    let base_now = 1_700_000_000u64;
    let mut stats = RunStats {
        diversity_violations: 0,
        disregarded_returned: 0,
        explore_picks: 0,
        total_picks: 0,
    };
    let mut per_profile = Vec::new();
    let mut popularity_sum = 0.0;
    let mut untrained_sum = 0.0;
    let mut trained_sum = 0.0;

    for (pi, profile) in profile_list.iter().enumerate() {
        let now = base_now + pi as u64 * 10_000;
        let pop = popularity_hit(&catalog, profile, 10);

        let untrained_dir = temp_dir(&format!("sim-untrained-{pi}"));
        let mut untrained = Engine::open(&untrained_dir, now);
        observe_world(&mut untrained, &catalog, now);
        let untrained_hit = eval_hit(
            &mut untrained,
            &catalog,
            profile,
            &HashSet::new(),
            now + 5_000,
            10,
            &mut stats,
        );
        drop(untrained);
        let _ = fs::remove_dir_all(&untrained_dir);

        let trained_dir = temp_dir(&format!("sim-trained-{pi}"));
        let mut engine = Engine::open(&trained_dir, now);
        observe_world(&mut engine, &catalog, now);
        let mut exclude = HashSet::new();
        let mut disregarded = HashSet::new();
        let mut t = now + 60;
        train_swipes(
            &mut engine,
            &catalog,
            profile,
            &mut exclude,
            &mut disregarded,
            &mut t,
            50,
            &mut stats,
        );
        let trained_hit =
            eval_hit(&mut engine, &catalog, profile, &exclude, t + 60, 10, &mut stats);
        drop(engine);
        let _ = fs::remove_dir_all(&trained_dir);

        popularity_sum += pop;
        untrained_sum += untrained_hit;
        trained_sum += trained_hit;
        per_profile.push((profile.name.clone(), pop, untrained_hit, trained_hit));
    }

    let count = profile_list.len() as f32;
    let popularity_avg = popularity_sum / count;
    let untrained_hit = untrained_sum / count;
    let trained_hit = trained_sum / count;

    // Taste change: train on profile 1 for 30 swipes, then switch to profile 2 for 40.
    let change_dir = temp_dir("sim-taste-change");
    let mut engine = Engine::open(&change_dir, base_now);
    observe_world(&mut engine, &catalog, base_now);
    let mut exclude = HashSet::new();
    let mut disregarded = HashSet::new();
    let mut t = base_now + 60;
    train_swipes(
        &mut engine,
        &catalog,
        &profile_list[0],
        &mut exclude,
        &mut disregarded,
        &mut t,
        30,
        &mut stats,
    );
    train_swipes(
        &mut engine,
        &catalog,
        &profile_list[1],
        &mut exclude,
        &mut disregarded,
        &mut t,
        40,
        &mut stats,
    );
    let taste_change_hit =
        eval_hit(&mut engine, &catalog, &profile_list[1], &exclude, t + 60, 10, &mut stats);
    let taste_change_popularity = popularity_hit(&catalog, &profile_list[1], 10);
    let change_untrained_dir = temp_dir("sim-change-untrained");
    let mut change_untrained = Engine::open(&change_untrained_dir, base_now);
    observe_world(&mut change_untrained, &catalog, base_now);
    let taste_change_untrained = eval_hit(
        &mut change_untrained,
        &catalog,
        &profile_list[1],
        &HashSet::new(),
        base_now + 5_000,
        10,
        &mut stats,
    );
    drop(change_untrained);
    let _ = fs::remove_dir_all(&change_untrained_dir);
    drop(engine);
    let _ = fs::remove_dir_all(&change_dir);

    let exploration_share = if stats.total_picks == 0 {
        0.0
    } else {
        stats.explore_picks as f32 / stats.total_picks as f32
    };

    SimResult {
        popularity_hit: popularity_avg,
        untrained_hit,
        trained_hit,
        per_profile,
        taste_change_hit,
        taste_change_popularity,
        taste_change_untrained,
        diversity_violations: stats.diversity_violations,
        disregarded_returned: stats.disregarded_returned,
        exploration_share,
    }
}

pub fn print_simulation(result: &SimResult) {
    println!("simulation over 2,000 synthetic songs, 5 hidden taste profiles:");
    for (name, pop, untrained, trained) in &result.per_profile {
        println!(
            "  {name}: popularity {:.1}%  untrained {:.1}%  trained {:.1}%",
            *pop * 100.0,
            *untrained * 100.0,
            *trained * 100.0
        );
    }
    println!(
        "  average: popularity {:.1}%  untrained {:.1}%  trained {:.1}%",
        result.popularity_hit * 100.0,
        result.untrained_hit * 100.0,
        result.trained_hit * 100.0
    );
    println!(
        "  taste change (30 A swipes, then 40 B swipes): hit {:.1}% vs untrained {:.1}% vs popularity {:.1}%",
        result.taste_change_hit * 100.0,
        result.taste_change_untrained * 100.0,
        result.taste_change_popularity * 100.0
    );
    println!(
        "  disregarded songs returned: {}  diversity violations: {}  exploration share: {:.1}%",
        result.disregarded_returned,
        result.diversity_violations,
        result.exploration_share * 100.0
    );
}

fn run_listener(
    engine: &mut Engine,
    catalog: &Catalog,
    profile: &SimProfile,
    now: &mut u64,
    listens: usize,
    seen: &mut HashSet<String>,
    stats: &mut RunStats,
) {
    let mut done = 0usize;
    while done < listens {
        let recs = engine.recommend(10, &HashSet::new(), *now);
        if recs.is_empty() {
            break;
        }
        stats.diversity_violations += diversity_violations(&recs, catalog);
        for rec in recs {
            if done >= listens {
                break;
            }
            let id = rec.song.video_id.clone();
            let duration = rec.song.duration_secs.unwrap_or(210) as f32;
            let liked = profile.likes(catalog.artist_of(&id));
            let feedback = if liked {
                let repeats = u16::from(done % 9 == 0);
                let heard = duration * (1.0 + repeats as f32);
                Feedback::Listened {
                    heard_secs: heard,
                    duration_secs: duration,
                    position: 1.0,
                    repeats,
                    chosen: false,
                    end: ListenEnd::Finished,
                }
            } else {
                let position = if done % 5 == 0 { 0.35 } else { 0.08 };
                Feedback::Listened {
                    heard_secs: duration * position,
                    duration_secs: duration,
                    position,
                    repeats: 0,
                    chosen: false,
                    end: ListenEnd::Skipped,
                }
            };
            engine.feedback(&rec.song, feedback, *now);
            seen.insert(id);
            *now += 12 * 3_600;
            done += 1;
        }
    }
}

pub struct ListenSimResult {
    pub popularity_hit: f32,
    pub untrained_hit: f32,
    pub trained_hit: f32,
    pub taste_change_hit: f32,
    pub taste_change_popularity: f32,
    pub taste_change_untrained: f32,
    pub diversity_violations: usize,
}

pub fn run_listen_simulation() -> ListenSimResult {
    let catalog = generate_catalog(2_000);
    let profile_list = profiles();
    let base_now = 1_700_000_000u64;
    let mut stats = RunStats {
        diversity_violations: 0,
        disregarded_returned: 0,
        explore_picks: 0,
        total_picks: 0,
    };
    let mut popularity_sum = 0.0;
    let mut untrained_sum = 0.0;
    let mut trained_sum = 0.0;
    for (pi, profile) in profile_list.iter().enumerate() {
        let now = base_now + pi as u64 * 10_000;
        let pop = popularity_hit(&catalog, profile, 10);
        let untrained_dir = temp_dir(&format!("listen-untrained-{pi}"));
        let mut untrained = Engine::open(&untrained_dir, now);
        observe_world(&mut untrained, &catalog, now);
        let untrained_hit = eval_hit(
            &mut untrained,
            &catalog,
            profile,
            &HashSet::new(),
            now + 5_000,
            10,
            &mut stats,
        );
        drop(untrained);
        let _ = fs::remove_dir_all(&untrained_dir);

        let trained_dir = temp_dir(&format!("listen-trained-{pi}"));
        let mut engine = Engine::open(&trained_dir, now);
        observe_world(&mut engine, &catalog, now);
        let mut seen = HashSet::new();
        let mut t = now + 60;
        run_listener(&mut engine, &catalog, profile, &mut t, 50, &mut seen, &mut stats);
        let trained_hit = eval_hit(&mut engine, &catalog, profile, &seen, t + 60, 10, &mut stats);
        drop(engine);
        let _ = fs::remove_dir_all(&trained_dir);
        popularity_sum += pop;
        untrained_sum += untrained_hit;
        trained_sum += trained_hit;
    }
    let count = profile_list.len() as f32;

    let change_dir = temp_dir("listen-taste-change");
    let mut engine = Engine::open(&change_dir, base_now);
    observe_world(&mut engine, &catalog, base_now);
    let mut seen = HashSet::new();
    let mut t = base_now + 60;
    run_listener(&mut engine, &catalog, &profile_list[0], &mut t, 30, &mut seen, &mut stats);
    run_listener(&mut engine, &catalog, &profile_list[1], &mut t, 40, &mut seen, &mut stats);
    let taste_change_hit =
        eval_hit(&mut engine, &catalog, &profile_list[1], &seen, t + 60, 10, &mut stats);
    let taste_change_popularity = popularity_hit(&catalog, &profile_list[1], 10);
    let change_untrained_dir = temp_dir("listen-change-untrained");
    let mut change_untrained = Engine::open(&change_untrained_dir, base_now);
    observe_world(&mut change_untrained, &catalog, base_now);
    let taste_change_untrained = eval_hit(
        &mut change_untrained,
        &catalog,
        &profile_list[1],
        &HashSet::new(),
        base_now + 5_000,
        10,
        &mut stats,
    );
    drop(change_untrained);
    let _ = fs::remove_dir_all(&change_untrained_dir);
    drop(engine);
    let _ = fs::remove_dir_all(&change_dir);

    ListenSimResult {
        popularity_hit: popularity_sum / count,
        untrained_hit: untrained_sum / count,
        trained_hit: trained_sum / count,
        taste_change_hit,
        taste_change_popularity,
        taste_change_untrained,
        diversity_violations: stats.diversity_violations,
    }
}

pub fn print_listen_simulation(result: &ListenSimResult) {
    println!(
        "listener simulation (no swipes, only listens/skips/repeats), 2,000 songs, 5 profiles:"
    );
    println!(
        "  average: popularity {:.1}%  untrained {:.1}%  trained {:.1}%",
        result.popularity_hit * 100.0,
        result.untrained_hit * 100.0,
        result.trained_hit * 100.0
    );
    println!(
        "  taste change (30 A listens, then 40 B listens): hit {:.1}% vs untrained {:.1}% vs popularity {:.1}%",
        result.taste_change_hit * 100.0,
        result.taste_change_untrained * 100.0,
        result.taste_change_popularity * 100.0
    );
    println!("  diversity violations: {}", result.diversity_violations);
}
