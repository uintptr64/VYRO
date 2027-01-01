//! A long run on a jittery network that must never leave the device dry.
//! Ignored by default: `BENCH_JITTER=1 BENCH_SOAK_SECONDS=3600`, fixtures as
//! for `perf.rs` (`scripts/engine-perf.sh` makes them).

#![allow(dead_code)]

#[path = "perf.rs"]
mod perf;

use std::time::{Duration, Instant};

use ytm_core::command::Command;

#[test]
#[ignore]
fn soak_without_underruns() {
    let rig = perf::Rig::new(false);
    rig.to_sound(false, || rig.open("s0"));
    for i in 1..200 {
        rig.queue(&format!("s{i}"));
    }
    let seconds = perf::env("BENCH_SOAK_SECONDS", 3600);
    let began = Instant::now();
    let mut step = 0u64;
    let mut seen = 0;
    while began.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_secs(5));
        rig.capture.clear();
        // What was done just before the device ran dry.
        if rig.capture.underruns() > seen {
            seen = rig.capture.underruns();
            println!(
                "METRIC dry after_step={} seconds={} underruns={seen}",
                step % 48,
                began.elapsed().as_secs()
            );
        }
        step += 1;
        // A line every five minutes, so a cut-off run still says something.
        if step % 60 == 0 {
            println!(
                "METRIC soak_so_far seconds={} underruns={}",
                began.elapsed().as_secs(),
                rig.capture.underruns()
            );
        }
        // Now and then: a seek ahead, a seek back, a skip, a pause.
        match step % 48 {
            12 => rig.run(Command::SeekTo(150.0)),
            24 => rig.run(Command::SeekTo(20.0)),
            30 => rig.run(Command::Next),
            36 => rig.run(Command::Pause),
            37 => rig.run(Command::Play),
            _ => {}
        }
    }
    let (api, media, bytes, connections) = rig.server.snapshot();
    println!(
        "METRIC soak seconds={seconds} underruns={} api={api} media={media} mb={} connections={connections}",
        rig.capture.underruns(),
        bytes / 1_000_000
    );
    assert_eq!(rig.capture.underruns(), 0);
}
