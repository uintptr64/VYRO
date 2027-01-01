mod common;

use common::{song, temp_dir};
use std::collections::HashSet;
use std::fs;
use ytm_recommend::{Engine, Feedback, ListenEnd, Reason, Recommendation, SongRef, Source};

const NOW: u64 = 1_700_000_000;
const DAY: u64 = 86_400;

fn listen(
    heard_secs: f32,
    duration_secs: f32,
    position: f32,
    repeats: u16,
    chosen: bool,
    end: ListenEnd,
) -> Feedback {
    Feedback::Listened { heard_secs, duration_secs, position, repeats, chosen, end }
}

fn finished(duration: f32) -> Feedback {
    listen(duration, duration, 1.0, 0, false, ListenEnd::Finished)
}

fn early_skip(duration: f32, chosen: bool, end: ListenEnd) -> Feedback {
    listen(duration * 0.05, duration, 0.05, 0, chosen, end)
}

fn observe_home(engine: &mut Engine, songs: &[SongRef], now: u64) {
    let items: Vec<(SongRef, Source)> =
        songs.iter().map(|s| (s.clone(), Source::Home { shelf: "s".into() })).collect();
    engine.observe_candidates(items, now);
}

fn score_of(recs: &[Recommendation], id: &str) -> f32 {
    recs.iter().find(|r| r.song.video_id == id).map_or(f32::NEG_INFINITY, |r| r.score)
}

fn b_score_with(name: &str, feedback: Option<Feedback>) -> f32 {
    let dir = temp_dir(name);
    let mut engine = Engine::open(&dir, NOW);
    let a = song("a", "A", "Artist P");
    let b = song("b", "B", "Artist P");
    let c = song("c", "C", "Artist Q");
    observe_home(&mut engine, &[a.clone(), b, c], NOW);
    if let Some(feedback) = feedback {
        engine.feedback(&a, feedback, NOW + 10);
    }
    let exclude = HashSet::from(["a".to_string(), "c".to_string()]);
    let recs = engine.recommend(1, &exclude, NOW + 20);
    let score = score_of(&recs, "b");
    let _ = fs::remove_dir_all(&dir);
    score
}

#[test]
fn listen_length_is_smooth_and_uses_seconds() {
    let fractions = [0.0f32, 0.09, 0.11, 0.25, 0.49, 0.51, 0.75, 0.84, 0.86, 1.0];
    let mut scores = Vec::new();
    for (i, fraction) in fractions.iter().enumerate() {
        let feedback = listen(*fraction * 200.0, 200.0, *fraction, 0, false, ListenEnd::Stopped);
        scores.push(b_score_with(&format!("listen-len-{i}"), Some(feedback)));
    }
    for pair in scores.windows(2) {
        assert!(pair[1] >= pair[0] - 1e-4, "score dropped: {pair:?}");
    }
    assert!(scores[9] > scores[0] + 0.10, "full listen must beat zero: {:?}", scores);
    for (a, b) in [(1, 2), (4, 5), (7, 8)] {
        let jump = (scores[b] - scores[a]).abs();
        assert!(jump < 0.08, "jump at threshold indices {a}->{b}: {jump}");
    }

    let baseline = b_score_with("listen-sec-base", None);
    let long = b_score_with(
        "listen-sec-long",
        Some(listen(30.0, 600.0, 0.05, 0, false, ListenEnd::Stopped)),
    );
    let short = b_score_with(
        "listen-sec-short",
        Some(listen(30.0, 60.0, 0.5, 0, false, ListenEnd::Stopped)),
    );
    assert!(short > long + 0.05, "30 s of a short track must count more: {short} vs {long}");
    assert!(
        long > baseline + 0.005,
        "seconds must still count on a long track: {long} vs {baseline}"
    );
}

#[test]
fn skip_position_end_chosen_and_seek() {
    let baseline = b_score_with("skip-base", None);
    let early = b_score_with("skip-early", Some(early_skip(200.0, false, ListenEnd::Skipped)));
    let late =
        b_score_with("skip-late", Some(listen(190.0, 200.0, 0.95, 0, false, ListenEnd::Skipped)));
    let replaced =
        b_score_with("skip-replaced", Some(early_skip(200.0, false, ListenEnd::Replaced)));
    let stopped =
        b_score_with("skip-stopped", Some(listen(10.0, 200.0, 0.05, 0, false, ListenEnd::Stopped)));
    let stopped_zero = b_score_with(
        "skip-stopped-zero",
        Some(listen(0.0, 200.0, 0.0, 0, false, ListenEnd::Stopped)),
    );
    let seeked =
        b_score_with("skip-seeked", Some(listen(1.0, 200.0, 0.95, 0, false, ListenEnd::Skipped)));
    let chosen = b_score_with("skip-chosen", Some(early_skip(200.0, true, ListenEnd::Skipped)));

    assert!(early < baseline - 0.05, "early skip should be negative: {early} vs {baseline}");
    assert!(late > baseline + 0.005, "late skip should be neutral/positive: {late} vs {baseline}");
    assert!(replaced > early + 0.03, "replaced weaker than skipped: {replaced} vs {early}");
    assert!(replaced < baseline - 0.01);
    assert!(stopped >= baseline - 0.001, "stopped must never be negative: {stopped} vs {baseline}");
    assert!((stopped_zero - baseline).abs() < 0.01, "stopped with 0 heard is neutral");
    assert!(
        (seeked - baseline).abs() < 0.05,
        "seeked skip close to neutral: {seeked} vs {baseline}"
    );
    assert!(seeked < late && seeked > early);
    assert!(chosen > early + 0.03, "chosen skip counts less: {chosen} vs {early}");
    assert!(chosen < baseline);
}

#[test]
fn skip_runs_attenuate_and_history_dampens() {
    let songs: Vec<SongRef> = vec![
        song("x1", "X1", "Artist A1"),
        song("x2", "X2", "Artist A2"),
        song("x3", "X3", "Artist A3"),
        song("y1", "Y1", "Artist Y"),
        song("y2", "Y2", "Artist Y"),
        song("q", "Q", "Artist Q"),
    ];
    let dir_a = temp_dir("skip-run-a");
    let dir_b = temp_dir("skip-run-b");
    let mut a = Engine::open(&dir_a, NOW);
    let mut b = Engine::open(&dir_b, NOW);
    observe_home(&mut a, &songs, NOW);
    observe_home(&mut b, &songs, NOW);
    for engine in [&mut a, &mut b] {
        for (i, idx) in [0usize, 1, 2].into_iter().enumerate() {
            engine.feedback(
                &songs[idx],
                early_skip(200.0, false, ListenEnd::Skipped),
                NOW + 10 + i as u64,
            );
        }
    }
    // Engine A: y1 is the 4th rapid skip (attenuated).
    a.feedback(&songs[3], early_skip(200.0, false, ListenEnd::Skipped), NOW + 13);
    a.feedback(&songs[5], listen(0.0, 200.0, 0.0, 0, false, ListenEnd::Stopped), NOW + 14);
    // Engine B: neutral stop resets the run, then y1 is a full-strength skip.
    b.feedback(&songs[5], listen(0.0, 200.0, 0.0, 0, false, ListenEnd::Stopped), NOW + 13);
    b.feedback(&songs[3], early_skip(200.0, false, ListenEnd::Skipped), NOW + 14);
    let exclude = HashSet::from([
        "x1".to_string(),
        "x2".to_string(),
        "x3".to_string(),
        "y1".to_string(),
        "q".to_string(),
    ]);
    let recs_a = a.recommend(1, &exclude, NOW + 100);
    let recs_b = b.recommend(1, &exclude, NOW + 100);
    let score_a = score_of(&recs_a, "y2");
    let score_b = score_of(&recs_b, "y2");
    assert!(score_a > score_b + 0.05, "skip run should attenuate: {score_a} vs {score_b}");
    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);

    // One skip must not sink an artist with a strong positive history.
    let history_songs: Vec<SongRef> = vec![
        song("p1", "P1", "Artist P"),
        song("p2", "P2", "Artist P"),
        song("p3", "P3", "Artist P"),
        song("q1", "Q1", "Artist Q"),
    ];
    let history_score = |name: &str, finish: bool| -> f32 {
        let dir = temp_dir(name);
        let mut engine = Engine::open(&dir, NOW);
        observe_home(&mut engine, &history_songs, NOW);
        if finish {
            engine.feedback(&history_songs[0], finished(200.0), NOW + 10);
        }
        engine.feedback(&history_songs[1], early_skip(200.0, false, ListenEnd::Skipped), NOW + 20);
        let exclude = HashSet::from(["p1".to_string(), "p2".to_string(), "q1".to_string()]);
        let recs = engine.recommend(1, &exclude, NOW + 30);
        let score = score_of(&recs, "p3");
        let _ = fs::remove_dir_all(&dir);
        score
    };
    let with_history = history_score("history-with", true);
    let without_history = history_score("history-without", false);
    assert!(
        with_history > without_history + 0.05,
        "positive history must dampen skip: {with_history} vs {without_history}"
    );

    // Song-level strong history: finish then early skip, then return after rest.
    let dir = temp_dir("history-song");
    let p1 = song("p1", "P1", "Artist P");
    let q1 = song("q1", "Q1", "Artist Q");
    let mut engine = Engine::open(&dir, NOW);
    observe_home(&mut engine, &[p1.clone(), q1.clone()], NOW);
    engine.feedback(&p1, finished(200.0), NOW + 10);
    engine.feedback(&p1, early_skip(200.0, false, ListenEnd::Skipped), NOW + 20);
    let recs = engine.recommend(1, &HashSet::from(["q1".to_string()]), NOW + 20 + DAY + 10);
    let after_skip = score_of(&recs, "p1");
    let dir_base = temp_dir("history-song-base");
    let mut base = Engine::open(&dir_base, NOW);
    observe_home(&mut base, &[p1, q1], NOW);
    let base_recs = base.recommend(1, &HashSet::from(["q1".to_string()]), NOW + 20);
    let baseline = score_of(&base_recs, "p1");
    assert!(
        after_skip > baseline + 0.01,
        "song history should stay positive: {after_skip} vs {baseline}"
    );
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir_base);
}

#[test]
fn repeats_diminish_cap_and_later_day_return_is_stronger() {
    let repeat_score = |r: u16, name: &str| -> f32 {
        let dir = temp_dir(name);
        let mut engine = Engine::open(&dir, NOW);
        let a = song("a", "A", "Artist R");
        let b = song("b", "B", "Artist R");
        observe_home(&mut engine, &[a.clone(), b], NOW);
        engine.feedback(&a, listen(200.0, 200.0, 1.0, r, false, ListenEnd::Finished), NOW + 10);
        let recs = engine.recommend(1, &HashSet::from(["a".to_string()]), NOW + 20);
        let score = score_of(&recs, "b");
        let _ = fs::remove_dir_all(&dir);
        score
    };
    let s0 = repeat_score(0, "repeat-0");
    let s1 = repeat_score(1, "repeat-1");
    let s2 = repeat_score(2, "repeat-2");
    let s4 = repeat_score(4, "repeat-4");
    let s8 = repeat_score(8, "repeat-8");
    let s100 = repeat_score(100, "repeat-100");
    assert!(s1 > s0 && s2 > s1 && s4 > s2 && s8 > s4);
    let d01 = s1 - s0;
    let d12 = s2 - s1;
    let d24 = s4 - s2;
    let d48 = s8 - s4;
    assert!(d01 > d12, "diminishing returns: {d01} vs {d12}");
    assert!(d12 > d48 && d24 > d48, "diminishing returns later: {d12}, {d24}, {d48}");
    assert!((s8 - s100).abs() < 1e-6, "repeats must cap: {s8} vs {s100}");

    let event_score = |name: &str, events: &[(u64, Feedback)]| -> f32 {
        let dir = temp_dir(name);
        let mut engine = Engine::open(&dir, NOW);
        let a = song("a", "A", "Artist T");
        let b = song("b", "B", "Artist T");
        observe_home(&mut engine, &[a.clone(), b], NOW);
        for (offset, feedback) in events.iter().cloned() {
            engine.feedback(&a, feedback, NOW + offset);
        }
        let recs = engine.recommend(1, &HashSet::from(["a".to_string()]), NOW + 2 * DAY);
        let score = score_of(&recs, "b");
        let _ = fs::remove_dir_all(&dir);
        score
    };
    let later_day =
        event_score("return-later-day", &[(10, finished(200.0)), (10 + DAY, finished(200.0))]);
    let loop_single = event_score(
        "return-loop-single",
        &[(10, listen(200.0, 200.0, 1.0, 1, false, ListenEnd::Finished))],
    );
    let loop_same_session =
        event_score("return-loop-session", &[(10, finished(200.0)), (610, finished(200.0))]);
    assert!(
        later_day > loop_single + 0.05,
        "later day stronger than repeat: {later_day} vs {loop_single}"
    );
    assert!(
        later_day > loop_same_session + 0.05,
        "later day stronger than loop: {later_day} vs {loop_same_session}"
    );
}

#[test]
fn early_skipped_songs_rest_grow_and_banned_api_undoes() {
    let dir = temp_dir("listen-rest");
    let now = NOW;
    let s1 = song("s1", "S1", "Artist A");
    let s2 = song("s2", "S2", "Artist B");
    let mut engine = Engine::open(&dir, now);
    observe_home(&mut engine, &[s1.clone(), s2.clone()], now);
    let skip = |duration: f32| listen(0.0, duration, 0.05, 0, false, ListenEnd::Skipped);
    engine.feedback(&s1, skip(200.0), now + 10);
    let recs = engine.recommend(2, &HashSet::new(), now + 10 + 3_600);
    assert!(recs.iter().all(|r| r.song.video_id != "s1"));
    let recs = engine.recommend(2, &HashSet::new(), now + 10 + 25 * 3_600);
    assert!(recs.iter().any(|r| r.song.video_id == "s1"));

    let second = now + 10 + 25 * 3_600;
    engine.feedback(&s1, skip(200.0), second);
    let recs = engine.recommend(2, &HashSet::new(), second + 25 * 3_600);
    assert!(recs.iter().all(|r| r.song.video_id != "s1"), "second rest should exceed 24 h");
    let recs = engine.recommend(2, &HashSet::new(), second + 49 * 3_600);
    assert!(recs.iter().any(|r| r.song.video_id == "s1"));

    let later = second + 49 * 3_600 + 100;
    engine.feedback(&s2, Feedback::Disregard, later);
    assert!(engine.is_banned("s2"));
    assert_eq!(engine.banned().collect::<Vec<_>>(), vec!["s2"]);
    assert_eq!(engine.banned().count(), engine.stats().disregarded);
    let far = later + 100 * DAY;
    let recs = engine.recommend(2, &HashSet::new(), far);
    assert!(recs.iter().all(|r| r.song.video_id != "s2"));
    assert!(recs.iter().any(|r| r.song.video_id == "s1"));
    let undone = engine.undo().expect("undo disregard");
    assert_eq!(undone.1, Feedback::Disregard);
    assert!(!engine.is_banned("s2"));
    assert_eq!(engine.banned().count(), 0);
    let recs = engine.recommend(2, &HashSet::new(), far);
    assert!(recs.iter().any(|r| r.song.video_id == "s2"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn returned_artist_gets_reason_and_affinity() {
    let now = NOW;
    let dir = temp_dir("return-reason");
    let a1 = song("a1", "A1", "Comeback Artist");
    let a2 = song("a2", "A2", "Comeback Artist");
    let q1 = song("q1", "Q1", "Other Artist");
    let mut engine = Engine::open(&dir, now);
    observe_home(&mut engine, &[a1.clone(), a2, q1], now);
    engine.feedback(&a1, finished(200.0), now + 10);
    engine.feedback(&a1, finished(200.0), now + DAY + 10);
    // One return already ranks higher, but is not yet worth saying.
    let recs = engine.recommend(2, &HashSet::from(["a1".to_string()]), now + DAY + 20);
    assert!(!matches!(recs[0].reason, Reason::KeepComingBack(_)));
    assert!(score_of(&recs, "a2") > score_of(&recs, "q1"));
    engine.feedback(&a1, finished(200.0), now + 2 * DAY + 10);
    engine.feedback(&a1, finished(200.0), now + 3 * DAY + 10);
    let recs = engine.recommend(2, &HashSet::from(["a1".to_string()]), now + 3 * DAY + 20);
    assert_eq!(recs[0].song.video_id, "a2");
    assert_eq!(recs[0].reason, Reason::KeepComingBack("Comeback Artist".to_string()));
    assert_eq!(recs[0].reason.text(), "You keep coming back to Comeback Artist");
    assert!(score_of(&recs, "a2") > score_of(&recs, "q1"));
    let _ = fs::remove_dir_all(&dir);

    // Returning on a later day with a different song by the same artist also counts.
    let dir = temp_dir("return-reason-artist");
    let a1 = song("a1", "A1", "Comeback Artist");
    let a2 = song("a2", "A2", "Comeback Artist");
    let a3 = song("a3", "A3", "Comeback Artist");
    let q1 = song("q1", "Q1", "Other Artist");
    let mut engine = Engine::open(&dir, now);
    observe_home(&mut engine, &[a1.clone(), a2.clone(), a3, q1], now);
    engine.feedback(&a1, finished(200.0), now + 10);
    engine.feedback(&a2, finished(200.0), now + DAY + 10);
    engine.feedback(&a1, finished(200.0), now + 2 * DAY + 10);
    engine.feedback(&a2, finished(200.0), now + 3 * DAY + 10);
    let exclude = HashSet::from(["a1".to_string(), "a2".to_string()]);
    let recs = engine.recommend(2, &exclude, now + 3 * DAY + 20);
    assert_eq!(recs[0].song.video_id, "a3");
    assert_eq!(recs[0].reason, Reason::KeepComingBack("Comeback Artist".to_string()));
    assert!(score_of(&recs, "a3") > score_of(&recs, "q1"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn garbage_listen_inputs_are_safe() {
    let dir = temp_dir("listen-garbage");
    let now = NOW;
    let a = song("a", "A", "Artist G");
    let b = song("b", "B", "Artist G");
    let mut engine = Engine::open(&dir, now);
    observe_home(&mut engine, &[a.clone(), b], now);
    let bad = [
        listen(f32::NAN, f32::NAN, f32::NAN, u16::MAX, false, ListenEnd::Skipped),
        listen(f32::INFINITY, -5.0, 99.0, u16::MAX, true, ListenEnd::Finished),
        listen(-10.0, 0.0, -1.0, 0, true, ListenEnd::Stopped),
        listen(1e30, 1e-30, 0.5, 0, false, ListenEnd::Replaced),
        Feedback::Play { listened: f32::NAN },
        Feedback::Skip { at: f32::INFINITY },
        Feedback::Play { listened: -2.0 },
        Feedback::Skip { at: -1.0 },
    ];
    for (i, feedback) in bad.into_iter().enumerate() {
        engine.feedback(&a, feedback, now + 10 + i as u64);
    }
    assert_eq!(engine.stats().events_seen, 8);
    let recs = engine.recommend(5, &HashSet::new(), now + 100);
    assert!(!recs.is_empty());
    for rec in &recs {
        assert!(rec.score.is_finite());
    }
    engine.save().expect("save finite state after garbage");
    let mut loaded = Engine::open(&dir, now + 200);
    assert_eq!(loaded.stats().events_seen, 8);
    let recs = loaded.recommend(5, &HashSet::new(), now + 300);
    assert!(recs.iter().all(|r| r.score.is_finite()));
    assert!(!loaded.is_banned("a"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn old_saved_log_loads_and_replays() {
    let dir = temp_dir("listen-old-log");
    let now = NOW;
    let a = song("a", "A", "Artist O");
    let b = song("b", "B", "Artist O");
    let mut engine = Engine::open(&dir, now);
    observe_home(&mut engine, &[a.clone(), b.clone()], now);
    engine.feedback(&a, Feedback::Play { listened: 0.7 }, now + 10);
    engine.feedback(&a, Feedback::Skip { at: 0.2 }, now + 20);
    engine.feedback(&b, Feedback::Approve, now + 30);
    engine.save().expect("save");
    let path = dir.join("recommend.json");
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    if let Some(snapshot) = value.get_mut("snapshot").and_then(|v| v.as_object_mut()) {
        let _ = snapshot.remove("song_stats");
        let _ = snapshot.remove("artist_returns");
        let _ = snapshot.remove("skip_streak");
        let _ = snapshot.remove("last_skip_time");
    }
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let mut loaded = Engine::open(&dir, now + 100);
    assert_eq!(loaded.stats().events_seen, 3);
    assert!(loaded.stats().can_undo);
    let undone = loaded.undo().expect("undo approve");
    assert_eq!(undone.1, Feedback::Approve);
    let recs = loaded.recommend(5, &HashSet::new(), now + 200);
    assert!(recs.len() <= 5);
    assert!(!loaded.is_banned("a"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn undo_with_new_event_matches_engine_without_decision() {
    let now = NOW;
    let a = song("a", "A", "Artist U");
    let b = song("b", "B", "Artist U");
    let c = song("c", "C", "Artist U");
    let d = song("d", "D", "Artist U");
    let dir_a = temp_dir("listen-undo-a");
    let dir_b = temp_dir("listen-undo-b");
    let mut with_decision = Engine::open(&dir_a, now);
    let mut without_decision = Engine::open(&dir_b, now);
    observe_home(&mut with_decision, &[a.clone(), b.clone(), c.clone(), d.clone()], now);
    observe_home(&mut without_decision, &[a.clone(), b.clone(), c.clone(), d], now);
    with_decision.feedback(&a, Feedback::Disregard, now + 10);
    assert!(with_decision.is_banned("a"));
    for engine in [&mut with_decision, &mut without_decision] {
        engine.feedback(&b, finished(200.0), now + 20);
        engine.feedback(&c, early_skip(200.0, false, ListenEnd::Skipped), now + 30);
        engine.feedback(&c, Feedback::Like, now + 40);
    }
    let undone = with_decision.undo().expect("undo disregard");
    assert_eq!(undone.0.video_id, "a");
    assert_eq!(undone.1, Feedback::Disregard);
    assert!(!with_decision.is_banned("a"));
    assert_eq!(with_decision.stats(), without_decision.stats());
    assert_eq!(
        with_decision.recommend(10, &HashSet::new(), now + 50),
        without_decision.recommend(10, &HashSet::new(), now + 50)
    );
    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);
}
