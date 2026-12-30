//! The solver in a real helper process. A test file of its own, because the
//! helper registration is process-wide.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

use ytm_native_audio::script::{ScriptSolver, StaticScriptSolver};

const SCRIPT: &str = include_str!("fixtures/player_iife.js");

fn use_helper() {
    ytm_native_audio::use_solver_helper(env!("CARGO_BIN_EXE_ytm-native-audio-probe").into());
}

#[test]
fn a_real_helper_process_solves_a_script() {
    use_helper();
    let solver = StaticScriptSolver::new(SCRIPT);
    let script = solver.ensure_script().expect("script");
    let solved = solver.solve(&script, Some("abcdef"), Some("xyz123")).expect("solved");
    assert_eq!(solved.sig.as_deref(), Some("edcba"));
    assert_eq!(solved.n.as_deref(), Some("321zyx_n"));
    // The helper has exited and been reaped, so its memory is back.
    #[cfg(target_os = "linux")]
    for task in std::fs::read_dir("/proc/self/task").expect("tasks").flatten() {
        let children = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
        assert_eq!(children.trim(), "", "a helper is still running");
    }
}

/// Time and peak memory of one helper run; the peak is read from `/proc`.
fn measured(source: &str, preprocessed: bool) -> (std::time::Duration, u64, Option<String>) {
    let job = serde_json::json!({
        "source": source, "preprocessed": preprocessed, "sig": "abcdef", "n": "xyz123",
        "script": 8 << 20, "memory": 768 << 20, "stack": 16 << 20,
        "time_ms": 90_000, "output": 4096,
    })
    .to_string();
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ytm-native-audio-probe"))
        .arg("--ytm-solver-helper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("helper");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = child.stdout.take().expect("stdout");
    let writer = std::thread::spawn(move || stdin.write_all(job.as_bytes()));
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        stdout.read_to_string(&mut text).map(|_| text)
    });
    let status = format!("/proc/{}/status", child.id());
    let mut peak = 0u64;
    while child.try_wait().expect("wait").is_none() {
        let text = std::fs::read_to_string(&status).unwrap_or_default();
        let kb = text
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok());
        peak = peak.max(kb.unwrap_or(0));
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let took = started.elapsed();
    let _ = writer.join();
    let answer: serde_json::Value =
        serde_json::from_str(&reader.join().expect("reader").expect("answer")).expect("json");
    assert!(answer["error"].is_null(), "{}", answer["error"]);
    (took, peak, answer["prepared"].as_str().map(str::to_owned))
}

/// `cargo test --release -p ytm-native-audio --test helper -- --ignored --nocapture`
#[test]
#[ignore = "measurement, run by hand"]
fn helper_cost_on_a_player_sized_script() {
    let mut filler = String::new();
    let mut index = 0;
    while filler.len() < 2_800_000 {
        filler.push_str(&format!(
            "var q{index}=function(a,b){{var c=[a,b,{index},\"s{index}\"];for(var d=0;d<c.length;d++){{if(c[d]&&b>d)c[d]=c[d]+a.x(d)}}return c.join(\"\")}};\n"
        ));
        index += 1;
    }
    let source = SCRIPT.replacen("(function(){", &format!("(function(){{\n{filler}"), 1);
    let (took, peak, prepared) = measured(&source, false);
    let prepared = prepared.expect("prepared player");
    println!("first run: {took:?}, peak {peak} kB, prepared {} bytes", prepared.len());
    for _ in 0..3 {
        let (took, peak, _) = measured(&prepared, true);
        println!("later run: {took:?}, peak {peak} kB");
    }
}
