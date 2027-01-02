//! The solver in a real helper process. A test file of its own, because the
//! helper registration is process-wide.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

use ytm_native_audio::script::{ScriptSolver, StaticScriptSolver};
use ytm_native_audio::solver_test_hooks as hooks;

const SCRIPT: &str = include_str!("fixtures/player_iife.js");

fn use_helper() {
    ytm_native_audio::use_solver_helper(env!("CARGO_BIN_EXE_ytm-native-audio-probe").into());
}

/// A test that counts child processes must not see another test's helper.
static HELPERS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn a_real_helper_process_solves_a_script() {
    let _one = HELPERS.lock().unwrap_or_else(|p| p.into_inner());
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
    let (times, answers, memory) = kept(&prepared, 20);
    println!("kept helper: {times:?}, heap {} kB", answers[19]["heap_kb"]);
    println!("kept helper resident kB, idle after song 1 and after song 20: {memory:?}");
}

#[test]
fn a_kept_helper_answers_further_jobs_without_the_source_again() {
    let _one = HELPERS.lock().unwrap_or_else(|p| p.into_inner());
    // The prepared form of the synthetic script, from one full run.
    let (_, _, prepared) = measured(SCRIPT, false);
    let prepared = prepared.expect("prepared player");
    let (_, answers, memory) = kept(&prepared, 10);
    // Memory budget: further songs cost the kept helper nothing to speak of.
    if let [Some(first), Some(last)] = memory[..] {
        assert!(last < first + 8_000, "grew from {first} to {last} kB");
    }
    for answer in answers {
        assert_eq!(answer["compact"], true, "{answer}");
        assert_eq!(answer["sig"], "edcba", "{answer}");
        assert_eq!(answer["n"], "321zyx_n", "{answer}");
    }
}

/// `jobs` keyed jobs to one helper: the time of each, and the answers.
fn kept(
    prepared: &str,
    jobs: usize,
) -> (Vec<std::time::Duration>, Vec<serde_json::Value>, Vec<Option<u64>>) {
    use std::io::{BufRead, BufReader};
    let mut child = Command::new(env!("CARGO_BIN_EXE_ytm-native-audio-probe"))
        .arg("--ytm-solver-helper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("helper");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
    let (mut times, mut answers) = (Vec::new(), Vec::new());
    let mut memory = Vec::new();
    for index in 0..jobs {
        let mut job = serde_json::json!({
            "key": "one", "sig": "abcdef", "n": "xyz123", "compact": true,
            "script": 8 << 20, "memory": 768 << 20, "stack": 16 << 20,
            "time_ms": 90_000, "output": 4096,
        });
        if index == 0 {
            job["source"] = prepared.into();
        }
        let started = Instant::now();
        writeln!(stdin, "{job}").expect("job");
        let line = lines.next().expect("answer").expect("line");
        times.push(started.elapsed());
        answers.push(serde_json::from_str(&line).expect("json"));
        if index == 0 || index + 1 == jobs {
            std::thread::sleep(std::time::Duration::from_secs(1));
            memory.push(resident_kb(child.id()));
        }
    }
    drop(stdin);
    let _ = child.wait();
    (times, answers, memory)
}

/// Resident memory of a process; Linux only.
fn resident_kb(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for name in ["RssAnon:", "RssFile:"] {
        let part = status.lines().find_map(|line| line.strip_prefix(name))?;
        println!("  {name} {}", part.trim());
    }
    let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    line.split_whitespace().next()?.parse().ok()
}

/// A script the size of a player, most of it not needed after loading.
fn player_sized() -> String {
    let mut filler = String::new();
    let mut index = 0;
    while filler.len() < 2_800_000 {
        filler.push_str(&format!(
            "var q{index}=function(a,b){{var c=[a,b,{index},\"s{index}\"];for(var d=0;d<c.length;d++){{if(c[d]&&b>d)c[d]=c[d]+a.x(d)}}return c.join(\"\")}};\n"
        ));
        index += 1;
    }
    SCRIPT.replacen("(function(){", &format!("(function(){{\n{filler}"), 1)
}

/// Memory budget: the warm helper does not keep what parsing took (about
/// 65 MB when it parsed the player itself).
#[test]
fn a_warm_helper_does_not_keep_the_parsers_memory() {
    let _one = HELPERS.lock().unwrap_or_else(|p| p.into_inner());
    let (_, _, prepared) = measured(&player_sized(), false);
    let (_, answers, memory) = kept(&prepared.expect("prepared"), 3);
    assert_eq!(answers[2]["compact"], true, "{}", answers[2]);
    assert_eq!(answers[2]["sig"], "edcba");
    if let Some(Some(resident)) = memory.last() {
        assert!(*resident < 40_000, "{resident} kB resident");
    }
}

fn until_warm() -> bool {
    let until = Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if let Some(compact) = hooks::warm() {
            return compact;
        }
        assert!(Instant::now() < until, "no warm helper");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn a_click_during_the_check_is_answered_from_source_and_does_not_wait() {
    let _one = HELPERS.lock().unwrap_or_else(|p| p.into_inner());
    use_helper();
    let prepared = measured(SCRIPT, false).2.expect("prepared");
    let want = (Some("edcba".to_owned()), Some("321zyx_n".to_owned()));
    let click = || hooks::solve(&prepared, "click", "abcdef", "xyz123", None).expect("solved");
    let hold = hooks::hold_check();
    assert_eq!(click(), want);
    assert_eq!(click(), want);
    assert_eq!(hooks::warm(), None, "the check has not finished");
    drop(hold);
    assert!(until_warm(), "checked bytecode is used");
    assert_eq!(click(), want);
    hooks::stop();
}

#[test]
fn a_player_remembered_as_untrusted_is_loaded_from_source() {
    let _one = HELPERS.lock().unwrap_or_else(|p| p.into_inner());
    use_helper();
    let prepared = measured(SCRIPT, false).2.expect("prepared");
    let marker = std::env::temp_dir().join(format!("ytm-nocompact-{}", std::process::id()));
    std::fs::write(&marker, "mismatch").expect("marker");
    hooks::solve(&prepared, "remembered", "abcdef", "xyz123", Some(marker.clone()))
        .expect("solved");
    assert!(!until_warm());
    hooks::stop();
    let _ = std::fs::remove_file(marker);
}
