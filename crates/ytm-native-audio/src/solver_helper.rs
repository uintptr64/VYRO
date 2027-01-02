//! The player-script solver in a helper process: our own executable started
//! with one argument, one job per line on stdin, one answer per line on stdout.
//! It stays, keeping the prepared player loaded so that the next song costs only
//! the two calls, and exits after [`IDLE`] without a job, returning its memory. The job holds the public player script and
//! the two challenges, never a cookie, header or URL.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::script::{Loaded, ScriptError, ScriptLimits, Solutions, solve_here};

const ARGUMENT: &str = "--ytm-solver-helper";
/// The short-lived process that parses a player for the helper.
const COMPILE: &str = "--ytm-solver-compile";

/// Whether this is a helper process (and not, say, a test calling [`serve`]).
fn in_helper() -> bool {
    std::env::args_os().nth(1).is_some_and(|arg| arg == ARGUMENT)
}

/// A helper with nothing to do for this long exits and frees the player.
const IDLE: Duration = Duration::from_secs(300);

static HELPER: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Call first thing in `main`. In a helper process this does the one job and
/// returns the exit code; otherwise it registers this executable as the helper.
pub fn run_solver_helper_if_asked() -> Option<u8> {
    if std::env::args_os().nth(1).is_some_and(|arg| arg == COMPILE) {
        let served = ytm_jsbytecode::serve_compiler(io::stdin(), io::stdout());
        return Some(u8::from(served.is_err()));
    }
    if in_helper() {
        let served = serve(&mut io::stdin().lock(), &mut io::stdout().lock());
        return Some(u8::from(served.is_err()));
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = HELPER.set(exe);
    }
    None
}

/// Uses `exe` as the helper (tests; the app registers itself).
#[doc(hidden)]
pub fn use_solver_helper(exe: std::path::PathBuf) {
    let _ = HELPER.set(exe);
}

/// Reads jobs and writes their answers until the input ends (the helper's
/// whole life).
pub fn serve(input: &mut dyn Read, output: &mut dyn Write) -> io::Result<()> {
    let mut input = BufReader::new(input);
    let mut loaded: Option<(String, Loaded)> = None;
    let jobs = Arc::new(AtomicU64::new(0));
    let mut line = String::new();
    while input.read_line(&mut line)? > 0 {
        jobs.fetch_add(1, Ordering::Relaxed);
        let job: Value = serde_json::from_str(&line).map_err(io::Error::other)?;
        // The first job carries the whole player; its buffer is not kept.
        line = String::new();
        let answer = answer(&job, &mut loaded);
        writeln!(output, "{answer}")?;
        output.flush()?;
        if loaded.is_some() {
            exit_when_idle(&jobs);
        }
    }
    Ok(())
}

/// Ends this process if no further job has come in [`IDLE`]. One thread for
/// the helper's whole life: one per job left each one's stack behind.
fn exit_when_idle(jobs: &Arc<AtomicU64>) {
    // Tests call `serve` in their own process, which must not be ended.
    if !in_helper() {
        return;
    }
    static WATCHING: AtomicBool = AtomicBool::new(false);
    if WATCHING.swap(true, Ordering::AcqRel) {
        return;
    }
    let jobs = Arc::clone(jobs);
    std::thread::spawn(move || {
        loop {
            let seen = jobs.load(Ordering::Relaxed);
            let until = Instant::now() + IDLE;
            while jobs.load(Ordering::Relaxed) == seen {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    std::process::exit(0);
                }
                std::thread::sleep(left.min(Duration::from_secs(5)));
            }
        }
    });
}

fn answer(job: &Value, loaded: &mut Option<(String, Loaded)>) -> Value {
    let number = |name: &str| job[name].as_u64().unwrap_or(0);
    let limits = ScriptLimits {
        max_script_bytes: number("script") as usize,
        max_memory_bytes: number("memory") as usize,
        max_stack_bytes: number("stack") as usize,
        time_limit: Duration::from_millis(number("time_ms")),
        max_output_bytes: number("output") as usize,
    };
    let text = |name: &str| job[name].as_str().map(str::to_owned);
    // A prepared player stays loaded; `key` names it.
    if let Some(key) = job["key"].as_str() {
        if loaded.as_ref().is_none_or(|(have, _)| have != key) {
            *loaded = None;
            let Some(source) = job["source"].as_str() else {
                return json!({"missing": true});
            };
            // Bytecode only when asked: the parent checks it before use.
            let compiler = (in_helper() && job["compact"] == true).then_some(COMPILE);
            match Loaded::new(source, limits, compiler) {
                Ok(player) => *loaded = Some((key.to_owned(), player)),
                Err(error) => return json!({"error": error.to_string()}),
            }
        }
        let Some((_, player)) = loaded else { return json!({"missing": true}) };
        return match player.solve(text("sig"), text("n"), limits) {
            Ok(solutions) => {
                json!({
                    "sig": solutions.sig, "n": solutions.n,
                    "heap_kb": player.heap_kb(), "compact": player.compact,
                })
            }
            Err(error) => {
                *loaded = None;
                json!({"error": error.to_string()})
            }
        };
    }
    let solved = solve_here(
        job["source"].as_str().unwrap_or_default().into(),
        job["preprocessed"].as_bool() == Some(true),
        text("sig"),
        text("n"),
        limits,
    );
    match solved {
        Ok((solutions, fresh)) => {
            json!({"sig": solutions.sig, "n": solutions.n, "prepared": fresh})
        }
        Err(error) => json!({"error": error.to_string()}),
    }
}

fn failed(detail: impl Into<String>) -> ScriptError {
    ScriptError::Execution { detail: detail.into() }
}

/// The running helper.
struct Helper {
    child: Child,
    input: ChildStdin,
    answers: mpsc::Receiver<String>,
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Helper {
    fn start(exe: &std::path::Path) -> Result<Self, ScriptError> {
        let mut command = Command::new(exe);
        command.arg(ARGUMENT).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Below normal priority, no console window.
            command.creation_flags(0x0000_4000 | 0x0800_0000);
        }
        let mut child = command.spawn().map_err(|err| failed(format!("helper: {}", err.kind())))?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            return Err(failed("helper has no pipes"));
        };
        let (sender, answers) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { return };
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        Ok(Self { child, input, answers })
    }

    /// `Err` means the helper is of no further use.
    fn ask(&mut self, job: &Value, limit: Duration) -> Result<Value, ScriptError> {
        writeln!(self.input, "{job}")
            .and_then(|()| self.input.flush())
            .map_err(|err| failed(format!("helper: {}", err.kind())))?;
        let line = self.answers.recv_timeout(limit).map_err(|err| match err {
            mpsc::RecvTimeoutError::Timeout => failed("helper time limit reached"),
            mpsc::RecvTimeoutError::Disconnected => failed("helper gave no answer"),
        })?;
        serde_json::from_str(&line).map_err(|_| failed("helper answer unreadable"))
    }
}

/// A helper kept running with one player loaded, after it was checked.
struct Warm {
    key: String,
    compact: bool,
    helper: Helper,
}

static RUNNING: Mutex<Option<Warm>> = Mutex::new(None);
/// One-shot jobs run one at a time; each needs a lot of memory.
static ONE_SHOT: Mutex<()> = Mutex::new(());
static CHECKING: AtomicBool = AtomicBool::new(false);
/// Players whose bytecode was not to be trusted, when there is no cache folder.
static REJECTED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Held by tests to keep a check from finishing.
static HOLD_CHECK: Mutex<()> = Mutex::new(());

/// Made-up challenges: what a check asks when the click brings only one.
const PROBE_N: &str = "Ab3_dE6-gH9jKl2m";
fn probe_sig() -> String {
    "A".repeat(104)
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// What loading from source answered to one pair of challenges.
struct Reference {
    sig: String,
    n: String,
    solved_sig: String,
    solved_n: String,
}

/// Loads a warm helper with `load(compact, sig, n)` and says how it may be
/// used. Bytecode is kept only if it answers `reference` exactly; otherwise a
/// new helper loads from source. The reason is for the log.
fn checked_load<H>(
    reference: Option<&Reference>,
    remembered: bool,
    mut load: impl FnMut(bool, &str, &str) -> Result<(H, Value), ScriptError>,
) -> Result<(H, bool, &'static str), ScriptError> {
    let why = match reference {
        None => "no reference",
        Some(_) if remembered => "remembered",
        Some(want) => match load(true, &want.sig, &want.n) {
            Ok((helper, answer))
                if answer["error"].is_null()
                    && answer["sig"] == want.solved_sig.as_str()
                    && answer["n"] == want.solved_n.as_str() =>
            {
                // Not compact: the helper could not, and read the source.
                let compact = answer["compact"] == true;
                let why = if compact { "verified" } else { "load failed" };
                return Ok((helper, compact, why));
            }
            Ok((_, answer)) if answer["error"].is_null() => "mismatch",
            _ => "error",
        },
    };
    let (sig, n) = reference
        .map_or_else(|| (probe_sig(), PROBE_N.to_owned()), |r| (r.sig.clone(), r.n.clone()));
    let (helper, answer) = load(false, &sig, &n)?;
    match answer["error"].as_str() {
        Some(error) => Err(failed(error)),
        None => Ok((helper, false, why)),
    }
}

fn job(preprocessed: bool, sig: Option<&str>, n: Option<&str>, limits: ScriptLimits) -> Value {
    json!({
        "preprocessed": preprocessed, "sig": sig, "n": n,
        "script": limits.max_script_bytes, "memory": limits.max_memory_bytes,
        "stack": limits.max_stack_bytes, "time_ms": limits.time_limit.as_millis() as u64,
        "output": limits.max_output_bytes,
    })
}

fn patience(limits: ScriptLimits) -> Duration {
    limits.time_limit + Duration::from_secs(5)
}

fn accepted(answer: Value) -> Result<Value, ScriptError> {
    match answer["error"].as_str() {
        Some(error) => Err(failed(error)),
        None => Ok(answer),
    }
}

/// A helper for this job alone; it loads from source and ends.
fn one_shot(
    exe: &std::path::Path,
    source: &str,
    mut job: Value,
    limits: ScriptLimits,
) -> Result<Value, ScriptError> {
    job["source"] = json!(source);
    let _one = locked(&ONE_SHOT);
    accepted(Helper::start(exe)?.ask(&job, patience(limits))?)
}

/// Loads the warm helper for `key` off the caller's path.
fn check_in_background(
    exe: std::path::PathBuf,
    source: Arc<str>,
    key: String,
    reference: Option<Reference>,
    marker: Option<std::path::PathBuf>,
    limits: ScriptLimits,
) {
    if CHECKING.swap(true, Ordering::AcqRel) {
        return;
    }
    let work = move || {
        let remembered =
            marker.as_ref().is_some_and(|m| m.exists()) || locked(&REJECTED).contains(&key);
        let loaded = checked_load(reference.as_ref(), remembered, |compact, sig, n| {
            let mut helper = Helper::start(&exe)?;
            let mut job = job(true, Some(sig), Some(n), limits);
            job["key"] = json!(key);
            job["source"] = json!(&*source);
            job["compact"] = json!(compact);
            let answer = helper.ask(&job, patience(limits))?;
            Ok((helper, answer))
        });
        if let Ok((helper, compact, why)) = loaded {
            if matches!(why, "mismatch" | "error" | "load failed") {
                locked(&REJECTED).push(key.clone());
                if let Some(marker) = &marker {
                    let _ = std::fs::write(marker, why);
                }
            }
            crate::trace::stage(format_args!("stage=solver warm compact={compact} reason={why}"));
            let _gate = locked(&HOLD_CHECK);
            *locked(&RUNNING) = Some(Warm { key, compact, helper });
        }
        CHECKING.store(false, Ordering::Release);
    };
    if std::thread::Builder::new().name("ytm-solver-check".into()).spawn(work).is_err() {
        CHECKING.store(false, Ordering::Release);
    }
}

/// Runs a job in a helper, or here when no helper is registered (tests, tools).
/// `key` names a prepared source. Until a warm helper has it loaded and
/// checked, its jobs run one-shot, and the first such answer is what the warm
/// one is checked against. `marker` remembers a player not to load compact.
pub(crate) fn solve(
    source: Arc<str>,
    preprocessed: bool,
    key: Option<&str>,
    sig: Option<String>,
    n: Option<String>,
    limits: ScriptLimits,
    marker: Option<std::path::PathBuf>,
) -> Result<(Solutions, Option<String>), ScriptError> {
    let Some(exe) = HELPER.get() else {
        return solve_here(source, preprocessed, sig, n, limits);
    };
    let text = |answer: &Value, name: &str| answer[name].as_str().map(str::to_owned);
    let Some(key) = key.filter(|_| preprocessed) else {
        let job = job(preprocessed, sig.as_deref(), n.as_deref(), limits);
        let answer = one_shot(exe, &source, job, limits)?;
        let solutions = Solutions { sig: text(&answer, "sig"), n: text(&answer, "n") };
        return Ok((solutions, text(&answer, "prepared")));
    };
    {
        let mut running = locked(&RUNNING);
        if let Some(warm) = running.as_mut().filter(|warm| warm.key == key) {
            let mut job = job(true, sig.as_deref(), n.as_deref(), limits);
            job["key"] = json!(key);
            match warm.helper.ask(&job, patience(limits)).and_then(accepted) {
                Ok(answer) if answer["missing"] != true => {
                    if let Some(kb) = answer["heap_kb"].as_u64() {
                        crate::trace::stage(format_args!("stage=solver warm heap_kb={kb}"));
                    }
                    let solutions = Solutions { sig: text(&answer, "sig"), n: text(&answer, "n") };
                    return Ok((solutions, None));
                }
                // Exited while idle, or failing: source answers this one.
                _ => *running = None,
            }
        }
    }
    let both = (sig.clone().unwrap_or_else(probe_sig), n.clone().unwrap_or_else(|| PROBE_N.into()));
    let padded = one_shot(exe, &source, job(true, Some(&both.0), Some(&both.1), limits), limits);
    let (answer, reference) =
        match padded {
            Ok(answer) => {
                let reference = text(&answer, "sig")
                    .zip(text(&answer, "n"))
                    .map(|(s, m)| Reference { sig: both.0, n: both.1, solved_sig: s, solved_n: m });
                (answer, reference)
            }
            // A probe must not fail a click: ask for just what it wants.
            Err(_) if sig.is_none() || n.is_none() => {
                let job = job(true, sig.as_deref(), n.as_deref(), limits);
                (one_shot(exe, &source, job, limits)?, None)
            }
            Err(error) => return Err(error),
        };
    let solutions = Solutions {
        sig: sig.and_then(|_| text(&answer, "sig")),
        n: n.and_then(|_| text(&answer, "n")),
    };
    check_in_background(exe.clone(), source, key.to_owned(), reference, marker, limits);
    Ok((solutions, None))
}

/// For the tests of the helper process.
#[doc(hidden)]
pub mod test_hooks {
    use super::*;

    /// A keyed solve of a prepared source, as the runner makes it.
    pub fn solve(
        source: &str,
        key: &str,
        sig: &str,
        n: &str,
        marker: Option<std::path::PathBuf>,
    ) -> Result<(Option<String>, Option<String>), ScriptError> {
        let (sig, n) = (Some(sig.to_owned()), Some(n.to_owned()));
        let limits = ScriptLimits::default();
        let solved = super::solve(source.into(), true, Some(key), sig, n, limits, marker)?.0;
        Ok((solved.sig, solved.n))
    }

    /// Whether the warm helper is in place, and whether it is compact.
    pub fn warm() -> Option<bool> {
        locked(&RUNNING).as_ref().map(|warm| warm.compact)
    }

    /// No check finishes while this is held.
    pub fn hold_check() -> std::sync::MutexGuard<'static, ()> {
        locked(&HOLD_CHECK)
    }

    /// Ends the warm helper once no check is running.
    pub fn stop() {
        while CHECKING.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(10));
        }
        *locked(&RUNNING) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_job_gives_one_answer() {
        let job = json!({
            "source": "not javascript", "preprocessed": false, "sig": "abc",
            "script": 1024, "memory": 64 << 20, "stack": 4 << 20,
            "time_ms": 10_000, "output": 4096,
        })
        .to_string();
        let mut answer = Vec::new();
        serve(&mut job.as_bytes(), &mut answer).expect("answer");
        let answer: Value = serde_json::from_slice(&answer).expect("json");
        assert!(answer["error"].is_string(), "{answer}");
    }

    /// A loader that answers `compact` as told, and source loads correctly.
    fn loader<'a>(
        compact: Value,
        asked: &'a mut Vec<bool>,
    ) -> impl FnMut(bool, &str, &str) -> Result<((), Value), ScriptError> + 'a {
        move |bytecode, _, _| {
            asked.push(bytecode);
            let source = json!({"sig": "S", "n": "N", "compact": false});
            Ok(((), if bytecode { compact.clone() } else { source }))
        }
    }

    fn check(reference: bool, remembered: bool, compact: Value) -> (bool, &'static str, Vec<bool>) {
        let reference = reference.then(|| Reference {
            sig: "a".into(),
            n: "b".into(),
            solved_sig: "S".into(),
            solved_n: "N".into(),
        });
        let mut asked = Vec::new();
        let (_, used, why) =
            checked_load(reference.as_ref(), remembered, loader(compact, &mut asked))
                .expect("loaded");
        (used, why, asked)
    }

    #[test]
    fn bytecode_is_kept_only_when_it_answers_like_the_source() {
        let good = json!({"sig": "S", "n": "N", "compact": true});
        assert_eq!(check(true, false, good.clone()), (true, "verified", vec![true]));
        let wrong = json!({"sig": "S", "n": "other", "compact": true});
        assert_eq!(check(true, false, wrong), (false, "mismatch", vec![true, false]));
        let broken = json!({"error": "x"});
        assert_eq!(check(true, false, broken), (false, "error", vec![true, false]));
        assert_eq!(check(false, false, good.clone()), (false, "no reference", vec![false]));
        assert_eq!(check(true, true, good), (false, "remembered", vec![false]));
    }
}
