//! The player-script solver in a helper process: our own executable started
//! with one argument, one job per line on stdin, one answer per line on stdout.
//! It stays, keeping the prepared player loaded so that the next song costs only
//! the two calls, and exits after [`IDLE`] without a job, returning its memory. The job holds the public player script and
//! the two challenges, never a cookie, header or URL.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use crate::script::{Loaded, ScriptError, ScriptLimits, Solutions, solve_here};

const ARGUMENT: &str = "--ytm-solver-helper";

/// A helper with nothing to do for this long exits and frees the player.
const IDLE: Duration = Duration::from_secs(300);

static HELPER: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Call first thing in `main`. In a helper process this does the one job and
/// returns the exit code; otherwise it registers this executable as the helper.
pub fn run_solver_helper_if_asked() -> Option<u8> {
    if std::env::args_os().nth(1).is_some_and(|arg| arg == ARGUMENT) {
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
        line.clear();
        let answer = answer(&job, &mut loaded);
        writeln!(output, "{answer}")?;
        output.flush()?;
        if loaded.is_some() {
            exit_when_idle(&jobs);
        }
    }
    Ok(())
}

/// Ends this process if no further job has come in [`IDLE`].
fn exit_when_idle(jobs: &Arc<AtomicU64>) {
    // Tests call `serve` in their own process, which must not be ended.
    if std::env::args_os().nth(1).is_none_or(|arg| arg != ARGUMENT) {
        return;
    }
    let (jobs, seen) = (Arc::clone(jobs), jobs.load(Ordering::Relaxed));
    std::thread::spawn(move || {
        std::thread::sleep(IDLE);
        if jobs.load(Ordering::Relaxed) == seen {
            std::process::exit(0);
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
            match Loaded::new(source, limits) {
                Ok(player) => *loaded = Some((key.to_owned(), player)),
                Err(error) => return json!({"error": error.to_string()}),
            }
        }
        let Some((_, player)) = loaded else { return json!({"missing": true}) };
        return match player.solve(text("sig"), text("n"), limits) {
            Ok(solutions) => {
                json!({"sig": solutions.sig, "n": solutions.n, "heap_kb": player.heap_kb()})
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

static RUNNING: Mutex<Option<Helper>> = Mutex::new(None);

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

/// Runs a job in the helper, or here when no helper is registered (tests, tools).
/// `key` names a prepared source, which the helper keeps loaded.
pub(crate) fn solve(
    source: Arc<str>,
    preprocessed: bool,
    key: Option<&str>,
    sig: Option<String>,
    n: Option<String>,
    limits: ScriptLimits,
) -> Result<(Solutions, Option<String>), ScriptError> {
    let Some(exe) = HELPER.get() else {
        return solve_here(source, preprocessed, sig, n, limits);
    };
    let key = key.filter(|_| preprocessed);
    let mut job = json!({
        "preprocessed": preprocessed, "key": key, "sig": sig, "n": n,
        "script": limits.max_script_bytes, "memory": limits.max_memory_bytes,
        "stack": limits.max_stack_bytes, "time_ms": limits.time_limit.as_millis() as u64,
        "output": limits.max_output_bytes,
    });
    if key.is_none() {
        job["source"] = json!(&*source);
    }
    let limit = limits.time_limit + Duration::from_secs(5);
    let mut running = RUNNING.lock().unwrap_or_else(|p| p.into_inner());
    // A helper that has exited while idle is found out here: one new one.
    let mut again = running.is_some();
    let answer = loop {
        let mut helper = match running.take() {
            Some(helper) => helper,
            None => Helper::start(exe)?,
        };
        let mut answer = helper.ask(&job, limit);
        if answer.as_ref().is_ok_and(|answer| answer["missing"] == true) {
            job["source"] = json!(&*source);
            answer = helper.ask(&job, limit);
            job.as_object_mut().map(|job| job.remove("source"));
        }
        match answer {
            Ok(answer) => {
                // Preparing takes far more memory than running, so that
                // helper ends here.
                if key.is_some() {
                    *running = Some(helper);
                }
                break answer;
            }
            Err(error) if !again => return Err(error),
            Err(_) => again = false,
        }
    };
    if let Some(error) = answer["error"].as_str() {
        return Err(failed(error));
    }
    if let Some(kb) = answer["heap_kb"].as_u64() {
        crate::trace::stage(format_args!("stage=solver warm heap_kb={kb}"));
    }
    let text = |name: &str| answer[name].as_str().map(str::to_owned);
    Ok((Solutions { sig: text("sig"), n: text("n") }, text("prepared")))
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
}
