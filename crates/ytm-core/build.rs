//! Fills the build-identity constants in at compile time (version, commit, branch,
//! build date, target).
//!
//! The original app injected `YTMD_GIT_COMMIT_HASH` and `YTMD_GIT_BRANCH` as Vite
//! defines; the Rust rewrite reads the same override names and falls back to git,
//! then to `"unknown"`. Building from a source archive without `.git` therefore still
//! succeeds and stays reproducible: the build date comes from `YTMD_BUILD_DATE`, then
//! `SOURCE_DATE_EPOCH`, then the commit timestamp — never the wall clock.

#[path = "src/build_format.rs"]
mod build_format;

use std::path::Path;
use std::process::Command;

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().and_then(|value| build_format::sanitize(&value))
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn main() {
    for name in ["YTMD_GIT_COMMIT_HASH", "YTMD_GIT_BRANCH", "YTMD_BUILD_DATE", "SOURCE_DATE_EPOCH"]
    {
        println!("cargo:rerun-if-env-changed={name}");
    }
    for path in ["../../.git/HEAD", "../../.git/refs/heads"] {
        if Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }

    let commit = build_format::first_nonempty(&[
        env_nonempty("YTMD_GIT_COMMIT_HASH"),
        git_output(&["rev-parse", "HEAD"]),
    ])
    .unwrap_or_else(|| "unknown".to_owned());

    let branch = build_format::first_nonempty(&[
        env_nonempty("YTMD_GIT_BRANCH"),
        git_output(&["rev-parse", "--abbrev-ref", "HEAD"]),
    ])
    .unwrap_or_else(|| "unknown".to_owned());

    let epoch_date = env_nonempty("SOURCE_DATE_EPOCH")
        .and_then(|epoch| epoch.parse::<u64>().ok())
        .map(build_format::format_epoch_utc);
    let commit_date = git_output(&["log", "-1", "--format=%ct"])
        .and_then(|text| build_format::sanitize(&text))
        .and_then(|text| text.parse::<u64>().ok())
        .map(build_format::format_epoch_utc);
    let build_date =
        build_format::first_nonempty(&[env_nonempty("YTMD_BUILD_DATE"), epoch_date, commit_date])
            .unwrap_or_else(|| "unknown".to_owned());

    let target = std::env::var("TARGET")
        .ok()
        .and_then(|value| build_format::sanitize(&value))
        .unwrap_or_else(|| "unknown".to_owned());

    println!("cargo:rustc-env=YTMD_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=YTMD_BUILD_BRANCH={branch}");
    println!("cargo:rustc-env=YTMD_BUILD_DATE={build_date}");
    println!("cargo:rustc-env=YTMD_BUILD_TARGET={target}");
}
