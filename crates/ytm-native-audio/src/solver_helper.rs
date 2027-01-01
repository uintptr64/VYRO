//! The player-script solver in a short-lived helper process: our own executable
//! started with one argument, one job on stdin, one answer on stdout. Its
//! memory is returned when it exits. The job holds the public player script and
//! the two challenges, never a cookie, header or URL.

use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::script::{ScriptError, ScriptLimits, Solutions, solve_here};

const ARGUMENT: &str = "--ytm-solver-helper";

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

/// Reads one job and writes its answer (the helper's whole life).
pub fn serve(input: &mut dyn Read, output: &mut dyn Write) -> io::Result<()> {
    let job: Value = serde_json::from_reader(input).map_err(io::Error::other)?;
    let number = |name: &str| job[name].as_u64().unwrap_or(0);
    let limits = ScriptLimits {
        max_script_bytes: number("script") as usize,
        max_memory_bytes: number("memory") as usize,
        max_stack_bytes: number("stack") as usize,
        time_limit: Duration::from_millis(number("time_ms")),
        max_output_bytes: number("output") as usize,
    };
    let text = |name: &str| job[name].as_str().map(str::to_owned);
    let solved = solve_here(
        job["source"].as_str().unwrap_or_default().into(),
        job["preprocessed"].as_bool() == Some(true),
        text("sig"),
        text("n"),
        limits,
    );
    let answer = match solved {
        Ok((solutions, fresh)) => {
            json!({"sig": solutions.sig, "n": solutions.n, "prepared": fresh})
        }
        Err(error) => json!({"error": error.to_string()}),
    };
    output.write_all(answer.to_string().as_bytes())?;
    output.flush()
}

fn failed(detail: impl Into<String>) -> ScriptError {
    ScriptError::Execution { detail: detail.into() }
}

/// Runs a job in the helper, or here when no helper is registered (tests, tools).
pub(crate) fn solve(
    source: std::sync::Arc<str>,
    preprocessed: bool,
    sig: Option<String>,
    n: Option<String>,
    limits: ScriptLimits,
) -> Result<(Solutions, Option<String>), ScriptError> {
    let Some(exe) = HELPER.get() else {
        return solve_here(source, preprocessed, sig, n, limits);
    };
    let job = json!({
        "source": &*source, "preprocessed": preprocessed, "sig": sig, "n": n,
        "script": limits.max_script_bytes, "memory": limits.max_memory_bytes,
        "stack": limits.max_stack_bytes, "time_ms": limits.time_limit.as_millis() as u64,
        "output": limits.max_output_bytes,
    })
    .to_string();
    let mut command = Command::new(exe);
    command.arg(ARGUMENT).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Below normal priority, no console window.
        command.creation_flags(0x0000_4000 | 0x0800_0000);
    }
    let mut child = command.spawn().map_err(|err| failed(format!("helper: {}", err.kind())))?;
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        return Err(failed("helper has no pipes"));
    };
    let writer = std::thread::spawn(move || stdin.write_all(job.as_bytes()));
    let reader = std::thread::spawn(move || {
        let mut answer = String::new();
        stdout.read_to_string(&mut answer).map(|_| answer)
    });
    let deadline = Instant::now() + limits.time_limit + Duration::from_secs(5);
    while child.try_wait().ok().flatten().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(failed("helper time limit reached"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = writer.join();
    let answer = reader
        .join()
        .ok()
        .and_then(Result::ok)
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .ok_or_else(|| failed("helper gave no answer"))?;
    if let Some(error) = answer["error"].as_str() {
        return Err(failed(error));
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
